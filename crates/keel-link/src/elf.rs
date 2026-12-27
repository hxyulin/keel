//! Host-independent ELF64 executable linker for x86-64 and AArch64 Linux.
//! See docs/linking/elf.md for the supported input and execution contract.
pub(crate) mod aarch64;
mod bounds;
mod debug;
mod defsym;
mod dynamic;
mod erratum;
mod export;
mod gc;
mod groups;
mod ifunc;
mod input;
mod lifecycle;
mod map;
mod merge;
mod notes;
mod pie;
mod relax;
mod reloc;
pub(crate) use reloc::x86_64::known_width as x86_64_field_width;
pub mod relocatable;
mod script;
mod selected;
mod sframe;
mod shape;
mod slots;
mod tls;
mod unwind;
use crate::{Error, ErrorKind, Input, Result, elf_selection::Selection, fail_kind};
use object::read::elf::SectionHeader;
use object::{
    Object, ObjectSection, ObjectSymbol, RelocationFlags, RelocationTarget, SectionFlags,
    SymbolFlags, SymbolSection,
};
use shape::{Shapes, output_name};
use slots::Slots;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

const BASE: u64 = 0x400000;
const PAGE: u64 = 4096;
const LIMIT: u64 = 512 * 1024 * 1024;

/// The start of the executable's TLS template, which TLSDESC code uses for
/// local-dynamic access.
const TLS_MODULE_BASE: &str = "_TLS_MODULE_BASE_";

fn linker_owned(name: &str) -> bool {
    matches!(name, "_GLOBAL_OFFSET_TABLE_" | "_DYNAMIC" | TLS_MODULE_BASE)
}

/// ELF machine selected independently of the host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Machine {
    #[default]
    X86_64,
    Aarch64,
}
impl Machine {
    /// The ELF machine for `target`, or `None` for a target that is not ELF.
    pub fn for_target(target: keel_util::Target) -> Option<Self> {
        match target {
            keel_util::Target::X86_64LinuxGnu => Some(Self::X86_64),
            keel_util::Target::Aarch64LinuxGnu => Some(Self::Aarch64),
            keel_util::Target::Aarch64AppleDarwin
            | keel_util::Target::Thumbv7emNoneEabi
            | keel_util::Target::Wasm32UnknownUnknown => None,
        }
    }

    /// The Linux target this machine links for.
    pub fn target(self) -> keel_util::Target {
        match self {
            Self::X86_64 => keel_util::Target::X86_64LinuxGnu,
            Self::Aarch64 => keel_util::Target::Aarch64LinuxGnu,
        }
    }
}

#[derive(Debug)]
pub struct Options {
    /// Address definitions in the output directly instead of through the GOT
    /// where x86-64 instructions allow it. Enabled by default. AArch64 output
    /// and linker scripts keep the GOT references.
    pub relax_got: bool,
    /// Deduplicate eligible ELF merge records and exact strings. Disabled by default.
    pub merge_constants: bool,
    /// Collect unreachable ELF input sections. Disabled by default.
    pub gc_sections: bool,
    /// Owned GNU linker script text for bounded static x86-64 final linking.
    pub script: Option<String>,
    /// ELF LOAD segment alignment override; defaults to the target page size.
    pub max_page_size: Option<u64>,
    pub machine: Machine,
    pub entry: String,
    /// Explicit entry override, taking precedence over a script ENTRY command.
    pub entry_override: Option<String>,
    pub interpreter: String,
    pub runpath: Vec<String>,
    /// Write a position-independent executable (`ET_DYN`). Disabled by default.
    pub pie: bool,
    /// Name no interpreter, so that startup code relocates the executable
    /// itself (static PIE). Disabled by default.
    pub no_interpreter: bool,
    /// Omit input `.debug_*` sections. Disabled by default.
    pub strip_debug: bool,
    /// Omit `.symtab` and debug sections. Disabled by default.
    pub strip_all: bool,
    /// Work around Cortex-A53 erratum 843419 in AArch64 code. Disabled by
    /// default.
    pub fix_cortex_a53_843419: bool,
    /// Which local symbols `.symtab` omits.
    pub discard: Discard,
    /// Export every visible definition in `.dynsym`, not only those a linked
    /// shared library looks up. Disabled by default.
    pub export_dynamic: bool,
    /// The dynamic symbol hash tables to write.
    pub hash_style: HashStyle,
    /// The `.note.gnu.build-id` descriptor, if any.
    pub build_id: BuildId,
    /// Leave a build ID that depends on the output blank, and return it as
    /// [`Executable::pending_build_id`]. Disabled by default.
    pub defer_build_id: bool,
    /// Write a shared library (`ET_DYN` without an interpreter)
    /// instead of an executable. Disabled by default.
    pub shared: bool,
    /// The shared library's `DT_SONAME`.
    pub soname: Option<String>,
    /// GNU version script text: which definitions to export, and with which
    /// symbol version.
    pub version_script: Option<String>,
    /// Reject a version script that names a symbol no input defines.
    pub no_undefined_version: bool,
    /// Dynamic list texts. An executable exports the listed definitions. A
    /// shared library binds its references to all others within itself.
    pub dynamic_lists: Vec<String>,
    /// Glob patterns of definitions to treat as if in a dynamic list, without
    /// binding the others.
    pub export_dynamic_symbols: Vec<String>,
    /// Archive basenames, or `ALL`, whose members' definitions stay hidden.
    pub exclude_libs: Vec<String>,
    /// Which references a shared library binds to its own definitions.
    pub symbolic: Symbolic,
    /// Reject undefined symbols in a shared library. Executables always do.
    pub no_undefined: bool,
    /// Symbols to extract from archives, and to keep during section garbage
    /// collection, as if an input referred to them.
    pub undefined: Vec<String>,
    /// `(name, value)` of symbols to define. A value is an address, or a
    /// symbol of an input object with an optional `+N` or `-N`.
    pub defined: Vec<(String, String)>,
    /// Record `runpath` as `DT_RPATH`, which also applies to the libraries of
    /// libraries and precedes `LD_LIBRARY_PATH`.
    pub legacy_rpath: bool,
    /// The size to request for the main thread's stack in `PT_GNU_STACK`.
    pub stack_size: u64,
    /// `-z` keywords recorded in the dynamic table for the loader.
    pub loader_flags: LoaderFlags,
    /// Describe the output in [`Executable::map`].
    pub map: bool,
}

/// Which references a shared library binds to its own exported definitions
/// instead of leaving them to the loader.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Symbolic {
    /// None: another module can replace each definition.
    #[default]
    None,
    /// References to functions that are not weak.
    NonWeakFunctions,
    /// References to functions.
    Functions,
    /// All references.
    All,
}

/// Requests to the loader in `DT_FLAGS` and `DT_FLAGS_1`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LoaderFlags {
    /// Never unload the library (`-z nodelete`).
    pub no_delete: bool,
    /// Expand `$ORIGIN` in library paths (`-z origin`).
    pub origin: bool,
}

/// Which local symbols `.symtab` omits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Discard {
    /// `.L` temporaries in mergeable sections.
    #[default]
    Merged,
    /// Every `.L` temporary.
    Temporaries,
    /// Every local symbol.
    All,
}

/// Which hash tables let the loader look up symbols in `.dynsym`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HashStyle {
    /// The SysV `.hash` table.
    Sysv,
    /// The GNU `.gnu.hash` table, with a Bloom filter.
    #[default]
    Gnu,
    /// Both tables.
    Both,
}

/// How to fill the `.note.gnu.build-id` descriptor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum BuildId {
    /// Write no build ID note.
    #[default]
    None,
    /// The SHA-1 digest of the SHA-1 digests of each MiB of the output file,
    /// with the descriptor zeroed.
    Sha1,
    /// The first 16 bytes of the SHA-1 digest, for `--build-id=md5`.
    Short,
    /// These bytes.
    Bytes(Vec<u8>),
}
impl BuildId {
    /// The size of the descriptor.
    fn len(&self) -> usize {
        match self {
            Self::None => 0,
            Self::Sha1 => 20,
            Self::Short => 16,
            Self::Bytes(bytes) => bytes.len(),
        }
    }
}
impl Default for Options {
    fn default() -> Self {
        Self {
            relax_got: true,
            merge_constants: false,
            gc_sections: false,
            script: None,
            max_page_size: None,
            machine: Machine::X86_64,
            entry: "_start".into(),
            entry_override: None,
            interpreter: "/lib64/ld-linux-x86-64.so.2".into(),
            runpath: Vec::new(),
            pie: false,
            no_interpreter: false,
            strip_debug: false,
            strip_all: false,
            fix_cortex_a53_843419: false,
            discard: Discard::default(),
            export_dynamic: false,
            hash_style: HashStyle::default(),
            build_id: BuildId::default(),
            defer_build_id: false,
            shared: false,
            soname: None,
            version_script: None,
            no_undefined_version: false,
            dynamic_lists: Vec::new(),
            export_dynamic_symbols: Vec::new(),
            exclude_libs: Vec::new(),
            symbolic: Symbolic::default(),
            no_undefined: false,
            undefined: Vec::new(),
            defined: Vec::new(),
            legacy_rpath: false,
            stack_size: 0,
            loader_flags: LoaderFlags::default(),
            map: false,
        }
    }
}
impl Options {
    /// Return the entry used for archive selection and executable layout.
    ///
    /// # Errors
    /// Returns an error for an invalid script or an empty/reserved entry name.
    pub fn effective_entry(&self) -> Result<String> {
        let script = self
            .script
            .as_deref()
            .map(script::Script::parse)
            .transpose()?;
        let entry = self
            .entry_override
            .as_ref()
            .or_else(|| script.as_ref().and_then(|s| s.entry.as_ref()))
            .unwrap_or(&self.entry)
            .clone();
        validate_entry(&entry)?;
        Ok(entry)
    }

    /// The symbols that options refer to, which archives must provide as if
    /// an input object referred to them.
    pub fn demanded(&self) -> Vec<String> {
        self.undefined
            .iter()
            .map(String::as_str)
            .chain(defsym::targets(&self.defined))
            .map(str::to_owned)
            .collect()
    }
}
fn validate_entry(entry: &str) -> Result<()> {
    if entry.is_empty() || entry.contains('\0') {
        return fail_kind(ErrorKind::InvalidOption, "invalid entry symbol");
    }
    if linker_owned(entry) {
        return fail_kind(
            ErrorKind::InvalidOption,
            "a linker-owned symbol cannot be the entry point",
        );
    }
    Ok(())
}
#[derive(Debug)]
pub struct Executable {
    pub bytes: Vec<u8>,
    pub warnings: Vec<String>,
    /// The sections and symbols of the output by address, in the format of
    /// LLD's `-Map`, when [`Options::map`] asked for it.
    pub map: Option<String>,
    /// The build ID that `bytes` lacks, when [`Options::defer_build_id`]
    /// asked for it.
    pub pending_build_id: Option<PendingBuildId>,
}
/// A build ID to compute from the finished output, for a caller that can do so
/// while it writes the output.
#[derive(Clone, Copy, Debug)]
pub struct PendingBuildId {
    /// Where the ID belongs in the output.
    pub offset: usize,
    length: usize,
}
impl PendingBuildId {
    /// The ID of [`Executable::bytes`], in which it is still zero.
    pub fn compute(&self, bytes: &[u8]) -> Vec<u8> {
        tree_digest(bytes)[..self.length].to_vec()
    }
}
/// An output section. Input sections borrow their bytes until a phase rewrites them.
struct Section<'a> {
    merge: Option<(u64, bool)>,
    name: Cow<'a, str>,
    flags: u64,
    kind: u32,
    align: u64,
    size: u64,
    bss: bool,
    data: Cow<'a, [u8]>,
    /// Virtual image offset (virtual address minus `base`).
    offset: u64,
    /// Compacted file offset (virtual `offset` minus the enclosing segment's `skip`).
    file_offset: u64,
}
impl Section<'_> {
    fn permissions(&self) -> u32 {
        4 | if self.flags & 1 != 0 {
            2
        } else if self.flags & 4 != 0 {
            1
        } else {
            0
        }
    }
}
#[derive(Clone)]
struct Symbol<'a> {
    name: &'a str,
    section: SymbolSection,
    value: u64,
    size: u64,
    info: u8,
    other: u8,
    /// The number of its name in [`Globals`], or `UNBOUND` before
    /// `resolve_globals` and for a local symbol.
    id: u32,
}
/// The `id` of a symbol whose definition is looked up by name.
const UNBOUND: u32 = u32::MAX;
impl Symbol<'_> {
    fn global(&self) -> bool {
        self.info >> 4 != 0
    }
    fn weak(&self) -> bool {
        self.info >> 4 == 2
    }
    fn ifunc(&self) -> bool {
        self.info & 15 == object::elf::STT_GNU_IFUNC
    }
    fn rank(&self) -> u8 {
        if self.section == SymbolSection::Undefined {
            0
        } else {
            definition_rank(self.weak(), self.section == SymbolSection::Common)
        }
    }

    fn global_definition(&self, globals: &Globals<'_>) -> Option<(usize, usize)> {
        if self.global() {
            globals.definition(self.id, self.name)
        } else {
            None
        }
    }

    fn mapped_section(&self, sections: &Slots<usize>) -> Option<usize> {
        sections.get(&self.section.index()?.0).copied()
    }

    fn rewrite_metadata_offset(
        &mut self,
        offset: impl Fn(u64) -> Option<u64>,
    ) -> std::result::Result<bool, &'static str> {
        if self.info & 15 == object::elf::STT_SECTION {
            self.value = 0;
            self.size = 0;
            return Ok(true);
        }
        let Some(value) = offset(self.value) else {
            return Ok(false);
        };
        if self.size != 0 && offset(self.value + self.size - 1) != Some(value + self.size - 1) {
            return Err("symbol spans discarded .eh_frame records");
        }
        self.value = value;
        Ok(true)
    }
}
fn definition_rank(weak: bool, common: bool) -> u8 {
    if weak {
        1
    } else if common {
        2
    } else {
        3
    }
}

/// The more constraining `st_other` visibility: internal, hidden, protected,
/// then default.
fn merge_visibility(a: u8, b: u8) -> u8 {
    // Nonzero values are numbered from the most constraining one.
    match (a & 3, b & 3) {
        (0, v) | (v, 0) => v,
        (a, b) => a.min(b),
    }
}

struct Reloc {
    section: usize,
    offset: u64,
    symbol: usize,
    kind: u32,
    addend: i64,
}
struct Unit<'a> {
    name: String,
    sections: Slots<usize>,
    symbols: Slots<Symbol<'a>>,
    relocs: Vec<Reloc>,
    consumed_properties: BTreeSet<usize>,
    groups: BTreeMap<usize, usize>,
    debug: Vec<debug::Input<'a>>,
    /// `(section, sh_link)` input indices of the `SHF_LINK_ORDER` sections.
    linked: Vec<(usize, usize)>,
}
impl Unit<'_> {
    fn rewrite_metadata_symbols(&mut self, section: usize, offset: impl Fn(u64) -> Option<u64>) {
        // GC first validates live references. Drop unreferenced symbols
        // whose ranges no longer have a contiguous mapping.
        self.symbols.retain(|_, symbol| {
            symbol.mapped_section(&self.sections) != Some(section)
                || symbol.rewrite_metadata_offset(&offset).unwrap_or(false)
        });
    }
}
/// A LOAD segment. `offset`, `file_end` and `memory_end` are image offsets
/// (addresses minus the image base); the segment's bytes start at file offset
/// `offset - skip`.
struct Segment {
    flags: u32,
    offset: u64,
    file_end: u64,
    memory_end: u64,
    skip: u64,
}

/// The file offset of image offset `at`: the image without the address
/// gaps between segments.
fn file_offset(segments: &[Segment], at: u64) -> u64 {
    segments
        .iter()
        .rev()
        .find(|s| s.offset <= at)
        .map_or(at, |s| at - s.skip)
}
fn align(n: u64, a: u64) -> Result<u64> {
    if !a.is_power_of_two() || a > LIMIT {
        return Err(format!("unsupported alignment {a}").into());
    }
    n.checked_next_multiple_of(a)
        .filter(|v| *v <= LIMIT)
        .ok_or("ELF image exceeds 512 MiB limit".into())
}
/// The address of image offset 0. A shared library is linked at 0, so the
/// loader picks its address; glibc would otherwise map it at `BASE` when that
/// range is free. The startup code of a static PIE takes the address of the
/// ELF header as the distance the image moved, which requires 0 as well.
fn image_base(options: &Options) -> u64 {
    if options.shared || options.pie && options.no_interpreter {
        0
    } else {
        BASE
    }
}
/// The first image offset from `cursor` whose address is a multiple of `a`.
/// Offsets and addresses differ by `base`, which may be only 4 MiB aligned.
fn align_mapped(cursor: u64, a: u64, base: u64) -> Result<u64> {
    align(0, a)?;
    Some((base + cursor).next_multiple_of(a) - base)
        .filter(|v| *v <= LIMIT)
        .ok_or("ELF image exceeds 512 MiB limit".into())
}
fn end(n: u64, size: u64) -> Result<u64> {
    n.checked_add(size)
        .filter(|v| *v <= LIMIT)
        .ok_or("ELF image exceeds 512 MiB limit".into())
}

/// Selection metadata retained independently of the caller-owned object bytes.
pub(crate) struct Prepared<'a> {
    inputs: Vec<input::Named<'a>>,
    libraries: Vec<dynamic::Library<'a>>,
    names: input::Names<'a>,
}

struct ResolvedOptions {
    options: Options,
    script: Option<script::Script>,
    policy: export::Policy,
    page: u64,
}

fn resolve_options(mut options: Options) -> Result<ResolvedOptions> {
    let script = options
        .script
        .as_deref()
        .map(script::Script::parse)
        .transpose()?;
    if let Some(entry) = options
        .entry_override
        .as_ref()
        .or_else(|| script.as_ref().and_then(|s| s.entry.as_ref()))
    {
        options.entry.clone_from(entry);
    }
    validate_entry(&options.entry)?;
    let arm = options.machine == Machine::Aarch64;
    if arm && options.interpreter == "/lib64/ld-linux-x86-64.so.2" {
        options.interpreter = "/lib/ld-linux-aarch64.so.1".into();
    }
    if options.merge_constants && (arm || script.is_some()) {
        return fail_kind(
            ErrorKind::Unsupported,
            "constant merging requires default-layout x86-64 ELF output",
        );
    }
    if options.map && script.is_some() {
        return fail_kind(
            ErrorKind::Unsupported,
            "a link map with a linker script is unsupported",
        );
    }
    let page = options
        .max_page_size
        .unwrap_or(if arm { 65536 } else { PAGE });
    if !page.is_power_of_two() || !(PAGE..=LIMIT).contains(&page) {
        return fail_kind(
            ErrorKind::InvalidOption,
            format!(
                "invalid ELF maximum page size {page}: expected a power of two between 4096 and {LIMIT}"
            ),
        );
    }
    if script.is_none() && !BASE.is_multiple_of(page) {
        return fail_kind(
            ErrorKind::InvalidOption,
            "maximum page size is incompatible with the default ELF base address",
        );
    }
    Ok(ResolvedOptions {
        policy: export::Policy::new(&options)?,
        options,
        script,
        page,
    })
}

pub fn link(inputs: &[Input<'_>], options: Options) -> Result<Executable> {
    if inputs.is_empty() {
        return fail_kind(ErrorKind::InvalidInput, "no input objects");
    }
    let resolved = resolve_options(options)?;
    let undefined = resolved.options.demanded();
    let entry = resolved.options.entry.clone();
    let prepared = input::prepare(inputs, &entry, &undefined)?;
    link_prepared(&prepared, resolved)
}

/// Link an ordered selection without repeating archive and interface preparation.
/// The same immutable selection may be linked repeatedly with layout options.
///
/// # Errors
/// Returns the ordinary link errors, or an error when the effective entry differs
/// from the entry used to prepare the selection. Script and explicit entry
/// overrides are resolved before checking that contract.
pub fn link_selected(selection: &Selection<'_>, options: Options) -> Result<Executable> {
    if selection.inputs.is_empty() {
        return fail_kind(ErrorKind::InvalidInput, "no input objects");
    }
    let resolved = resolve_options(options)?;
    if selection.entry != resolved.options.entry {
        return fail_kind(
            ErrorKind::InvalidOption,
            "prepared ELF selection entry does not match effective link entry",
        );
    }
    link_prepared(&selection.prepared, resolved)
}

/// Selected definition of each global name, as `(unit, symbol)`. Every name has
/// a number, which `Symbol::id` holds, so a lookup from a symbol needs no hash.
#[derive(Default)]
struct Globals<'a> {
    names: input::Names<'a>,
    /// Absent for a name that is only referenced or was collected.
    definitions: Vec<Option<(u32, u32)>>,
}

impl<'a> Globals<'a> {
    fn new(names: input::Names<'a>) -> Self {
        let definitions = vec![None; names.list().len()];
        Self { names, definitions }
    }
    fn id(&mut self, name: &'a str) -> u32 {
        let id = self.names.id(input::Name::new(name));
        self.definitions.resize(self.names.list().len(), None);
        id
    }
    fn at(&self, id: u32) -> Option<(usize, usize)> {
        self.definitions[id as usize].map(|(unit, symbol)| (unit as usize, symbol as usize))
    }
    fn definition(&self, id: u32, name: &str) -> Option<(usize, usize)> {
        if id == UNBOUND {
            self.get(name)
        } else {
            self.at(id)
        }
    }
    fn get(&self, name: &str) -> Option<(usize, usize)> {
        self.at(self.names.get(input::Name::new(name))?)
    }
    /// The definition with the name as the inputs hold it.
    fn entry(&self, name: &str) -> Option<(&'a str, (usize, usize))> {
        let id = self.names.get(input::Name::new(name))?;
        Some((self.names.list()[id as usize].text, self.at(id)?))
    }
    fn contains_key(&self, name: &str) -> bool {
        self.get(name).is_some()
    }
    fn set(&mut self, id: u32, (unit, symbol): (usize, usize)) {
        // Both number entries of ELF tables, whose indices are 32-bit.
        self.definitions[id as usize] = Some((unit as u32, symbol as u32));
    }
    /// Returns the name's number.
    fn insert(&mut self, name: &'a str, key: (usize, usize)) -> u32 {
        let id = self.id(name);
        self.set(id, key);
        id
    }
    /// The defined names in the order the inputs first mention them.
    fn iter(&self) -> impl Iterator<Item = (&'a str, (usize, usize))> {
        let definitions = self.names.list().iter().zip(&self.definitions);
        definitions.filter_map(|(&name, key)| {
            let (unit, symbol) = (*key)?;
            Some((name.text, (unit as usize, symbol as usize)))
        })
    }
    fn retain(&mut self, mut keep: impl FnMut((usize, usize)) -> bool) {
        for key in &mut self.definitions {
            if let Some((unit, symbol)) = *key
                && !keep((unit as usize, symbol as usize))
            {
                *key = None;
            }
        }
    }
}

impl<'a> FromIterator<(&'a str, (usize, usize))> for Globals<'a> {
    fn from_iter<I: IntoIterator<Item = (&'a str, (usize, usize))>>(entries: I) -> Self {
        let mut globals = Self::default();
        for (name, key) in entries {
            globals.insert(name, key);
        }
        globals
    }
}
/// The selected globals in name order, for output that lists them.
type OrderedGlobals<'a> = Vec<(&'a str, (usize, usize))>;

/// Consecutive records of `.symtab` with their parts of `.strtab` and
/// `.symtab_shndx`.
#[derive(Default)]
struct SymbolPart {
    /// Each name counts from the start of `strings`.
    symbols: Vec<u8>,
    strings: Vec<u8>,
    extended: Vec<u32>,
}

impl SymbolPart {
    /// The null record.
    fn null() -> Self {
        Self {
            symbols: vec![0; 24],
            strings: vec![0],
            extended: vec![0],
        }
    }

    fn push(&mut self, name: &str, entry: Entry) -> Result<()> {
        let (info, other, index, absolute, value, size) = entry;
        self.symbols.extend_from_slice(&symbol_record(
            string(&mut self.strings, name),
            info,
            other,
            symbol_section(index, absolute, &mut self.extended)?,
            value,
            size,
        ));
        Ok(())
    }
}

/// The output symbol table.
struct SymbolTable {
    parts: Vec<SymbolPart>,
    /// The index of the first symbol that is not local.
    first_global: u32,
}

fn ordered<'a>(globals: &Globals<'a>) -> OrderedGlobals<'a> {
    let mut ordered: OrderedGlobals<'a> = globals.iter().collect();
    ordered.sort_unstable_by(|a, b| a.0.cmp(b.0));
    ordered
}

/// The selected globals as consecutive runs of the same order as [`ordered`].
fn ordered_runs<'a>(globals: &Globals<'a>) -> Vec<OrderedGlobals<'a>> {
    /// Names that keep one more thread busy while sorting them.
    const NAMES_PER_WORKER: usize = 1 << 11;
    /// Names read for each boundary between runs, so that the runs are even.
    const SAMPLES: usize = 16;
    let count = globals.definitions.len();
    let runs = 4 * crate::parallel::workers(count, NAMES_PER_WORKER).min(MAX_WORKERS);
    if runs <= 4 {
        return vec![ordered(globals)];
    }
    let names = globals.names.list();
    let samples = names.iter().step_by((count / (runs * SAMPLES)).max(1));
    let mut samples: Vec<_> = samples.map(|name| name.text).collect();
    samples.sort_unstable();
    let bounds = samples.chunks(SAMPLES).skip(1).map(|chunk| chunk[0]);
    let bounds: Vec<_> = bounds.take(runs - 1).collect();
    let parts = parallel_chunks(&globals.definitions, |first, chunk| {
        let mut parts = vec![Vec::new(); bounds.len() + 1];
        for (name, key) in names[first..].iter().zip(chunk) {
            if let Some((unit, symbol)) = *key {
                let run = bounds.partition_point(|&bound| bound <= name.text);
                parts[run].push((name.text, (unit as usize, symbol as usize)));
            }
        }
        vec![parts]
    });
    parallel_map(
        (0..=bounds.len()).collect(),
        |&run| parts.iter().map(|part| part[run].len()).sum(),
        NAMES_PER_WORKER,
        |run| {
            let names = parts.iter().map(|part| &part[run][..]);
            let mut names = names.collect::<Vec<_>>().concat();
            names.sort_unstable_by(|a, b| a.0.cmp(b.0));
            names
        },
    )
}
/// Size and alignment of each common symbol.
type Commons<'a> = BTreeMap<&'a str, (u64, u64)>;
/// Output `(section, offset)` of each placed common symbol.
type CommonLocations<'a> = BTreeMap<&'a str, (usize, u64)>;

/// Allocated input sections and the metadata parsed with them. Section
/// indices in `sections`, `unwind_sections`, `sframe_section`, `note_plan` and
/// each `Unit::sections` agree until a phase renumbers them.
struct Parsed<'a> {
    sections: Vec<Section<'a>>,
    units: Vec<Unit<'a>>,
    unwind_sections: BTreeMap<usize, unwind::Frames>,
    sframe_section: Option<(usize, sframe::Table)>,
    warnings: Vec<String>,
    note_plan: notes::Plan,
    object_properties: Vec<notes::Properties>,
    gnu_symbols: bool,
}

/// `(p_type, p_flags, p_offset, p_filesz, p_memsz, p_align)`.
type ProgramHeader = (u32, u32, u64, u64, u64, u64);

/// The `.got` output section and the slot offset of each selected
/// `(unit, symbol)` that is not an import.
struct Got {
    tls: tls::Plan,
    section: usize,
    slots: BTreeMap<(usize, usize), u64>,
}

/// Link phases, in order: `parse_units`, `resolve_globals`, `collect` (GC),
/// `merge_metadata` (unwind and SFrame), `allocate_commons`, `plan_imports`,
/// `plan_got`, dynamic and note preparation, `layout`, then the `Placed`
/// phases that write bytes and `program_headers`.
fn link_prepared(prepared: &Prepared<'_>, resolved: ResolvedOptions) -> Result<Executable> {
    let ResolvedOptions {
        options,
        script,
        policy,
        page,
    } = resolved;
    let arm = options.machine == Machine::Aarch64;
    let inputs = &prepared.inputs;
    let libraries = &prepared.libraries;
    for library in libraries {
        if library.arm != arm {
            return fail_kind(
                ErrorKind::InvalidInput,
                "shared library architecture does not match output",
            );
        }
    }
    if script.is_some()
        && (arm || !libraries.is_empty() || options.gc_sections || options.pie || options.shared)
    {
        return fail_kind(
            ErrorKind::Unsupported,
            "scripts currently require static x86-64 output without --gc-sections",
        );
    }
    let mut parsed = parse_units(inputs, prepared.names.list(), arm)?;
    let moves = options.pie || options.shared;
    let dynamic_output = !libraries.is_empty() || moves;
    if parsed.gnu_symbols && script.is_some() {
        return Err("GNU IFUNC and UNIQUE definitions are unsupported with linker scripts".into());
    }
    let (mut globals, mut commons) = resolve_globals(&mut parsed.units, prepared.names.clone())?;
    defsym::apply(&options.defined, &mut parsed.units, &mut globals)?;
    let versions = policy.apply(&mut parsed.units, &globals)?;
    if let Some(script) = script {
        return link_script(script, parsed, globals, commons, &options);
    }
    let mut sframe_targets = collect(
        &mut parsed,
        &mut globals,
        &mut commons,
        &options,
        Exports::new(&options, &policy, libraries),
    )?;
    merge_metadata(&mut parsed, &mut sframe_targets, options.gc_sections)?;
    let Parsed {
        mut sections,
        mut units,
        unwind_sections,
        sframe_section,
        mut warnings,
        mut note_plan,
        object_properties,
        gnu_symbols,
    } = parsed;
    if options.strip_debug || options.strip_all {
        for unit in &mut units {
            unit.debug.retain(|input| !input.debug_info());
        }
    }
    debug::inflate(&mut units, &mut warnings);
    if options.merge_constants {
        merge::constants(&mut sections, &mut units, &globals);
    }
    let (common_locations, common_sizes) =
        allocate_commons(&mut sections, &units, &globals, commons)?;
    let undefined = undefined_symbols(&units, &globals);
    let bounds = bounds::symbols(&sections, &units, &undefined, dynamic_output)?;
    // A shared library's TLS block has no fixed thread-pointer offset, so
    // general- and local-dynamic accesses stay as they are.
    if !arm && !options.shared {
        relax::tls(&mut sections, &mut units, &globals)?;
    }
    let mut imports = plan_imports(
        &units,
        &globals,
        &undefined,
        &bounds,
        libraries,
        &options,
        &policy,
        dynamic_output,
    )?;
    let used = used_libraries(libraries, &mut imports);
    // The first instructions of a static PIE run before its GOT is relocated,
    // so they must not depend on it.
    let static_pie = !arm && options.pie && options.no_interpreter;
    let direct_got = if !arm && options.relax_got || static_pie {
        relax::got(&sections, &mut units, &globals, &imports)?
    } else {
        relax::Direct::default()
    };
    // GOT keys retain selected raw identities, including independent locals.
    // Build after the final symbol/section rewrites; address validation stays lazy.
    let selected = selected::Index::new(&units, &globals, &imports, arm);
    check_property_references(&units, &globals, &selected, libraries)?;
    let got = plan_got(
        &mut sections,
        &units,
        &selected,
        arm,
        options.pie,
        options.shared,
    )?;
    let ibt = !arm && (gnu_symbols || dynamic_output) && notes::ibt(&object_properties);
    let iplt = if gnu_symbols {
        ifunc::Plan::prepare(&mut sections, &units, &selected, arm, ibt, dynamic_output)?
    } else {
        None
    };
    let (absolute, direct) = if dynamic_output {
        absolute_imports(&units, &sections, &selected, &imports, &options)?
    } else {
        Default::default()
    };
    let relative = if moves {
        // The loader writes relocated addresses into GOT slots.
        sections[got.section].flags |= 1;
        let linker_symbol = |name: &str| {
            bounds.contains_key(name) || matches!(name, "_GLOBAL_OFFSET_TABLE_" | "_DYNAMIC")
        };
        pie::plan(
            &units,
            &sections,
            &selected,
            &got,
            &direct.copied,
            &linker_symbol,
            arm,
        )?
    } else {
        pie::Plan::default()
    };
    let mut dynamic = if !dynamic_output {
        None
    } else {
        let exports = Exports::new(&options, &policy, libraries);
        let definitions = dynamic_definitions(
            &units,
            &globals,
            &common_sizes,
            exports,
            &versions,
            iplt.as_ref(),
        );
        let lifecycle = lifecycle::Plan::new(&sections, &units, &globals)?;
        Some(dynamic::Dynamic::prepare(
            &mut sections,
            &imports,
            definitions,
            libraries,
            &used,
            &options,
            policy.versions(),
            absolute
                + got.tls.relocation_count(&selected)?
                + relative.count()
                + iplt.as_ref().map_or(0, ifunc::Plan::relocation_count),
            &direct,
            ibt,
            lifecycle,
        )?)
    };
    let unwind_header = unwind::prepare(&mut sections, &unwind_sections)?;
    note_plan.prepare(
        &mut sections,
        &object_properties,
        iplt.is_some()
            || dynamic.as_ref().is_some_and(dynamic::Dynamic::has_stubs)
            || arm && got.tls.has_resolver(),
        &options.build_id,
    )?;
    let mut erratum =
        (arm && options.fix_cortex_a53_843419).then(|| erratum::Plan::new(&mut sections));
    let protect = dynamic.is_some();
    let base = image_base(&options);
    // Program headers: PHDR, INTERP and DYNAMIC for dynamic output, up to four
    // LOADs, TLS, GNU_EH_FRAME, GNU_SFRAME, notes, GNU_RELRO and GNU_STACK.
    let phnum = 4
        + usize::from(tls_header(&sections).is_some())
        + usize::from(unwind_header.is_some())
        + usize::from(sframe_section.is_some())
        + note_plan.header_count()
        + if protect { 5 } else { 1 };
    let header_space = (64 + 56 * phnum) as u64;
    let linked = linked_sections(&units);
    let shapes = Shapes::new(&sections);
    let mut laid_out = layout(
        &mut sections,
        &shapes,
        &linked,
        page,
        header_space,
        protect,
        base,
    )?;
    if let Some(erratum) = &mut erratum {
        while erratum.scan(&mut sections, &units)? {
            laid_out = layout(
                &mut sections,
                &shapes,
                &linked,
                page,
                header_space,
                protect,
                base,
            )?;
        }
    }
    let Layout {
        segments,
        placement,
        relro,
    } = laid_out;
    let mut linker_symbols: BTreeMap<_, _> = bounds
        .into_iter()
        .map(|(name, bound)| (name, bound.place(&sections, &placement, got.section, base)))
        .collect();
    linker_symbols.insert(
        "_GLOBAL_OFFSET_TABLE_".into(),
        (Some(got.section), base + sections[got.section].offset),
    );
    if let Some(d) = &dynamic {
        linker_symbols.insert(
            "_DYNAMIC".into(),
            (Some(d.table), base + sections[d.table].offset),
        );
    }
    let headers = Headers::new(&sections, &shapes, placement, dynamic.as_ref());
    let placed = Placed {
        tls: tls_header(&sections),
        sections: &sections,
        units: &units,
        globals: &globals,
        selected: &selected,
        linker_symbols: &linker_symbols,
        iplt: iplt.as_ref(),
        common_locations: &common_locations,
        common_sizes: &common_sizes,
        relative: &relative,
        direct_got: &direct_got,
        base,
        headers: &headers,
        segments: &segments,
        arm,
    };
    // A shared library needs no entry point.
    let entry = if options.shared && !globals.contains_key(options.entry.as_str()) {
        0
    } else {
        placed.entry(&options.entry)?
    };
    let file_end = segments
        .iter()
        .map(|s| s.file_end - s.skip)
        .max()
        .unwrap_or(header_space)
        .max(header_space);
    let mut bytes = placed.blank_image(file_end, arm);
    let written = placed.write_sections(&mut bytes, &got, dynamic.as_ref(), arm);
    let symbols = (!options.strip_all).then(|| placed.symbols(options.discard));
    // Report failures in the order of the serial phases: GOT slots, TLS
    // slots, then relocations. Import relocations follow the TLS ones.
    let slot_relocations = placed.got_slots(&mut bytes, &got)?;
    if let Some(d) = dynamic.as_mut() {
        d.relocations.extend(slot_relocations);
    }
    got.tls.emit(&placed, &mut bytes, &mut dynamic)?;
    let resolvers = match &iplt {
        Some(iplt) => iplt.emit(&placed, &mut bytes)?,
        None => Vec::new(),
    };
    if let Some((_, error)) = written.error {
        return Err(error);
    }
    if let Some(erratum) = &erratum {
        erratum.emit(&sections, &mut bytes)?;
    }
    if let Some(d) = dynamic.as_mut() {
        d.relocations.extend(
            written
                .imports
                .into_iter()
                .map(|(_, relocation)| relocation),
        );
    }
    if let Some((section, table)) = &sframe_section {
        table.finish(
            &mut bytes,
            *section,
            &sections,
            sframe_targets.as_ref().unwrap(),
            base,
        )?;
    }
    let exported = dynamic
        .as_ref()
        .map(|d| placed.dynamic_exports(d))
        .transpose()?
        .unwrap_or_default();
    if let Some(d) = dynamic.as_mut() {
        d.emit(&mut bytes, &sections, &exported, &headers.of, resolvers)?;
    }
    if let Some(header) = unwind_header {
        unwind::emit(&mut bytes, &sections, &unwind_sections, header, base)?;
    }
    let debug = debug::Layout::new(&units);
    let (shoff, section_headers) =
        placed.tables(&mut bytes, dynamic.as_ref(), &exported, &debug, symbols)?;
    let phdrs = program_headers(
        &sections,
        &segments,
        page,
        header_space,
        dynamic.as_ref(),
        unwind_header,
        sframe_section.as_ref().map(|(section, _)| *section),
        &note_plan,
        relro,
        options.stack_size,
    )?;
    write_file_header(
        &mut bytes,
        options.machine,
        if gnu_symbols {
            object::elf::ELFOSABI_GNU
        } else {
            os_abi(sections.iter().map(|s| s.flags))
        },
        Some((entry, phdrs.len())),
        (shoff, section_headers),
    );
    if options.pie || options.shared {
        put16(&mut bytes, 16, object::elf::ET_DYN);
    }
    for (index, mut header) in phdrs.into_iter().enumerate() {
        let address = if header.0 == object::elf::PT_GNU_STACK {
            0
        } else {
            base + header.2
        };
        header.2 = file_offset(&segments, header.2);
        write_program_header(&mut bytes, index, header, [address, address]);
    }
    let mut pending_build_id = match (note_plan.build_id, &options.build_id) {
        (Some(note), BuildId::Sha1 | BuildId::Short) => Some(PendingBuildId {
            offset: file_offset(&segments, sections[note].offset) as usize + 16,
            length: options.build_id.len(),
        }),
        _ => None,
    };
    if !options.defer_build_id
        && let Some(id) = pending_build_id.take()
    {
        let digest = id.compute(&bytes);
        bytes[id.offset..][..digest.len()].copy_from_slice(&digest);
    }
    let map = options
        .map
        .then(|| map::write(&placed, &debug, &bytes))
        .transpose()?;
    Ok(Executable {
        bytes,
        warnings,
        map,
        pending_build_id,
    })
}

/// The SHA-1 digest of the SHA-1 digests of each MiB of `bytes`, which threads
/// can compute side by side.
fn tree_digest(bytes: &[u8]) -> [u8; 20] {
    use sha1::{Digest, Sha1};
    const CHUNK: usize = 1 << 20;
    let digests = parallel_map(
        bytes.chunks(CHUNK).collect(),
        |chunk| chunk.len(),
        CHUNK,
        |chunk| <[u8; 20]>::from(Sha1::digest(chunk)),
    );
    Sha1::digest(digests.concat()).into()
}

/// Map consecutive parts of `items`, given with the index of their first item,
/// to lists, and join those in order.
fn parallel_chunks<T: Sync, R: Send>(
    items: &[T],
    apply: impl Fn(usize, &[T]) -> Vec<R> + Sync,
) -> Vec<R> {
    /// Items that keep one more thread busy.
    const ITEMS_PER_WORKER: usize = 1 << 13;
    let workers = crate::parallel::workers(items.len(), ITEMS_PER_WORKER).min(MAX_WORKERS);
    if workers <= 1 {
        return apply(0, items);
    }
    let size = items.len().div_ceil(4 * workers).max(1);
    let chunks = items.chunks(size).enumerate();
    let mut parts = crate::parallel::map_with_workers(
        chunks.map(|(i, chunk)| (i * size, chunk)).collect(),
        |(_, chunk)| chunk.len(),
        workers,
        |(first, chunk)| apply(first, chunk),
    );
    if parts.len() == 1 {
        return parts.remove(0);
    }
    let mut joined = Vec::with_capacity(parts.iter().map(Vec::len).sum());
    for mut part in parts {
        joined.append(&mut part);
    }
    joined
}

/// The most threads one phase uses. The phases read inputs and fill new memory,
/// so more threads add page faults and allocator arenas but no speed.
const MAX_WORKERS: usize = 8;

/// Symbols that keep one more thread busy while writing their records.
const NAMED_PER_WORKER: usize = 1 << 12;

/// Symbols or relocations that keep one more thread busy while scanning them.
const SYMBOLS_PER_WORKER: usize = 1 << 15;

fn parallel_map<T: Send, R: Send>(
    items: Vec<T>,
    cost: impl Fn(&T) -> usize,
    grain: usize,
    apply: impl Fn(T) -> R + Sync,
) -> Vec<R> {
    let total = items.iter().map(&cost).fold(0, usize::saturating_add);
    let workers = crate::parallel::workers(total, grain).min(MAX_WORKERS);
    crate::parallel::map_with_workers(items, cost, workers, apply)
}

/// Parse and validate every input object. Output section indices are assigned
/// in input order.
fn parse_units<'a, 'data: 'a>(
    inputs: &'a [input::Named<'data>],
    names: &[input::Name<'data>],
    arm: bool,
) -> Result<Parsed<'a>> {
    // An object's parse is independent of the others except for its output
    // section numbers, SFrame merging and the single ABI note check. Parse
    // each object alone, in parallel for large links, then renumber and
    // check while absorbing them in input order.
    const BYTES_PER_WORKER: usize = 1 << 20;
    let alone = parallel_map(
        inputs.iter().collect(),
        |input| input.bytes.len(),
        BYTES_PER_WORKER,
        |input| {
            let mut parsed = Parsed::empty();
            let mut properties = notes::Properties::new();
            let unit = parsed.parse_unit(input, names, arm, &mut properties).ok()?;
            Some((parsed, unit, properties))
        },
    );
    let mut parsed = Parsed::empty();
    let count = |object: &Option<(Parsed, _, _)>| object.as_ref().map_or(0, |o| o.0.sections.len());
    parsed.sections.reserve(alone.iter().map(count).sum());
    for object in alone {
        let Some((alone, unit, properties)) = object else {
            return parse_units_serially(inputs, names, arm);
        };
        if !parsed.absorb(alone, unit, properties) {
            return parse_units_serially(inputs, names, arm);
        }
    }
    Ok(parsed)
}

/// Parse in input order, failing at the first error. Every failed link takes
/// this path, so it reports the same error that a serial parse always did.
fn parse_units_serially<'a, 'data: 'a>(
    inputs: &'a [input::Named<'data>],
    names: &[input::Name<'data>],
    arm: bool,
) -> Result<Parsed<'a>> {
    let mut parsed = Parsed::empty();
    for input in inputs {
        let mut properties = notes::Properties::new();
        let unit = parsed
            .parse_unit(input, names, arm, &mut properties)
            .map_err(|e| e.with_context(&input.name))?;
        parsed.units.push(unit);
        parsed.object_properties.push(properties);
    }
    Ok(parsed)
}

impl<'a> Parsed<'a> {
    fn empty() -> Self {
        Self {
            sections: Vec::new(),
            units: Vec::new(),
            unwind_sections: BTreeMap::new(),
            sframe_section: None,
            warnings: Vec::new(),
            note_plan: notes::Plan::default(),
            object_properties: Vec::new(),
            gnu_symbols: false,
        }
    }

    /// Append one object parsed alone, renumbering its output sections after
    /// the ones already present. Returns false when the object adds a second
    /// SFrame producer or ABI note. The serial path handles these cases.
    fn absorb(
        &mut self,
        mut alone: Parsed<'a>,
        mut unit: Unit<'a>,
        properties: notes::Properties,
    ) -> bool {
        let base = self.sections.len();
        if alone.sframe_section.is_some() && self.sframe_section.is_some()
            || alone.note_plan.abi.is_some() && self.note_plan.abi.is_some()
        {
            return false;
        }
        if let Some((section, table)) = alone.sframe_section {
            self.sframe_section = Some((section + base, table));
        }
        if let Some(section) = alone.note_plan.abi {
            self.note_plan.abi = Some(section + base);
        }
        for (section, frames) in alone.unwind_sections {
            self.unwind_sections.insert(section + base, frames);
        }
        for section in unit.sections.values_mut() {
            *section += base;
        }
        for reloc in &mut unit.relocs {
            reloc.section += base;
        }
        self.gnu_symbols |= alone.gnu_symbols;
        self.sections.append(&mut alone.sections);
        self.warnings.append(&mut alone.warnings);
        self.units.push(unit);
        self.object_properties.push(properties);
        true
    }

    /// Validate one relocatable object, append its allocated sections, and
    /// return its symbols and relocations. GNU property notes go to `properties`.
    fn parse_unit<'data: 'a>(
        &mut self,
        input: &'a input::Named<'data>,
        names: &[input::Name<'data>],
        arm: bool,
        properties: &mut notes::Properties,
    ) -> Result<Unit<'a>> {
        // `read_object` rejects other files.
        const LITTLE: object::Endianness = object::Endianness::Little;
        let Self {
            sections,
            unwind_sections,
            sframe_section,
            warnings,
            note_plan,
            ..
        } = self;
        let machine = if arm {
            Machine::Aarch64
        } else {
            Machine::X86_64
        };
        let file = input::read_object(input, machine, false)?;
        let group_plan = &input.groups;
        // object ignores REL/RELA tables not linked to its chosen symbol
        // table (and sh_info=0). Validate every association before consuming
        // notes or trusting its per-section relocation iterators.
        let mut allocated = 0;
        let mut relocated = 0;
        for section in file.sections() {
            let raw = section.elf_section_header();
            let kept = |section: &object::read::elf::ElfSection64<'_, '_, object::Endianness>| {
                let flags = section.elf_section_header().sh_flags(file.endian());
                flags & u64::from(object::elf::SHF_ALLOC) != 0
                    && !group_plan.discarded.contains(&section.index().0)
            };
            if !matches!(
                raw.sh_type(file.endian()),
                object::elf::SHT_REL | object::elf::SHT_RELA
            ) {
                allocated += usize::from(kept(&section));
                continue;
            }
            let name = || section.name().unwrap_or("?");
            let link = raw.sh_link(file.endian());
            if link == 0 || link as usize != file.elf_symbol_table().section().0 {
                return Err(format!(
                    "unsupported relocation table {} sh_link {link}: expected the selected SHT_SYMTAB",
                    name()
                ).into());
            }
            let info = raw.sh_info(file.endian());
            let target = file
                .section_by_index(object::SectionIndex(info as usize))
                .map_err(|_| format!("invalid relocation table {} sh_info {info}", name()))?;
            if info == 0
                || matches!(
                    target.elf_section_header().sh_type(file.endian()),
                    object::elf::SHT_REL | object::elf::SHT_RELA
                )
            {
                return Err(
                    format!("unsupported relocation table {} sh_info {info}", name()).into(),
                );
            }
            if kept(&target) {
                // Bounded by the file, whatever the header says.
                relocated += section.data().map_or(0, <[u8]>::len) / 24;
            }
        }
        sections.reserve(allocated);
        let mut unit = Unit {
            name: input.name.clone(),
            sections: Slots::default(),
            symbols: Slots::with_bound(input.ids.len()),
            relocs: Vec::with_capacity(relocated),
            consumed_properties: BTreeSet::new(),
            groups: group_plan.membership.clone(),
            debug: Vec::new(),
            linked: Vec::new(),
        };
        // The first reason this object's debug sections cannot be kept.
        let mut debug_error = None;
        for section in file.sections() {
            if group_plan.discarded.contains(&section.index().0) {
                continue;
            }
            let raw = section.elf_section_header();
            // The sections that relocation tables apply to read them.
            let allocated = raw.sh_flags(file.endian()) & u64::from(object::elf::SHF_ALLOC) != 0;
            if raw.sh_type(file.endian()) == object::elf::SHT_RELA && !allocated {
                let size = section.data().map_err(|e| e.to_string())?.len();
                if raw.sh_entsize(file.endian()) != 24 || !size.is_multiple_of(24) {
                    let name = section.name().unwrap_or("?");
                    return Err(format!("malformed ELF record table {name}").into());
                }
                continue;
            }
            let name = section.name().map_err(|e| e.to_string())?;
            let original_data = section.data().map_err(|e| e.to_string())?;
            let (data, input_size) =
                input.section_contents(section.index().0, original_data, section.size());
            match raw.sh_type(file.endian()) {
                object::elf::SHT_REL => {
                    return Err("REL relocations are unsupported; use RELA".into());
                }
                object::elf::SHT_RELA | object::elf::SHT_SYMTAB
                    if raw.sh_entsize(file.endian()) != 24 || !data.len().is_multiple_of(24) =>
                {
                    return Err(format!("malformed ELF record table {name}").into());
                }
                _ => {}
            }
            let SectionFlags::Elf { sh_flags } = section.flags() else {
                unreachable!()
            };
            if name == ".note.GNU-stack" && sh_flags & 4 != 0 {
                return Err("executable stack requests are unsupported".into());
            }
            let kind = raw.sh_type(file.endian());
            if arm
                && (name == ".eh_frame_hdr"
                    || name == ".sframe"
                    || (name.starts_with(".note.gnu.property") && name != ".note.gnu.property")
                    || kind == 0x70000001)
            {
                return Err(
                    format!("AArch64 ELF input section {name} is not yet supported").into(),
                );
            }
            let sframe = sframe::validate_section(
                name,
                kind,
                sh_flags,
                section.align(),
                raw.sh_entsize(file.endian()),
                raw.sh_link(file.endian()),
                raw.sh_info(file.endian()),
            )?;
            let note = notes::validate(
                name,
                kind,
                sh_flags,
                section.align(),
                raw.sh_entsize(file.endian()),
                raw.sh_link(file.endian()),
                raw.sh_info(file.endian()),
            )?;
            let linux_note = name == ".note.Linux";
            if linux_note {
                notes::linux(data)?;
                section.elf_linked_rela().map_err(|e| e.to_string())?;
                if section.relocations().next().is_some() {
                    return Err("relocations into .note.Linux are unsupported".into());
                }
            }
            if let Some(note) = note {
                end(0, section.size())?;
                if data.len() as u64 != section.size() {
                    return Err(format!("invalid section size for {name}").into());
                }
                section.elf_linked_rela().map_err(|e| e.to_string())?;
                if section.relocations().next().is_some() {
                    return Err(format!("relocations into {name} are unsupported").into());
                }
                match note {
                    notes::Kind::Property => {
                        notes::properties(data, properties, machine)?;
                        unit.consumed_properties.insert(section.index().0);
                        continue;
                    }
                    notes::Kind::Abi => {
                        notes::abi(data)?;
                        if note_plan.abi.replace(sections.len()).is_some() {
                            return Err("additional .note.ABI-tag contracts are unsupported".into());
                        }
                    }
                }
            }
            let lifecycle = lifecycle::validate(
                name,
                kind,
                sh_flags & !u64::from(object::elf::SHF_GROUP),
                section.size(),
                section.align(),
                raw.sh_entsize(file.endian()),
            )?;
            let frame = name == ".eh_frame" || kind == object::elf::SHT_X86_64_UNWIND;
            if name == ".eh_frame_hdr" {
                return Err("input .eh_frame_hdr is unsupported; the linker generates it".into());
            }
            if frame
                && (name != ".eh_frame"
                    || !matches!(
                        kind,
                        object::elf::SHT_PROGBITS | object::elf::SHT_X86_64_UNWIND
                    )
                    || sh_flags & !u64::from(object::elf::SHF_GROUP)
                        != u64::from(object::elf::SHF_ALLOC)
                    || raw.sh_entsize(file.endian()) != 0)
            {
                return Err(".eh_frame requires PROGBITS or SHT_X86_64_UNWIND, SHF_ALLOC only, and no entry size".into());
            }
            if sh_flags & 2 == 0 {
                if metadata_section(name) && kind == object::elf::SHT_PROGBITS {
                    if let Ok(input) = debug_input(&section, name, data, sh_flags, kind, arm) {
                        unit.debug.push(input);
                    }
                } else if name.starts_with(".debug") || name.starts_with(".zdebug") {
                    match debug_input(&section, name, data, sh_flags, kind, arm) {
                        Ok(debug) => unit.debug.push(debug),
                        Err(reason) => debug_error = debug_error.or(Some(reason)),
                    }
                }
                continue;
            }
            if sh_flags & 0x400 != 0
                && (sh_flags & 5 != 1
                    || !matches!(section.elf_section_header().sh_type(file.endian()), 1 | 8))
            {
                return Err(format!("invalid TLS section {name}").into());
            }
            // SHF_WRITE/ALLOC/EXECINSTR/MERGE/STRINGS/LINK_ORDER/GNU_RETAIN. In
            // particular, compression is rejected.
            // Group membership was validated and selected before parsing.
            let link_order = sh_flags & u64::from(object::elf::SHF_LINK_ORDER) != 0;
            let link = raw.sh_link(file.endian()) as usize;
            if link_order && group_plan.discarded.contains(&link) {
                continue;
            }
            if sh_flags & !0x2006b7 != 0 || sh_flags & 5 == 5 {
                return Err(format!("unsupported flags {sh_flags:#x} on {name}").into());
            }
            let bss = matches!(
                section.kind(),
                object::SectionKind::UninitializedData | object::SectionKind::UninitializedTls
            );
            if !lifecycle
                && !sframe
                && note.is_none()
                && !linux_note
                && !matches!(
                    section.kind(),
                    object::SectionKind::Text
                        | object::SectionKind::Data
                        | object::SectionKind::Tls
                        | object::SectionKind::UninitializedTls
                        | object::SectionKind::ReadOnlyData
                        | object::SectionKind::ReadOnlyString
                        | object::SectionKind::UninitializedData
                        | object::SectionKind::Elf(object::elf::SHT_X86_64_UNWIND)
                )
            {
                return Err(format!(
                    "unsupported allocated section {name} ({:?})",
                    section.kind()
                )
                .into());
            }
            let size = end(0, input_size)?;
            let alignment = section.align().max(1);
            align(0, alignment)?;
            if !bss && data.len() as u64 != size {
                return Err(format!("invalid section size for {name}").into());
            }
            if frame {
                if size != 0 && alignment < 4 {
                    return Err(".eh_frame alignment must be at least 4".into());
                }
                let frames = unwind::Frames::parse(data).map_err(|e| format!(".eh_frame: {e}"))?;
                unwind_sections.insert(sections.len(), frames);
            }
            let table = sframe.then(|| sframe::Table::parse(data)).transpose()?;
            let first_reloc = unit.relocs.len();
            // The generic relocation iterator skips malformed tables. Validate
            // explicitly before consuming it so bad inputs cannot mislink.
            let table_entries = section.elf_linked_rela().map_err(|e| e.to_string())?;
            let implicit = section.elf_linked_rel().map_err(|e| e.to_string())?;
            if implicit.iter().any(|r| {
                r.r_type(LITTLE) != 0
                    && group_plan
                        .offset(section.index().0, r.r_offset.get(LITTLE))
                        .is_some()
            }) {
                return Err("REL relocations are unsupported; use RELA".into());
            }
            let filtered = group_plan.frames.get(&section.index().0);
            // One flag per encoded pointer field: a relocation must address a
            // field, so this detects duplicates without an ordered set.
            let frames = unwind_sections.get(&sections.len());
            let mut unwind_relocations = vec![false; frames.map_or(0, |f| f.field_count())];
            let mut sframe_relocations = BTreeSet::new();
            for r in table_entries {
                let offset = r.r_offset.get(LITTLE);
                let offset = match filtered {
                    Some(filtered) => match filtered.offset(offset) {
                        Some(offset) => offset,
                        None => continue,
                    },
                    None => offset,
                };
                let kind = r.r_type(LITTLE, false);
                if kind == 0 {
                    continue;
                }
                if let Some(table) = &table {
                    table.relocation(offset, kind, &mut sframe_relocations)?;
                }
                let width = if arm {
                    aarch64::width(kind)?
                } else {
                    reloc::x86_64::width(kind)?
                };
                let width = if !arm && kind == object::elf::R_X86_64_TLSDESC_CALL {
                    2
                } else {
                    width
                };
                if bss || offset.checked_add(width).is_none_or(|e| e > size) {
                    return Err("relocation field is outside file-backed section data".into());
                }
                if let Some(frames) = frames {
                    // A first relocation at a non-field offset fails here, so a
                    // duplicate always addresses a field, as an offset set would find.
                    let field = frames
                        .field_at(offset)
                        .map_err(|e| format!(".eh_frame: {e}"))?;
                    if std::mem::replace(&mut unwind_relocations[field], true) {
                        return Err("duplicate .eh_frame pointer relocation".into());
                    }
                    frames
                        .check_field(field, kind)
                        .map_err(|e| format!(".eh_frame: {e}"))?;
                }
                let symbol = r.r_sym(LITTLE, false) as usize;
                if symbol == 0 {
                    return Err("unsupported relocation target".into());
                }
                unit.relocs.push(Reloc {
                    section: sections.len(),
                    offset,
                    symbol,
                    kind,
                    addend: r.r_addend.get(LITTLE),
                });
            }
            if let Some(table) = table {
                table.require_relocations(&sframe_relocations)?;
                if let Some((output, combined)) = sframe_section {
                    combined.append(table, *output, &mut unit.relocs[first_reloc..])?;
                    // Only the first producer occupies an output section.
                    // Reconstruction writes the combined bytes before layout.
                    sections[*output].align = sections[*output].align.max(alignment);
                    unit.sections.insert(section.index().0, *output);
                    continue;
                }
                *sframe_section = Some((sections.len(), table));
            }
            if link_order && link != 0 {
                unit.linked.push((section.index().0, link));
            }
            unit.sections.insert(section.index().0, sections.len());
            sections.push(Section {
                merge: (sh_flags & 0x10 != 0)
                    .then_some((raw.sh_entsize(file.endian()), sh_flags & 0x20 != 0)),
                name: Cow::Borrowed(name),
                flags: sh_flags & 0x200407,
                kind,
                align: alignment,
                size,
                bss,
                data: if sframe {
                    Cow::Owned(sframe_section.as_ref().unwrap().1.rebuild()?)
                } else {
                    Cow::Borrowed(data)
                },
                offset: 0,
                file_offset: 0,
            });
        }
        if let Some(reason) = debug_error {
            // A unit's debug sections refer to each other, so keep all or none.
            unit.debug.retain(|input| !input.debug_info());
            warnings.push(format!("{}: omitted debug sections: {reason}", input.name));
        }
        unit.symbols.insert(
            0,
            Symbol {
                name: "",
                section: SymbolSection::Absolute,
                value: 0,
                size: 0,
                info: 0,
                other: 0,
                id: UNBOUND,
            },
        );
        for s in file.symbols() {
            if group_plan.dead_symbol(s.index().0, s.section()) {
                // Surviving named global references rebind through the
                // ordinary global resolver. Locals cannot be substituted.
                if !group_plan.live.contains(&s.index().0) {
                    continue;
                }
                if !s.is_global() && !s.is_weak() {
                    return Err(format!(
                        "reference to discarded COMDAT local `{}` is unsupported",
                        s.name().unwrap_or("?")
                    )
                    .into());
                }
            }
            let SymbolFlags::Elf {
                st_info: info,
                st_other: other,
            } = s.flags()
            else {
                unreachable!()
            };
            if info & 15 == object::elf::STT_TLS
                && s.is_definition()
                && !group_plan.dead_symbol(s.index().0, s.section())
            {
                let valid = s
                    .section()
                    .index()
                    .and_then(|i| unit.sections.get(&i.0))
                    .is_some_and(|&i| is_tls(&sections[i]));
                if !valid {
                    return Err(format!(
                        "TLS symbol {} requires a TLS section",
                        s.name().unwrap_or("?")
                    )
                    .into());
                }
            }
            if info & 15 == object::elf::STT_TLS && s.section() == SymbolSection::Common {
                return Err(format!(
                    "common TLS symbol {} is unsupported; define it in .tbss",
                    s.name().unwrap_or("?")
                )
                .into());
            }
            let ifunc = info & 15 == object::elf::STT_GNU_IFUNC;
            let unique = info >> 4 == object::elf::STB_GNU_UNIQUE;
            if (info >> 4 > 2 && !unique)
                || !matches!(info & 15, 0..=4 | 6 | object::elf::STT_GNU_IFUNC)
                || unique && info & 15 != object::elf::STT_OBJECT
            {
                return Err(format!(
                    "unsupported symbol binding/type for {}",
                    s.name().unwrap_or("?")
                )
                .into());
            }
            if ifunc || unique {
                self.gnu_symbols = true;
                if !group_plan.dead_symbol(s.index().0, s.section()) {
                    let target = s
                        .section()
                        .index()
                        .and_then(|i| unit.sections.get(&i.0))
                        .map(|&index| &sections[index]);
                    if ifunc
                        && !target.is_some_and(|section| {
                            section.permissions() == 5 && !section.bss && s.address() < section.size
                        })
                    {
                        return Err(format!(
                            "IFUNC resolver `{}` must be inside executable code",
                            s.name().unwrap_or("?")
                        )
                        .into());
                    }
                    if unique && target.is_none_or(is_tls) {
                        return Err(format!(
                            "GNU UNIQUE object `{}` requires an allocated non-TLS section",
                            s.name().unwrap_or("?")
                        )
                        .into());
                    }
                }
            }
            // Selection numbered the global names, after renaming.
            let id = input.ids.get(s.index().0).copied().unwrap_or(UNBOUND);
            let name = match names.get(id as usize) {
                Some(name) => name.text,
                None => {
                    let name = input.strings.name(&s)?;
                    let renamed = input.renames.get(name).filter(|_| s.is_undefined());
                    renamed.copied().unwrap_or(name)
                }
            };
            let mut symbol = Symbol {
                name,
                section: if group_plan.dead_symbol(s.index().0, s.section()) {
                    SymbolSection::Undefined
                } else {
                    s.section()
                },
                value: s.address(),
                size: s.size(),
                info,
                other,
                id,
            };
            if let Some(index) = symbol.section.index() {
                let section = file.section_by_index(index).map_err(|e| e.to_string())?;
                if symbol
                    .value
                    .checked_add(symbol.size)
                    .is_none_or(|e| e > section.size())
                {
                    return Err(
                        format!("symbol {} extends outside its section", symbol.name).into(),
                    );
                }
                if let Some(filtered) = group_plan.frames.get(&index.0)
                    && !symbol.rewrite_metadata_offset(|offset| filtered.offset(offset))?
                {
                    continue;
                }
            }
            unit.symbols.insert(s.index().0, symbol);
        }
        Ok(unit)
    }
}

/// Whether the output keeps a nonallocated section that is not debug
/// information, such as the crate metadata in rustc's `.rustc`. The excluded
/// names describe the object file or its producer, not the program.
fn metadata_section(name: &str) -> bool {
    !name.starts_with(".debug")
        && !name.starts_with(".zdebug")
        && !name.is_empty()
        && !matches!(name, ".comment" | ".sframe")
        && ![".note", ".gnu", ".llvm", ".stab", ".rela", ".deplibs"]
            .iter()
            .any(|p| name.starts_with(p))
}

/// Read a nonallocated `.debug_*` or metadata section and its relocations, or say why it
/// cannot be kept.
fn debug_input<'a>(
    section: &object::read::elf::ElfSection64<'a, '_, object::Endianness>,
    name: &'a str,
    data: &'a [u8],
    flags: u64,
    kind: u32,
    arm: bool,
) -> std::result::Result<debug::Input<'a>, String> {
    use object::elf::{SHF_COMPRESSED, SHF_GROUP, SHF_MERGE, SHF_STRINGS, SHT_PROGBITS};
    if name.starts_with(".zdebug") {
        return Err(format!("{name} has the obsolete GNU compression format"));
    }
    let kept = u64::from(SHF_MERGE | SHF_STRINGS);
    if kind != SHT_PROGBITS || flags & !(kept | u64::from(SHF_GROUP | SHF_COMPRESSED)) != 0 {
        return Err(format!("{name} has type {kind} and flags {flags:#x}"));
    }
    if data.len() as u64 != section.size() {
        return Err(format!("{name} has no file contents"));
    }
    let compressed = flags & u64::from(SHF_COMPRESSED) != 0;
    let (data, size, align) = if compressed {
        debug::compression(data).map_err(|reason| format!("{name} {reason}"))?
    } else {
        (data, data.len() as u64, section.align())
    };
    let align = align.max(1);
    if !align.is_power_of_two() {
        return Err(format!("{name} has alignment {align}"));
    }
    section.elf_linked_rela().map_err(|e| e.to_string())?;
    let mut relocs = Vec::new();
    for (offset, r) in section.relocations() {
        let RelocationFlags::Elf { r_type } = r.flags() else {
            unreachable!()
        };
        if r_type == 0 {
            continue;
        }
        let RelocationTarget::Symbol(symbol) = r.target() else {
            return Err(format!("{name} has a relocation without a symbol"));
        };
        if !debug::supported(r_type, arm) || r.has_implicit_addend() {
            return Err(format!("{name} has unsupported relocation {r_type}"));
        }
        let width = if matches!(r_type, 1 | 17 | 257) { 8 } else { 4 };
        if offset.checked_add(width).is_none_or(|end| end > size) {
            return Err(format!("{name} has a relocation outside its contents"));
        }
        relocs.push(Reloc {
            section: 0,
            offset,
            symbol: symbol.0,
            kind: r_type,
            addend: r.addend(),
        });
    }
    let flags = flags & kept;
    Ok(debug::Input {
        section: section.index().0,
        name,
        flags,
        entsize: if flags == 0 {
            0
        } else {
            section
                .elf_section_header()
                .sh_entsize(object::Endianness::Little)
        },
        align,
        data: data.into(),
        compressed,
        size,
        relocs,
    })
}

/// Choose the definition each global name binds to, as `(unit, symbol)`, and
/// the largest size and alignment requested for each common symbol. The chosen
/// definition gets the most constraining visibility of all symbols of its name.
fn resolve_globals<'a>(
    units: &mut [Unit<'a>],
    names: input::Names<'a>,
) -> Result<(Globals<'a>, Commons<'a>)> {
    let mut globals = Globals::new(names);
    let mut commons: Commons = BTreeMap::new();
    let mut visibility: Vec<u8> = Vec::new();
    for (ui, u) in units.iter().enumerate() {
        for (si, s) in u.symbols.iter() {
            if !s.global() {
                continue;
            }
            let id = s.id;
            if s.other & 3 != 0 {
                visibility.resize(globals.definitions.len(), 0);
                let merged = &mut visibility[id as usize];
                *merged = merge_visibility(*merged, s.other);
            }
            if s.rank() == 0 {
                continue;
            }
            if linker_owned(s.name) {
                return Err(format!(
                    "{}: input defines reserved linker-owned symbol `{}`",
                    u.name, s.name
                )
                .into());
            }
            if s.section == SymbolSection::Common {
                align(0, s.value.max(1))?;
                let c = commons.entry(s.name).or_insert((0, 1));
                c.0 = c.0.max(s.size);
                c.1 = c.1.max(s.value.max(1));
            }
            if let Some((prev_u, prev_s)) = globals.at(id) {
                let previous = &units[prev_u].symbols[&prev_s];
                if previous.rank() == 3 && s.rank() == 3 {
                    return fail_kind(
                        ErrorKind::DuplicateSymbol,
                        format!(
                            "{}: duplicate definition `{}` (also in {})",
                            u.name, s.name, units[prev_u].name
                        ),
                    );
                }
                if previous.rank() >= s.rank() {
                    continue;
                }
            }
            globals.set(id, (ui, si));
        }
    }
    for (id, visibility) in visibility.into_iter().enumerate().filter(|(_, v)| *v != 0) {
        if let Some((ui, si)) = globals.at(id as u32) {
            let definition = units[ui].symbols.get_mut(&si).expect("selected definition");
            definition.other = definition.other & !3 | visibility;
        }
    }
    Ok((globals, commons))
}

/// Linker scripts lay out sections themselves and do not support GC, so only
/// the unwind merge and note preparation run before handing over.
fn link_script(
    script: script::Script,
    parsed: Parsed,
    globals: Globals,
    commons: Commons,
    options: &Options,
) -> Result<Executable> {
    let Parsed {
        mut sections,
        mut units,
        mut unwind_sections,
        sframe_section,
        mut warnings,
        mut note_plan,
        object_properties,
        ..
    } = parsed;
    for unit in &units {
        if !options.strip_debug && unit.debug.iter().any(debug::Input::debug_info) {
            warnings.push(format!(
                "{}: omitted debug sections: linker scripts do not keep them",
                unit.name
            ));
        }
    }
    if units.iter().any(|unit| !unit.linked.is_empty()) {
        return Err("SHF_LINK_ORDER sections with linker scripts are unsupported".into());
    }
    if sframe_section.is_some() {
        return Err("SFrame reconstruction with linker scripts is unsupported".into());
    }
    unwind::merge(&mut sections, &mut units, &mut unwind_sections)?;
    if options.build_id != BuildId::None {
        return Err("--build-id with linker scripts is unsupported".into());
    }
    note_plan.prepare(&mut sections, &object_properties, false, &BuildId::None)?;
    script::link(script, sections, units, globals, commons, options, warnings)
}

/// Bind SFrame functions to their original symbols, then run section GC when
/// requested. GC renumbers and drops output sections and remaps `parsed`,
/// `globals` and the returned bindings itself; this phase remaps
/// `note_plan.abi` and drops commons whose global was collected.
fn collect(
    parsed: &mut Parsed,
    globals: &mut Globals,
    commons: &mut Commons,
    options: &Options,
    exports: Exports,
) -> Result<Option<sframe::Bindings>> {
    let Parsed {
        sections,
        units,
        unwind_sections,
        sframe_section,
        note_plan,
        ..
    } = parsed;
    // Bind original identities and validate even dead ranges before GC or merge.
    let mut sframe_targets = sframe_section
        .as_ref()
        .map(|(section, table)| table.bind(*section, units, sections, globals, options.gc_sections))
        .transpose()?;
    if options.gc_sections {
        let remap = gc::collect(
            sections,
            units,
            unwind_sections,
            globals,
            gc::Roots {
                entry: &options.entry,
                undefined: &options.undefined,
                exports,
            },
            sframe_section,
            &mut sframe_targets,
        )?;
        note_plan.abi = note_plan.abi.and_then(|i| remap[i]);
        commons.retain(|name, _| globals.contains_key(name));
    }
    Ok(sframe_targets)
}

/// Merge the input `.eh_frame` sections into one output section. Rebuild
/// SFrame after GC or merging. The merge renumbers output
/// sections and remaps `parsed` itself; this phase remaps `note_plan.abi`, the
/// SFrame section and the SFrame bindings.
fn merge_metadata(
    parsed: &mut Parsed,
    sframe_targets: &mut Option<sframe::Bindings>,
    gc_sections: bool,
) -> Result<()> {
    let Parsed {
        sections,
        units,
        unwind_sections,
        sframe_section,
        note_plan,
        ..
    } = parsed;
    let section_remap = unwind::merge(sections, units, unwind_sections)?;
    note_plan.abi = note_plan.abi.map(|i| section_remap[i]);
    if let Some((section, table)) = sframe_section {
        *section = section_remap[*section];
        sframe_targets
            .as_mut()
            .unwrap()
            .remap(&section_remap.iter().copied().map(Some).collect::<Vec<_>>())?;
        if gc_sections || table.merged {
            let targets = sframe_targets.as_mut().unwrap();
            let indices = table.order(targets, sections);
            table.reconstruct(targets, indices, *section, sections, units)?;
        }
    }
    Ok(())
}

/// Append `.bss.common` and place each common symbol that is still the selected
/// definition. Returns each placed symbol's `(section, offset)` and its size.
fn allocate_commons<'a>(
    sections: &mut Vec<Section>,
    units: &[Unit<'a>],
    globals: &Globals<'a>,
    commons: Commons<'a>,
) -> Result<(CommonLocations<'a>, BTreeMap<&'a str, u64>)> {
    let mut common_locations = BTreeMap::new();
    let mut common_sizes = BTreeMap::new();
    let section = sections.len();
    let common = common_section(
        selected_commons(units, globals, commons),
        align,
        |name, size, offset| {
            common_sizes.insert(name, size);
            common_locations.insert(name, (section, offset));
        },
    )?;
    sections.push(common);
    Ok((common_locations, common_sizes))
}

fn selected_commons<'a>(
    units: &[Unit<'a>],
    globals: &Globals<'a>,
    mut commons: Commons<'a>,
) -> Commons<'a> {
    commons.retain(|name, _| {
        let (unit, symbol) = globals.get(name).expect("common definition");
        units[unit].symbols[&symbol].section == SymbolSection::Common
    });
    commons
}

fn common_section<'a>(
    commons: Commons<'a>,
    align_address: fn(u64, u64) -> Result<u64>,
    mut placed: impl FnMut(&'a str, u64, u64),
) -> Result<Section<'static>> {
    let mut common = Section {
        merge: None,
        name: ".bss.common".into(),
        flags: 3,
        kind: 8,
        align: 1,
        size: 0,
        bss: true,
        data: Vec::new().into(),
        offset: 0,
        file_offset: 0,
    };
    for (name, (size, alignment)) in commons {
        let offset = align_address(common.size, alignment)?;
        placed(name, size, offset);
        common.size = end(offset, size)?;
        common.align = common.align.max(alignment);
    }
    Ok(common)
}

/// Check undefined globals against the linker-defined bounds and the shared
/// libraries, and number the imports in name order starting at 1.
/// The indices of each unit's undefined globals that no input defines.
fn undefined_symbols(units: &[Unit], globals: &Globals) -> Vec<Vec<usize>> {
    parallel_map(
        units.iter().collect(),
        |unit| unit.symbols.bound(),
        SYMBOLS_PER_WORKER,
        |unit| {
            let symbols = unit.symbols.iter();
            symbols
                .filter(|(_, s)| {
                    s.global()
                        && s.section == SymbolSection::Undefined
                        && s.global_definition(globals).is_none()
                })
                .map(|(si, _)| si)
                .collect()
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn plan_imports<'a>(
    units: &[Unit<'a>],
    globals: &Globals<'a>,
    undefined: &[Vec<usize>],
    bounds: &bounds::Symbols,
    libraries: &[dynamic::Library<'a>],
    options: &Options,
    policy: &export::Policy,
    dynamic_output: bool,
) -> Result<BTreeMap<&'a str, dynamic::Import<'a>>> {
    let arm = options.machine == Machine::Aarch64;
    let shared = options.shared;
    // Non-PIC executable startup objects take direct addresses of optional
    // functions. With no DSO provider, these references bind to zero, as in GNU
    // ld. Bind the whole symbol consistently, including any GOT references in
    // other units; PIC-only weak references keep their runtime lookup.
    let mut direct_weak = BTreeSet::new();
    // A hidden reference never looks beyond the executable.
    let mut hidden = BTreeSet::new();
    for (unit, undefined) in units.iter().zip(undefined) {
        // Relaxation removes TLS resolver symbols.
        let undefined = || undefined.iter().filter_map(|si| unit.symbols.get(si));
        hidden.extend(undefined().filter(|s| s.other & 3 != 0).map(|s| s.name));
        if !arm && undefined().any(Symbol::weak) {
            for r in &unit.relocs {
                if matches!(
                    r.kind,
                    object::elf::R_X86_64_32
                        | object::elf::R_X86_64_32S
                        | object::elf::R_X86_64_PC32
                ) && let Some(s) = unit.symbols.get(&r.symbol)
                    && s.global()
                    && s.weak()
                    && s.section == SymbolSection::Undefined
                    && s.info & 15 != object::elf::STT_TLS
                {
                    direct_weak.insert(s.name);
                }
            }
        }
    }
    let mut imports: BTreeMap<&'a str, dynamic::Import<'a>> = BTreeMap::new();
    for (u, undefined) in units.iter().zip(undefined) {
        let relocated = std::cell::OnceCell::new();
        let referenced = |si: usize| {
            let marks: &Vec<bool> = relocated.get_or_init(|| {
                let mut marks = vec![false; u.symbols.bound()];
                for r in &u.relocs {
                    if let Some(mark) = marks.get_mut(r.symbol) {
                        *mark = true;
                    }
                }
                marks
            });
            marks[si]
        };
        for &si in undefined {
            let Some(s) = u.symbols.get(&si) else {
                continue;
            };
            if bounds.contains_key(s.name) {
                continue;
            }
            if linker_owned(s.name) {
                if s.name == "_DYNAMIC" && !dynamic_output && !s.weak() && referenced(si) {
                    return Err(format!(
                        "{}: `_DYNAMIC` requires dynamically linked output",
                        u.name
                    )
                    .into());
                }
                continue;
            }
            let export = libraries
                .iter()
                .enumerate()
                .find_map(|(i, l)| l.exports.get(s.name).map(|e| (i, e)));
            if export.is_none() && !s.weak() {
                // A declaration that nothing uses needs no definition.
                if !referenced(si) {
                    continue;
                }
                // A shared library leaves its undefined symbols to the loader.
                if !shared || options.no_undefined {
                    return fail_kind(
                        ErrorKind::UndefinedSymbol,
                        format!("{}: undefined symbol `{}`", u.name, s.name),
                    );
                }
            }
            if (libraries.is_empty() && !shared)
                || (export.is_none() && s.weak() && direct_weak.contains(s.name))
                || (s.weak() && hidden.contains(s.name))
            {
                continue;
            }
            if hidden.contains(s.name) {
                return Err(format!(
                    "{}: non-default visibility undefined symbol `{}` cannot be imported",
                    u.name, s.name
                )
                .into());
            }
            let (library, kind, version) = match export {
                Some((i, e)) => (Some(i), e.kind, e.version),
                None => (None, s.info & 15, None),
            };
            if (kind == object::elf::STT_TLS) != (s.info & 15 == object::elf::STT_TLS) {
                return Err(format!("TLS type mismatch for import `{}`", s.name).into());
            }
            if !matches!(kind, 0 | 1 | 2 | 6 | 10) {
                return Err(format!(
                    "unsupported shared-library symbol type {kind} for `{}`",
                    s.name
                )
                .into());
            }
            imports
                .entry(s.name)
                .and_modify(|i| i.weak &= s.weak())
                .or_insert(dynamic::Import {
                    index: 0,
                    kind,
                    weak: s.weak(),
                    library,
                    version,
                    defined: false,
                    slot: false,
                    stub: false,
                    slot_offset: None,
                    canonical: false,
                    stub_offset: None,
                    copy: None,
                });
        }
    }
    if shared {
        preemptible_definitions(units, globals, bounds, policy, &mut imports);
    }
    plan_bindings(units, globals, arm, &mut imports);
    for (i, import) in imports.values_mut().enumerate() {
        import.index = (i + 1) as u32;
    }
    Ok(imports)
}

/// Whether `DT_NEEDED` lists each library. An as-needed library must provide
/// an import that some reference requires. Weak imports from the others become
/// lookups in whatever the loader has.
fn used_libraries(
    libraries: &[dynamic::Library<'_>],
    imports: &mut BTreeMap<&str, dynamic::Import<'_>>,
) -> Vec<bool> {
    let mut used: Vec<_> = libraries.iter().map(|l| !l.as_needed).collect();
    for import in imports.values().filter(|i| !i.weak) {
        if let Some(library) = import.library {
            used[library] = true;
        }
    }
    for import in imports.values_mut() {
        if import.library.is_some_and(|library| !used[library]) {
            import.library = None;
            import.version = None;
        }
    }
    used
}

/// Adds a shared library's default-visibility definitions, which another
/// module can preempt, as imports that keep their definition. Hidden and
/// protected definitions bind locally, as do those `policy` binds.
fn preemptible_definitions<'a>(
    units: &[Unit<'a>],
    globals: &Globals<'a>,
    bounds: &bounds::Symbols,
    policy: &export::Policy,
    imports: &mut BTreeMap<&'a str, dynamic::Import<'a>>,
) {
    for (name, (ui, si)) in globals.iter() {
        let s = &units[ui].symbols[&si];
        let kind = s.info & 15;
        let retained = match s.section {
            SymbolSection::Section(i) => units[ui].sections.contains_key(&i.0),
            SymbolSection::Common => true,
            _ => false,
        };
        if s.other & 3 != object::elf::STV_DEFAULT
            || !retained
            || !matches!(kind, 0 | 1 | 2 | 6 | 10)
            || bounds.contains_key(name)
            || linker_owned(name)
            || !policy.preemptible(name, s)
        {
            continue;
        }
        imports.insert(
            name,
            dynamic::Import {
                index: 0,
                kind,
                weak: s.weak(),
                library: None,
                version: None,
                defined: true,
                slot: false,
                stub: false,
                slot_offset: None,
                canonical: false,
                stub_offset: None,
                copy: None,
            },
        );
    }
}

/// Gives each import the GOT slot and stub its references use. A load of
/// the address uses the slot, and any other non-TLS reference except an
/// absolute word uses the stub, which jumps through the slot.
fn plan_bindings<'a>(
    units: &[Unit<'a>],
    globals: &Globals<'a>,
    arm: bool,
    imports: &mut BTreeMap<&'a str, dynamic::Import<'a>>,
) {
    #[derive(Clone, Copy)]
    enum Use {
        /// The symbol does not name an import, or nothing binds it.
        None,
        Unbound,
        Slot,
        Stub,
    }
    let replaceable = imports.values().any(|import| import.defined);
    let bindings = |u: &Unit<'a>| {
        let mut uses = vec![Use::None; u.symbols.bound()];
        let mut any = false;
        for (si, s) in u.symbols.iter() {
            if s.global()
                && (replaceable || s.global_definition(globals).is_none())
                && imports
                    .get(s.name)
                    .is_some_and(|import| import.kind != object::elf::STT_TLS)
            {
                uses[si] = Use::Unbound;
                any = true;
            }
        }
        if !any {
            return Vec::new();
        }
        for r in &u.relocs {
            let Some(used) = uses.get_mut(r.symbol) else {
                continue;
            };
            if matches!(used, Use::None | Use::Stub) {
                continue;
            }
            let (got, absolute) = if arm {
                (aarch64::got(r.kind), r.kind == object::elf::R_AARCH64_ABS64)
            } else {
                (
                    reloc::x86_64::uses_got(r.kind),
                    r.kind == object::elf::R_X86_64_64,
                )
            };
            if tls::model(r.kind, arm).is_some() || absolute {
                continue;
            }
            *used = if got { Use::Slot } else { Use::Stub };
        }
        let bound = uses.iter().enumerate();
        bound
            .filter(|(_, used)| matches!(used, Use::Slot | Use::Stub))
            .map(|(si, used)| (u.symbols[&si].name, matches!(used, Use::Stub)))
            .collect()
    };
    let bound = parallel_map(
        units.iter().collect(),
        |unit| unit.relocs.len() + unit.symbols.bound(),
        SYMBOLS_PER_WORKER,
        bindings,
    );
    for (name, stub) in bound.into_iter().flatten() {
        let import = imports.get_mut(name).expect("known import");
        import.slot = true;
        import.stub |= stub;
    }
}

/// Reject references, from inputs or shared libraries, into GNU property
/// sections that note parsing consumed.
fn check_property_references(
    units: &[Unit],
    globals: &Globals,
    selected: &selected::Index<'_>,
    libraries: &[dynamic::Library<'_>],
) -> Result<()> {
    for (ui, u) in units.iter().enumerate() {
        if !selected.has_invalid(ui) {
            continue;
        }
        for (_, r) in selected.special(ui, u) {
            let selection = selected.get(ui, r.symbol)?;
            let target_unit = selection.key.0;
            let target = selection.definition;
            if matches!(target.section, SymbolSection::Section(i)
                if units[target_unit].consumed_properties.contains(&i.0))
            {
                return Err(format!(
                    "{}: reference into consumed GNU property section for `{}` is unsupported",
                    u.name, target.name
                )
                .into());
            }
        }
    }
    // DSO consumers have no Unit.relocs. Check their dynamic lookups,
    // including preemptible defined symbols, against the selected executable
    // definitions used by native references and dynamic exports. A discarded
    // weak property definition or a same-named local is not the provider.
    for library in libraries {
        for name in &library.references {
            if let Some((ui, si)) = globals.get(name) {
                let target = &units[ui].symbols[&si];
                // Hidden/internal definitions are not executable exports and
                // cannot satisfy a DSO lookup, even with the same name.
                if matches!(target.other & 3, 0 | 3)
                    && matches!(target.section, SymbolSection::Section(i)
                    if units[ui].consumed_properties.contains(&i.0))
                {
                    return Err(format!(
                        "{}: reference into consumed GNU property section for `{name}` is unsupported (provider {})",
                        library.needed, units[ui].name
                    ).into());
                }
            }
        }
    }
    Ok(())
}

/// Assign a GOT slot to each selected non-import target of a GOT relocation and
/// append the `.got` section.
fn plan_got(
    sections: &mut Vec<Section>,
    units: &[Unit],
    selected: &selected::Index<'_>,
    arm: bool,
    pie: bool,
    shared: bool,
) -> Result<Got> {
    let tls = tls::Plan::prepare(sections, units, selected, arm, pie, shared)?;
    let mut got = BTreeMap::new();
    for (ui, u) in units.iter().enumerate() {
        for r in selected.slots(ui, u) {
            if selected::uses_got(r.kind, arm) {
                let selection = selected.get(ui, r.symbol)?;
                if selection.import.is_none() {
                    let next = got.len() as u64 * 8;
                    got.entry(selection.key).or_insert(next);
                }
            }
        }
    }
    let got_section = sections.len();
    let got_size = end(0, got.len() as u64 * 8)?;
    sections.push(Section {
        merge: None,
        name: ".got".into(),
        flags: 2,
        kind: 1,
        align: 8,
        size: got_size,
        bss: false,
        data: vec![0; got_size as usize].into(),
        offset: 0,
        file_offset: 0,
    });
    Ok(Got {
        tls,
        section: got_section,
        slots: got,
    })
}

/// Which visible executable definitions `.dynsym` exports: every one with
/// `--export-dynamic`, otherwise those a linked shared library looks up, as
/// GNU ld and LLD do, and those an option names. Exports are GC roots.
#[derive(Clone, Copy, Default)]
pub(super) struct Exports<'a> {
    all: bool,
    policy: Option<&'a export::Policy>,
    libraries: &'a [dynamic::Library<'a>],
}

impl<'a> Exports<'a> {
    fn new(
        options: &Options,
        policy: &'a export::Policy,
        libraries: &'a [dynamic::Library<'a>],
    ) -> Self {
        Self {
            all: options.export_dynamic || options.shared,
            policy: Some(policy),
            libraries,
        }
    }

    /// The defined globals that can be exported. Unless everything is, few
    /// names qualify, so the lists of names lead.
    fn candidates<'b>(&self, globals: &Globals<'b>) -> Vec<(&'b str, (usize, usize))> {
        if self.all || self.policy.is_some_and(export::Policy::selects) {
            return globals.iter().collect();
        }
        let names = self.libraries.iter().flat_map(|l| &l.references);
        let mut found: Vec<_> = names.filter_map(|name| globals.entry(name)).collect();
        found.sort_unstable();
        found.dedup();
        found
    }

    /// Whether a definition named `name` with `st_other` visibility `other`
    /// is exported.
    pub(super) fn contains(&self, name: &str, other: u8) -> bool {
        matches!(other & 3, 0 | 3)
            && (self.all
                || self.libraries.iter().any(|l| l.references.contains(name))
                || self.policy.is_some_and(|p| p.exports(name)))
    }
}

/// The executable's dynamic symbol definitions: every exported global in a
/// retained section.
fn dynamic_definitions<'a>(
    units: &[Unit<'a>],
    globals: &Globals<'a>,
    common_sizes: &BTreeMap<&'a str, u64>,
    exports: Exports<'_>,
    versions: &crate::fx::Map<&str, u16>,
    iplt: Option<&ifunc::Plan>,
) -> Vec<dynamic::Definition<'a>> {
    let mut definitions = Vec::new();
    let mut candidates = exports.candidates(globals);
    candidates.sort_unstable_by_key(|&(name, _)| name);
    for (name, (ui, si)) in candidates {
        let s = &units[ui].symbols[&si];
        if !exports.contains(name, s.other) {
            continue;
        }
        if matches!(s.section,SymbolSection::Section(i) if !units[ui].sections.contains_key(&i.0)) {
            continue;
        }
        // Other modules must see the address that references here use.
        let info = if iplt.is_some_and(|plan| plan.contains((ui, si))) {
            s.info & !15 | object::elf::STT_FUNC
        } else {
            s.info
        };
        definitions.push(dynamic::Definition {
            name,
            info,
            other: s.other,
            size: common_sizes.get(name).copied().unwrap_or(s.size),
            version: versions
                .get(name)
                .copied()
                .unwrap_or(export::GLOBAL_VERSION),
        });
    }
    definitions
}

/// Count absolute 64-bit relocations against imports in writable data, choose
/// the imported data that needs a copy relocation and the functions whose stub
/// becomes their address, and reject import relocations that would need text
/// relocations.
fn absolute_imports<'a>(
    units: &[Unit<'a>],
    sections: &[Section<'_>],
    selected: &selected::Index<'a>,
    imports: &BTreeMap<&'a str, dynamic::Import<'a>>,
    options: &Options,
) -> Result<(usize, dynamic::Direct<'a>)> {
    let arm = options.machine == Machine::Aarch64;
    let shared = options.shared;
    let pic = |u: &Unit, kind: u32, name: &str| -> crate::Error {
        format!(
            "{}: relocation {kind} against `{name}` cannot be used in a shared library; compile with -fPIC",
            u.name
        )
        .into()
    };
    // Direct data references from non-PIC or PIE code: absolute and
    // PC-relative fields, and AArch64 page and low-12 addressing.
    let direct = |kind: u32, writable: bool| {
        if arm {
            matches!(kind, 258 | 260 | 261 | 273..=278 | 284..=286 | 299)
                || (kind == 257 && !writable)
        } else {
            matches!(kind, 2 | 10 | 11 | 24) || (kind == 1 && !writable)
        }
    };
    // The absolute ones among those. The loader cannot relocate them.
    let fixed = |kind: u32| {
        if arm {
            matches!(kind, 257 | 258)
        } else {
            matches!(kind, 1 | 10 | 11)
        }
    };
    let mut copied = BTreeSet::new();
    let mut functions = BTreeSet::new();
    for (ui, u) in units.iter().enumerate() {
        for r in selected.imported(ui, u) {
            if let Some(name) = selected.get(ui, r.symbol)?.import
                && imports
                    .get(name)
                    .is_some_and(|i| i.kind == object::elf::STT_OBJECT)
                && direct(r.kind, sections[r.section].flags & 1 != 0)
            {
                // A shared library cannot ask for a copy of another module's data.
                if shared {
                    return Err(pic(u, r.kind, name));
                }
                copied.insert(name);
            }
        }
    }
    let mut absolute = 0;
    for (ui, u) in units.iter().enumerate() {
        for r in selected.imported(ui, u) {
            if let Some(name) = selected.get(ui, r.symbol)?.import {
                if selected.get(ui, r.symbol)?.definition.info & 15 == object::elf::STT_TLS {
                    if tls::model(r.kind, arm).is_some() {
                        continue;
                    }
                    return Err(format!(
                        "unsupported relocation {} against imported TLS `{name}`",
                        r.kind
                    )
                    .into());
                }
                if copied.contains(name) {
                    // Every reference resolves to the copy at link time;
                    // GOT loads keep their slot.
                    continue;
                }
                match r.kind {
                    kind if kind == if arm { 257 } else { 1 }
                        && sections[r.section].flags & 1 != 0 =>
                    {
                        absolute += 1
                    }
                    kind if if arm {
                        matches!(kind, 282 | 283)
                    } else {
                        kind == 4
                    } => {}
                    kind if if arm {
                        aarch64::got(kind)
                    } else {
                        matches!(kind, 9 | 41 | 42)
                    } => {}
                    _ if shared => return Err(pic(u, r.kind, name)),
                    kind if direct(kind, sections[r.section].flags & 1 != 0)
                        && !(options.pie && fixed(kind)) =>
                    {
                        functions.insert(name);
                    }
                    _ => {
                        return Err(format!(
                            "{}: relocation {} against imported function `{name}` cannot be used here; compile with -fPIC or -fPIE",
                            u.name, r.kind
                        ).into());
                    }
                }
            }
        }
    }
    Ok((absolute, dynamic::Direct { copied, functions }))
}

fn is_tls(section: &Section) -> bool {
    section.flags & u64::from(object::elf::SHF_TLS) != 0
}

fn tls_header(sections: &[Section]) -> Option<ProgramHeader> {
    let tls: Vec<_> = sections.iter().filter(|s| is_tls(s)).collect();
    let start = tls.iter().map(|s| s.offset).min()?;
    let memory_end = tls.iter().map(|s| s.offset + s.size).max()?;
    let file_end = tls
        .iter()
        .filter(|s| !s.bss)
        .map(|s| s.offset + s.size)
        .max()
        .unwrap_or(start);
    let alignment = tls.iter().map(|s| s.align).max()?;
    Some((
        object::elf::PT_TLS,
        4,
        start,
        file_end - start,
        memory_end - start,
        alignment,
    ))
}

/// Each `SHF_LINK_ORDER` section and the section its `sh_link` names.
fn linked_sections(units: &[Unit]) -> BTreeMap<usize, usize> {
    let output = |unit: &Unit, raw| unit.sections.get(&raw).copied();
    units
        .iter()
        .flat_map(|unit| {
            unit.linked.iter().filter_map(move |&(section, link)| {
                Some((output(unit, section)?, output(unit, link)?))
            })
        })
        .collect()
}

/// `(permissions, initialized sections, zero-filled sections)` of a segment.
type Class = (u32, Vec<usize>, Vec<usize>);

/// Within each output section, put the `SHF_LINK_ORDER` sections in the order
/// of the sections they link to.
fn order_linked(
    sections: &[Section],
    shapes: &Shapes,
    linked: &BTreeMap<usize, usize>,
    classes: &mut [Class],
) {
    if linked.is_empty() {
        return;
    }
    let mut position = vec![0; sections.len()];
    let placed = classes
        .iter()
        .flat_map(|(_, data, zero)| data.iter().chain(zero));
    for (at, &section) in placed.enumerate() {
        position[section] = at;
    }
    for (_, data, zero) in classes {
        for order in [data, zero] {
            let same = |a: &usize, b: &usize| shapes.same_output(sections, *a, *b);
            for run in order.chunk_by_mut(same) {
                let mut members: Vec<_> = run
                    .iter()
                    .copied()
                    .filter(|i| linked.contains_key(i))
                    .collect();
                members.sort_by_key(|i| position[linked[i]]);
                let slots = run.iter_mut().filter(|i| linked.contains_key(i));
                for (slot, member) in slots.zip(members) {
                    *slot = member;
                }
            }
        }
    }
}

struct Layout {
    segments: Vec<Segment>,
    /// Every section, in the order it was placed.
    placement: Vec<usize>,
    /// The image offset and size of the GNU_RELRO range.
    relro: Option<(u64, u64)>,
}

/// Assign each section its image offset (its address minus the image base).
///
/// The first `header_space` bytes hold the file and program headers. The
/// segments are read-only data, code, RELRO data when `protect` is set, then
/// the other writable data and BSS. Each segment starts on a new page of the
/// address space. The code segment also starts and ends on a page boundary in
/// the file, so no data is mapped executable. Other segments continue the file
/// where the previous one ended: file offsets and addresses stay congruent
/// modulo the page size, and the address gap is the segment's `skip`.
fn layout(
    sections: &mut [Section],
    shapes: &Shapes,
    linked: &BTreeMap<usize, usize>,
    page: u64,
    header_space: u64,
    protect: bool,
    base: u64,
) -> Result<Layout> {
    let has_tdata = sections.iter().any(|s| is_tls(s) && !s.bss);
    let tls_align = sections
        .iter()
        .filter(|s| is_tls(s))
        .map(|s| s.align)
        .max()
        .unwrap_or(1);
    let registration_alignments = bounds::alignments(sections);
    // (permissions, initialized sections, zero-filled sections) per segment.
    let mut classes = Vec::new();
    for permissions in [4, 5, 6] {
        let [mut data, mut zero] =
            [false, true].map(|bss| shapes.order(sections, permissions, bss));
        // TLS data ends the initialized sections and TLS zero-fill begins the
        // zero-filled ones, so the TLS template is contiguous.
        data.sort_by_key(|&i| shapes.is_tls(i));
        zero.sort_by_key(|&i| !shapes.is_tls(i));
        if permissions == 6 && protect {
            let (relro, rest): (Vec<_>, Vec<_>) =
                data.into_iter().partition(|&i| shapes.is_relro(i));
            classes.push((permissions, relro, Vec::new()));
            data = rest;
        }
        classes.push((permissions, data, zero));
    }
    order_linked(sections, shapes, linked, &mut classes);
    let mut segments: Vec<Segment> = Vec::new();
    let mut placement = Vec::with_capacity(sections.len());
    let mut relro = None;
    let mut cursor = header_space;
    for (class, (permissions, data, zero)) in classes.into_iter().enumerate() {
        let relro_class = protect && class == 2;
        let (start, skip) = match segments.last() {
            None => (0, 0),
            Some(last) => {
                let file_end = last.file_end - last.skip;
                let file = if permissions == 5 || last.flags == 5 {
                    align(file_end, page)?
                } else {
                    file_end
                };
                // The first address on a new page congruent with `file`.
                let skip = align(align(cursor, page)?.saturating_sub(file), page)?;
                cursor = end(file, skip)?;
                (cursor, skip)
            }
        };
        let mut file_end = cursor;
        for (bss, order) in [(false, data), (true, zero)] {
            let mut first_tls = true;
            for index in order {
                let section = &mut sections[index];
                if is_tls(section) && first_tls {
                    // Align the template base to every TLS contribution.
                    if !bss || !has_tdata {
                        cursor = align_mapped(cursor, tls_align, base)?;
                    }
                    first_tls = false;
                }
                cursor = align_mapped(
                    cursor,
                    registration_alignments
                        .get(&index)
                        .copied()
                        .unwrap_or(section.align),
                    base,
                )?;
                section.offset = cursor;
                section.file_offset = cursor - skip;
                placement.push(index);
                cursor = end(cursor, section.size)?;
                if !bss {
                    file_end = cursor;
                }
            }
        }
        if cursor > start || segments.is_empty() {
            if relro_class {
                // Protect through the end of the last target page RELRO data
                // uses, and extend the enclosing LOAD to cover the padded end.
                let end = align_mapped(cursor, page, base)?;
                cursor = end;
                file_end = end;
                relro = Some((start, end - start));
            }
            segments.push(Segment {
                flags: permissions,
                offset: start,
                file_end,
                memory_end: cursor,
                skip,
            });
        }
    }
    Ok(Layout {
        segments,
        placement,
        relro,
    })
}

/// `(r_offset, symbol, r_type, r_addend)` of a dynamic relocation.
type DynamicRelocation = (u64, u32, u32, i64);

/// What writing the sections produced: dynamic relocations for imports and the
/// first failure, each keyed by `(unit, relocation)`.
#[derive(Default)]
struct Written {
    imports: Vec<((usize, usize), DynamicRelocation)>,
    error: Option<((usize, usize), crate::Error)>,
}

/// Consecutive relocations of one unit that apply to one section.
#[derive(Clone, Default)]
struct RelocationRun {
    unit: usize,
    relocations: std::ops::Range<usize>,
}

/// The relocation runs of every section, in input order.
struct RelocationRuns {
    /// Where the runs of each section start, and the end of the last ones.
    starts: Vec<usize>,
    runs: Vec<RelocationRun>,
}

impl RelocationRuns {
    fn new(units: &[Unit<'_>], sections: usize) -> Self {
        let found = parallel_map(
            units.iter().enumerate().collect(),
            |(_, unit)| unit.relocs.len(),
            gc::RELOCATIONS_PER_WORKER,
            |(unit, u)| {
                let mut found = Vec::new();
                let mut start = 0;
                for run in u.relocs.chunk_by(|a, b| a.section == b.section) {
                    let relocations = start..start + run.len();
                    start = relocations.end;
                    found.push((run[0].section, RelocationRun { unit, relocations }));
                }
                found
            },
        );
        let mut starts = vec![0; sections + 1];
        let mut count = 0;
        for &(section, _) in found.iter().flatten() {
            starts[section] += 1;
            count += 1;
        }
        // The end of each section's runs, which filling them backwards turns
        // into the start.
        let mut end = 0;
        for start in &mut starts {
            end += *start;
            *start = end;
        }
        let mut runs = vec![RelocationRun::default(); count];
        for (section, run) in found.into_iter().flatten().rev() {
            starts[section] -= 1;
            runs[starts[section]] = run;
        }
        Self { starts, runs }
    }

    fn of(&self, section: usize) -> &[RelocationRun] {
        &self.runs[self.starts[section]..self.starts[section + 1]]
    }
}

/// Sections written by one worker, and the image bytes from file offset `base`
/// that cover them.
struct SectionJob<'b> {
    sections: Vec<usize>,
    /// Whether no two sections share image bytes.
    disjoint: bool,
    /// The work to do, in copied bytes.
    cost: usize,
    base: usize,
    bytes: &'b mut [u8],
}

/// Read-only view of the laid-out link, shared by the phases that write bytes.
struct Placed<'a> {
    /// The `PT_TLS` template.
    tls: Option<ProgramHeader>,
    sections: &'a [Section<'a>],
    units: &'a [Unit<'a>],
    globals: &'a Globals<'a>,
    selected: &'a selected::Index<'a>,
    /// Output section (absent for absolute symbols) and virtual address.
    linker_symbols: &'a BTreeMap<String, (Option<usize>, u64)>,
    iplt: Option<&'a ifunc::Plan>,
    common_locations: &'a CommonLocations<'a>,
    common_sizes: &'a BTreeMap<&'a str, u64>,
    relative: &'a pie::Plan,
    direct_got: &'a relax::Direct,
    /// The address of image offset 0.
    base: u64,
    headers: &'a Headers,
    segments: &'a [Segment],
    arm: bool,
}

/// Output section headers. Laid-out sections that are adjacent and share an
/// output name, type and permissions share one header, as GNU ld output
/// sections do.
struct Headers {
    /// The header index of each section, counting the null header.
    of: Vec<usize>,
    /// Each header's sections, in address order.
    groups: Vec<Vec<usize>>,
}

impl Headers {
    fn new(
        sections: &[Section],
        shapes: &Shapes,
        placement: Vec<usize>,
        dynamic: Option<&dynamic::Dynamic>,
    ) -> Self {
        let alone = |i: usize| dynamic.is_some_and(|d| d.section_header(i).is_some());
        let same = |a: usize, b: usize| {
            let (first, second) = (&sections[a], &sections[b]);
            first.kind == second.kind
                && (first.flags ^ second.flags) & 0x407 == 0
                && shapes.same_output(sections, a, b)
        };
        let mut groups: Vec<Vec<usize>> = Vec::new();
        let mut of = vec![0; sections.len()];
        // Whether the last group accepts more sections.
        let mut open = false;
        for i in placement {
            let shared = !alone(i);
            match groups.last_mut() {
                Some(last) if open && shared && same(last[0], i) => last.push(i),
                _ => groups.push(vec![i]),
            }
            of[i] = groups.len();
            open = shared;
        }
        Self { of, groups }
    }
}

impl<'a> Placed<'a> {
    // Output symbol tables already traverse selected definitions or locals.
    // Use those symbols directly instead of looking up and selecting them again.
    fn definition_address(&self, ui: usize, s: &Symbol) -> Result<u64> {
        let Self {
            sections,
            units,
            linker_symbols,
            common_locations,
            ..
        } = self;
        match s.section {
            SymbolSection::Absolute => Ok(s.value),
            SymbolSection::Undefined if s.global() && linker_symbols.contains_key(s.name) => {
                Ok(linker_symbols[s.name].1)
            }
            SymbolSection::Undefined if s.weak() || s.name == TLS_MODULE_BASE => Ok(0),
            SymbolSection::Common => {
                let (section, offset) = common_locations
                    .get(&s.name)
                    .ok_or("unallocated common symbol")?;
                Ok(self.base + sections[*section].offset + offset)
            }
            SymbolSection::Section(index) => {
                let out = units[ui].sections.get(&index.0).ok_or_else(|| {
                    format!(
                        "{}: reference to omitted section for `{}`",
                        units[ui].name, s.name
                    )
                })?;
                if s.info & 15 == object::elf::STT_TLS {
                    let tls = self.tls.ok_or("TLS symbol without template")?;
                    Ok(sections[*out].offset - tls.2 + s.value)
                } else {
                    Ok(self.base + sections[*out].offset + s.value)
                }
            }
            _ => fail_kind(
                ErrorKind::UndefinedSymbol,
                format!("{}: unresolved symbol `{}`", units[ui].name, s.name),
            ),
        }
    }

    // The symbol table and debug records name the resolver itself. Code and
    // data always use a single callable address, including through the GOT.
    fn reference_address(&self, selection: selected::Selection<'_>) -> Result<u64> {
        if selection.definition.ifunc() {
            let iplt = self.iplt.ok_or("missing static IFUNC table")?;
            return Ok(self.base + iplt.stub(self.sections, selection.key)?);
        }
        self.definition_address(selection.key.0, selection.definition)
    }

    fn address(&self, ui: usize, si: usize) -> Result<u64> {
        let selection = self.selected.get(ui, si)?;
        self.definition_address(selection.key.0, selection.definition)
    }

    /// The value of a debug section field that holds symbol `si` of unit
    /// `ui` plus `addend`: an offset into an output debug section, an address,
    /// or `None` when the definition was discarded.
    fn debug_address(
        &self,
        layout: &debug::Layout,
        ui: usize,
        si: usize,
        addend: i64,
    ) -> Option<u64> {
        let s = self.units[ui].symbols.get(&si)?;
        if !s.global()
            && let SymbolSection::Section(index) = s.section
            && let Some(offset) =
                layout.offset(self.units, ui, index.0, s.value.checked_add_signed(addend)?)
        {
            return Some(offset);
        }
        Some(self.address(ui, si).ok()?.wrapping_add_signed(addend))
    }

    /// The entry address, which must lie inside an executable section.
    fn entry(&self, name: &str) -> Result<u64> {
        let Self {
            sections,
            units,
            globals,
            ..
        } = self;
        let (entry_u, entry_s) = globals.get(name).ok_or_else(|| {
            Error::new(
                ErrorKind::UndefinedSymbol,
                format!("missing entry symbol `{}`", name),
            )
        })?;
        let entry_symbol = &units[entry_u].symbols[&entry_s];
        if entry_symbol.ifunc() {
            return Err("an IFUNC cannot be the program entry".into());
        }
        let entry_section = entry_symbol
            .section
            .index()
            .and_then(|i| units[entry_u].sections.get(&i.0))
            .ok_or("entry must be defined in an executable section")?;
        if sections[*entry_section].flags & 4 == 0
            || entry_symbol.value >= sections[*entry_section].size
        {
            return Err("entry must be inside an executable section".into());
        }
        self.address(entry_u, entry_s)
    }

    /// The zero-filled file image, with x86-64 code padding between the
    /// executable sections of each lifecycle group.
    fn blank_image(&self, file_end: u64, arm: bool) -> Vec<u8> {
        // Leave room for the tables, so that adding them copies nothing. Memory
        // that stays unused is never touched.
        let mut bytes = vec![0; (file_end + file_end / 2) as usize];
        bytes.truncate(file_end as usize);
        if !arm {
            lifecycle::code_padding(&mut bytes, self.sections);
        }
        bytes
    }

    /// Copy each section's bytes into place and apply the input relocations
    /// that target it. Sections are independent jobs, run in parallel for
    /// large images. Within a section, relocations apply in (unit,
    /// relocation) order, as one serial pass did, because a field may read
    /// bytes an earlier relocation wrote. Absolute 64-bit references to
    /// imports become dynamic relocations, returned in that order with the
    /// first failure.
    fn write_sections(
        &self,
        bytes: &mut [u8],
        got: &Got,
        dynamic: Option<&dynamic::Dynamic>,
        arm: bool,
    ) -> Written {
        /// Work that keeps one more thread busy, in copied bytes.
        const COST_PER_WORKER: usize = 4 << 20;
        /// The time to apply one relocation, in copied bytes.
        const RELOCATION_COST: usize = 128;
        /// Jobs per thread, so that an expensive one does not end the pass.
        const JOBS_PER_WORKER: usize = 4;
        let sections = self.sections;
        let runs = RelocationRuns::new(self.units, sections.len());
        // Groups are in address order, which file offsets follow.
        let order: Vec<usize> = (self.headers.groups.iter().flatten().copied())
            .filter(|&i| !sections[i].bss && !sections[i].data.is_empty())
            .collect();
        let disjoint = order.windows(2).all(|pair| {
            let first = &sections[pair[0]];
            first.file_offset + first.data.len() as u64 <= sections[pair[1]].file_offset
        }) && (0..sections.len())
            .all(|i| runs.of(i).is_empty() || (!sections[i].bss && !sections[i].data.is_empty()));
        let cost = |i: usize| {
            let relocations: usize = runs.of(i).iter().map(|run| run.relocations.len()).sum();
            sections[i].data.len() + RELOCATION_COST * relocations
        };
        let mut jobs = Vec::new();
        if disjoint {
            let total: usize = order.iter().map(|&i| cost(i)).sum();
            let share = (total / (MAX_WORKERS * JOBS_PER_WORKER)).max(1);
            let mut rest = &mut *bytes;
            let mut consumed = 0;
            let mut order = &order[..];
            while !order.is_empty() {
                let mut planned = 0;
                let count = order
                    .iter()
                    .take_while(|&&i| {
                        let more = planned < share;
                        planned += cost(i);
                        more
                    })
                    .count();
                let (batch, later) = order.split_at(count);
                order = later;
                let last = &sections[batch[count - 1]];
                let start = sections[batch[0]].file_offset as usize;
                let end = last.file_offset as usize + last.data.len();
                let (_, tail) = rest.split_at_mut(start - consumed);
                let (field, tail) = tail.split_at_mut(end - start);
                consumed = end;
                rest = tail;
                jobs.push(SectionJob {
                    sections: batch.to_vec(),
                    disjoint,
                    cost: planned,
                    base: start,
                    bytes: field,
                });
            }
        } else {
            // Overlapping file ranges: one serial job in section index order.
            jobs.push(SectionJob {
                sections: (0..sections.len()).collect(),
                disjoint,
                cost: 0,
                base: 0,
                bytes,
            });
        }
        let results = parallel_map(
            jobs,
            |job| job.cost,
            COST_PER_WORKER,
            |job| self.write_job(job, &runs, got, dynamic, arm),
        );
        let mut written = Written::default();
        for result in results {
            written.imports.extend(result.imports);
            if let Some((key, error)) = result.error
                && written.error.as_ref().is_none_or(|(first, _)| key < *first)
            {
                written.error = Some((key, error));
            }
        }
        // Few output sections have imports, and each keeps the input order, so
        // a stable sort finds long sorted runs.
        written.imports.sort_by_key(|&(key, _)| key);
        written
    }

    fn write_job(
        &self,
        job: SectionJob<'_>,
        runs: &RelocationRuns,
        got: &Got,
        dynamic: Option<&dynamic::Dynamic>,
        arm: bool,
    ) -> Written {
        let SectionJob {
            sections: indices,
            disjoint,
            base,
            bytes,
            ..
        } = job;
        let copy = |i: usize, bytes: &mut [u8]| {
            let s = &self.sections[i];
            if !s.bss && !s.data.is_empty() {
                let at = s.file_offset as usize - base;
                let bytes = &mut bytes[at..at + s.data.len()];
                bytes.copy_from_slice(&s.data);
                for run in runs.of(i) {
                    self.direct_got.apply(run.unit, &run.relocations, bytes);
                }
            }
        };
        let mut written = Written::default();
        // Stops at the first failure of `runs`, and keeps the one that comes
        // first in the inputs.
        let mut apply = |runs: &[RelocationRun], bytes: &mut [u8]| {
            for run in runs {
                for ri in run.relocations.clone() {
                    match self.relocate(run.unit, ri, bytes, base, got, dynamic, arm) {
                        Ok(Some(import)) => written.imports.push(((run.unit, ri), import)),
                        Ok(None) => {}
                        Err(error) => {
                            let key = (run.unit, ri);
                            if written.error.as_ref().is_none_or(|(first, _)| key < *first) {
                                written.error = Some((key, error));
                            }
                            return;
                        }
                    }
                }
            }
        };
        if disjoint {
            for &i in &indices {
                copy(i, bytes);
                apply(runs.of(i), bytes);
            }
        } else {
            for &i in &indices {
                copy(i, bytes);
            }
            let mut all: Vec<_> = indices.iter().flat_map(|&i| runs.of(i)).cloned().collect();
            all.sort_unstable_by_key(|run| (run.unit, run.relocations.start));
            apply(&all, bytes);
        }
        written
    }

    /// Apply input relocation `ri` of unit `ui` to `bytes`, which hold the
    /// image from file offset `base`. Returns the dynamic relocation that
    /// replaces an absolute 64-bit reference to an import.
    #[allow(clippy::too_many_arguments)]
    fn relocate(
        &self,
        ui: usize,
        ri: usize,
        bytes: &mut [u8],
        base: usize,
        got: &Got,
        dynamic: Option<&dynamic::Dynamic>,
        arm: bool,
    ) -> Result<Option<DynamicRelocation>> {
        let Self {
            sections,
            units,
            selected,
            ..
        } = self;
        let u = &units[ui];
        let r = &u.relocs[ri];
        let selection = selected.get(ui, r.symbol)?;
        let import = selection.import;
        if let (Some(name), Some(d)) = (import, dynamic)
            && r.kind
                == if arm {
                    object::elf::R_AARCH64_ABS64
                } else {
                    object::elf::R_X86_64_64
                }
            && d.copy_address(name, sections).is_none()
            && sections[r.section].flags & 1 != 0
        {
            let offset = sections[r.section].offset + r.offset;
            let at = (sections[r.section].file_offset + r.offset) as usize - base;
            bytes[at..at + 8].fill(0);
            return Ok(Some((
                self.base + offset,
                d.import(name).index,
                if arm {
                    object::elf::R_AARCH64_ABS64
                } else {
                    object::elf::R_X86_64_64
                },
                r.addend,
            )));
        }
        if !arm && r.kind == object::elf::R_X86_64_TLSDESC_CALL {
            let at = (sections[r.section].file_offset + r.offset) as usize - base;
            if bytes.get(at..at + 2) != Some(&[0xff, 0x10]) {
                return Err("TLSDESC_CALL requires call *(%rax)".into());
            }
        }
        let result = || -> Result<(usize, [u8; 8], usize)> {
            let offset = sections[r.section].offset + r.offset;
            let at = (sections[r.section].file_offset + r.offset) as usize - base;
            let p = i128::from(self.base + offset);
            let mut value = if let Some(model) = tls::model(r.kind, arm) {
                tls::value(self, got, r, ui, model)?
            } else if let (Some(name), Some(d)) = (import, dynamic) {
                if if arm {
                    aarch64::got(r.kind)
                } else {
                    reloc::x86_64::uses_got(r.kind)
                } {
                    i128::from(d.slot(name, sections))
                } else {
                    i128::from(d.stub(name, sections)?)
                }
            } else if if arm {
                aarch64::got(r.kind)
            } else {
                reloc::x86_64::uses_got(r.kind)
            } {
                i128::from(self.base + sections[got.section].offset + got.slots[&selection.key])
            } else {
                i128::from(self.reference_address(selection)?)
            } + i128::from(r.addend);
            let tls_reloc = if arm {
                matches!(r.kind, 523..=538 | 544..=559 | 570..=573)
            } else {
                matches!(r.kind, 17 | 18 | 21 | 23)
            };
            if tls::model(r.kind, arm).is_some() {
                // TLS GOT addressing was resolved separately above.
            } else if tls_reloc {
                if selection.definition.info & 15 != object::elf::STT_TLS || import.is_some() {
                    return Err("TLS relocation requires a defined TLS symbol".into());
                }
                if got.tls.shared
                    && if arm {
                        matches!(r.kind, 544..=559 | 570 | 571)
                    } else {
                        matches!(r.kind, 18 | 23)
                    }
                {
                    return Err(
                        "local-exec TLS relocations cannot be used in a shared library; compile with -fPIC"
                            .into(),
                    );
                }
                let tls = self.tls.ok_or("TLS relocation without template")?;
                if arm && matches!(r.kind, 544..=559 | 570 | 571) {
                    value += i128::from(align(16, tls.5)?);
                } else if matches!(r.kind, 18 | 23) {
                    value -= i128::from(align(tls.4, tls.5)?);
                }
            } else if selection.definition.info & 15 == object::elf::STT_TLS {
                return Err("non-TLS relocation against TLS symbol is unsupported".into());
            }
            if arm {
                let width = aarch64::width(r.kind)? as usize;
                let encoded = aarch64::apply(r.kind, value, p, &bytes[at..at + width])?;
                let mut data = [0u8; 8];
                data[..width].copy_from_slice(&encoded);
                return Ok((at, data, width));
            }
            let field =
                reloc::x86_64::encode(r.kind, value, self.base + offset).map_err(|e| match e {
                    reloc::x86_64::Error::Unsupported => Error::new(
                        ErrorKind::Unsupported,
                        format!("unsupported x86-64 relocation {}", r.kind),
                    ),
                    reloc::x86_64::Error::Overflow => Error::new(
                        ErrorKind::RelocationOverflow,
                        format!(
                            "relocation {} overflow for `{}`",
                            r.kind, u.symbols[&r.symbol].name
                        ),
                    ),
                })?;
            Ok((at, field.bytes, field.width))
        };
        let (at, data, width) = result().map_err(|e| e.with_context(&u.name))?;
        bytes[at..at + width].copy_from_slice(&data[..width]);
        if width == 8 && self.relative.contains(ui, ri) {
            let address = self.base + sections[r.section].offset + r.offset;
            return Ok(Some((
                address,
                0,
                pie::relative_type(arm),
                i64::from_le_bytes(data),
            )));
        }
        Ok(None)
    }

    /// Fill the GOT slots of selected non-import targets. Returns the
    /// relative relocations of a position-independent executable's slots.
    fn got_slots(&self, bytes: &mut [u8], got: &Got) -> Result<Vec<DynamicRelocation>> {
        let sections = self.sections;
        let mut relocations = Vec::new();
        for (&(ui, si), &offset) in &got.slots {
            let vaddr_offset = sections[got.section].offset + offset;
            let at = (sections[got.section].file_offset + offset) as usize;
            if self.relative.slots.contains(&(ui, si)) {
                relocations.push((
                    self.base + vaddr_offset,
                    0,
                    pie::relative_type(self.arm),
                    self.reference_address(self.selected.get(ui, si)?)? as i64,
                ));
            }
            put64(bytes, at, {
                let selection = self.selected.get(ui, si)?;
                let value = self.reference_address(selection)?;
                if selection.definition.info & 15 == object::elf::STT_TLS {
                    let tls = self.tls.ok_or("TLS GOT without template")?;
                    tls::tp_offset(self.arm, value, tls.4, tls.5)?
                } else {
                    value
                }
            });
        }
        Ok(relocations)
    }

    /// Section index and address of each definition in `.dynsym`.
    fn dynamic_exports(&self, dynamic: &dynamic::Dynamic<'a>) -> Result<dynamic::Addresses<'a>> {
        let Self {
            units,
            globals,
            common_locations,
            ..
        } = self;
        let mut definitions = dynamic::Addresses::default();
        for (name, (ui, si)) in dynamic.definitions().filter_map(|name| globals.entry(name)) {
            let s = &units[ui].symbols[&si];
            let index = match s.section {
                SymbolSection::Absolute => u32::MAX as usize,
                SymbolSection::Common => common_locations
                    .get(name)
                    .map(|(i, _)| self.headers.of[*i])
                    .unwrap_or(0),
                _ => s
                    .mapped_section(&units[ui].sections)
                    .map_or(0, |i| self.headers.of[i]),
            };
            if index == 0 {
                continue;
            }
            let (index, address) = match self.iplt {
                Some(plan) if plan.contains((ui, si)) => (
                    self.headers.of[plan.plt],
                    self.base + plan.stub(self.sections, (ui, si))?,
                ),
                _ => (index, self.definition_address(ui, s)?),
            };
            definitions.insert(
                name,
                (
                    address,
                    u32::try_from(index).map_err(|_| "section index exceeds ELF32 range")?,
                ),
            );
        }
        Ok(definitions)
    }

    /// Append the section headers and the symbol and string tables. Returns
    /// the section header offset and count.
    fn tables(
        &self,
        bytes: &mut Vec<u8>,
        dynamic: Option<&dynamic::Dynamic>,
        exported: &dynamic::Addresses<'_>,
        debug: &debug::Layout,
        symbols: Option<Result<SymbolTable>>,
    ) -> Result<(u64, usize)> {
        let Self {
            sections, units, ..
        } = self;
        let mut names = vec![0];
        let mut headers = vec![[0u8; 64]];
        for members in &self.headers.groups {
            let first = &sections[members[0]];
            let last = &sections[members[members.len() - 1]];
            let flags = members.iter().fold(!0, |f, &i| f & sections[i].flags);
            let entsize = match first.merge {
                Some((size, _)) if members.iter().all(|&i| sections[i].merge == first.merge) => {
                    size
                }
                _ if matches!(first.kind, 14..=16) => 8,
                _ => 0,
            };
            let (kind, link, info, entsize) = dynamic
                .and_then(|d| d.section_header(members[0]))
                .map(|(kind, link, info, entsize)| {
                    let link = if link == 0 {
                        0
                    } else {
                        self.headers.of[link as usize - 1]
                    };
                    (kind, link as u32, info, entsize)
                })
                .or_else(|| {
                    self.iplt
                        .and_then(|plan| plan.section_header(members[0], self.headers))
                })
                .unwrap_or((first.kind, 0, 0, entsize));
            let size = last.offset + last.size - first.offset;
            let mut offset = file_offset(self.segments, first.offset);
            // An empty trailing LOAD is omitted. Its sections keep their
            // page-aligned addresses, but their file ranges must fit the image.
            if size == 0 && kind != object::elf::SHT_NOBITS {
                offset = offset.min(bytes.len() as u64);
            }
            headers.push(shdr(
                string(&mut names, output_name(&first.name)),
                kind,
                flags,
                self.base + first.offset,
                offset,
                size,
                link,
                info,
                members
                    .iter()
                    .map(|&i| sections[i].align)
                    .max()
                    .unwrap_or(1),
                entsize,
            ));
        }
        debug.emit(units, bytes, &mut headers, &mut names, |ui, si, addend| {
            self.debug_address(debug, ui, si, addend)
        })?;
        if let Some(d) = dynamic {
            let (symtab, indexes) = d.extended_sections(exported);
            extended_symbol_sections(
                bytes,
                &mut headers,
                &mut names,
                &indexes,
                self.headers.of[symtab - 1],
                ".dynsym_shndx",
            )?;
        }
        let shoff = match symbols.transpose()? {
            Some(table) => symbol_and_section_tables(
                bytes,
                &mut headers,
                names,
                &table.parts,
                table.first_global,
            )?,
            None => name_and_section_tables(bytes, &mut headers, names)?,
        };
        Ok((shoff, headers.len()))
    }

    /// The output symbol table.
    fn symbols(&self, discard: Discard) -> Result<SymbolTable> {
        let Self {
            sections,
            units,
            globals,
            linker_symbols,
            common_locations,
            common_sizes,
            ..
        } = self;
        // The output header, address and size of an input symbol. Nonallocated
        // metadata symbols are not part of the executable image.
        let resolve =
            |ui: usize, name: &str, s: &Symbol<'_>| -> Result<Option<(usize, u64, u64)>> {
                let index = match s.section {
                    SymbolSection::Absolute => 0xfff1,
                    SymbolSection::Common if s.global() => common_locations
                        .get(name)
                        .map(|(i, _)| self.headers.of[*i])
                        .unwrap_or(0),
                    _ => s
                        .mapped_section(&units[ui].sections)
                        .map_or(0, |i| self.headers.of[i]),
                };
                if index == 0 {
                    return Ok(None);
                }
                let size = if s.global() {
                    common_sizes.get(name).copied().unwrap_or(s.size)
                } else {
                    s.size
                };
                Ok(Some((index, self.definition_address(ui, s)?, size)))
            };
        let record = |ui, name: &str, s: &Symbol<'_>, binding: u8| -> Result<Option<Entry>> {
            Ok(resolve(ui, name, s)?.map(|(index, value, size)| {
                let absolute = s.section == SymbolSection::Absolute;
                (
                    binding << 4 | s.info & 0xf,
                    s.other,
                    index,
                    absolute,
                    value,
                    size,
                )
            }))
        };
        // A hidden or internal definition binds within the executable, so
        // the gABI makes it local in the output.
        let hidden = |s: &Symbol<'_>| matches!(s.other & 3, 1 | 2);
        // The linker-defined symbols that inputs could refer to.
        let named = linker_symbols.keys();
        let named = named.filter_map(|name| globals.names.get(input::Name::new(name)));
        let named: Vec<u32> = named.collect();
        // Keep local names for debugger function bounds and prologue unwinding.
        // ELF requires all local records to precede the first nonlocal record.
        let locals = |(ui, unit): (usize, &Unit<'_>)| -> (Result<SymbolPart>, Vec<u32>) {
            let mut part = SymbolPart::default();
            let mut referenced = Vec::new();
            for symbol in unit.symbols.values() {
                if symbol.global() {
                    if symbol.section == SymbolSection::Undefined && named.contains(&symbol.id) {
                        referenced.push(symbol.id);
                    }
                    continue;
                }
                if symbol.name.is_empty() {
                    continue;
                }
                // GAS keeps `.L` temporaries only where relocations must name a
                // position in a mergeable section. GNU ld and LLD drop them.
                if match discard {
                    Discard::Merged => {
                        symbol.name.starts_with(".L")
                            && symbol
                                .mapped_section(&unit.sections)
                                .is_some_and(|i| sections[i].merge.is_some())
                    }
                    Discard::Temporaries => symbol.name.starts_with(".L"),
                    Discard::All => true,
                } {
                    continue;
                }
                let entry = record(ui, symbol.name, symbol, 0);
                if let Err(error) = entry
                    .and_then(|entry| entry.map_or(Ok(()), |entry| part.push(symbol.name, entry)))
                {
                    return (Err(error), referenced);
                }
            }
            (Ok(part), referenced)
        };
        let locals = parallel_map(
            units.iter().enumerate().collect(),
            |(_, unit)| unit.symbols.bound(),
            NAMED_PER_WORKER,
            locals,
        );
        let (locals, referenced): (Vec<_>, Vec<_>) = locals.into_iter().unzip();
        let referenced = referenced.concat();
        // One part for the hidden symbols of a run, and one for the others.
        let run = |run: OrderedGlobals<'_>| {
            [true, false].map(|local| -> Result<SymbolPart> {
                let mut part = SymbolPart::default();
                for &(name, (ui, si)) in &run {
                    let symbol = &units[ui].symbols[&si];
                    if hidden(symbol) != local {
                        continue;
                    }
                    let binding = if local { 0 } else { symbol.info >> 4 };
                    if let Some(entry) = record(ui, name, symbol, binding)? {
                        part.push(name, entry)?;
                    }
                }
                Ok(part)
            })
        };
        let globals = parallel_map(ordered_runs(globals), Vec::len, NAMED_PER_WORKER, run);
        let mut parts = vec![SymbolPart::null()];
        let mut visible = Vec::with_capacity(globals.len());
        for local in locals {
            parts.push(local?);
        }
        for [hidden, other] in globals {
            parts.push(hidden?);
            visible.push(other);
        }
        // Linker-defined section bounds are hidden too, and absent from .dynsym.
        let mut bounds = SymbolPart::default();
        for (name, &(index, value)) in *linker_symbols {
            let id = self.globals.names.get(input::Name::new(name));
            if !id.is_some_and(|id| referenced.contains(&id)) {
                continue;
            }
            let kind = u8::from(linker_owned(name));
            let header = index.map_or(usize::from(object::elf::SHN_ABS), |i| self.headers.of[i]);
            bounds.push(name, (kind, 2, header, index.is_none(), value, 0))?;
        }
        parts.push(bounds);
        let locals: usize = parts.iter().map(|part| part.extended.len()).sum();
        let first_global = u32::try_from(locals).map_err(|_| "too many local symbols")?;
        for part in visible {
            parts.push(part?);
        }
        Ok(SymbolTable {
            parts,
            first_global,
        })
    }
}

fn local_symbols<'a, 'b>(units: &'b [Unit<'a>]) -> impl Iterator<Item = (usize, &'b Symbol<'a>)> {
    units.iter().enumerate().flat_map(|(ui, unit)| {
        unit.symbols
            .values()
            .filter(|s| !s.global() && !s.name.is_empty())
            .map(move |s| (ui, s))
    })
}

/// Program headers, in file order: PHDR and INTERP for dynamic output, the LOAD
/// segments, DYNAMIC, GNU_EH_FRAME, GNU_SFRAME, notes and GNU_STACK.
#[allow(clippy::too_many_arguments)]
fn program_headers(
    sections: &[Section],
    segments: &[Segment],
    page: u64,
    header_space: u64,
    dynamic: Option<&dynamic::Dynamic>,
    unwind_header: Option<usize>,
    sframe_section: Option<usize>,
    note_plan: &notes::Plan,
    relro: Option<(u64, u64)>,
    stack_size: u64,
) -> Result<Vec<ProgramHeader>> {
    let tls = tls_header(sections);
    let phnum = segments.len()
        + usize::from(tls.is_some())
        + 1
        + usize::from(unwind_header.is_some())
        + usize::from(sframe_section.is_some())
        + note_plan.header_count()
        + usize::from(relro.is_some())
        + dynamic.map_or(0, |d| 2 + usize::from(d.interp.is_some()));
    if 64 + 56 * phnum as u64 > header_space {
        return Err("ELF program headers exceed their reserved space".into());
    }
    let mut phdrs = Vec::new();
    if let Some(d) = dynamic {
        phdrs.push((6, 4, 64, (phnum * 56) as u64, (phnum * 56) as u64, 8));
        if let Some(interp) = d.interp {
            let s = &sections[interp];
            phdrs.push((3, 4, s.offset, s.size, s.size, 1));
        }
    }
    for s in segments {
        phdrs.push((
            1,
            s.flags,
            s.offset,
            s.file_end - s.offset,
            s.memory_end - s.offset,
            page,
        ));
    }
    if let Some(d) = dynamic {
        let s = &sections[d.table];
        phdrs.push((2, 6, s.offset, s.size, s.size, 8));
    }
    if let Some(header) = unwind_header {
        let s = &sections[header];
        phdrs.push((object::elf::PT_GNU_EH_FRAME, 4, s.offset, s.size, s.size, 4));
    }
    if let Some(section) = sframe_section {
        let s = &sections[section];
        phdrs.push((sframe::PT_GNU_SFRAME, 4, s.offset, s.size, s.size, 8));
    }
    if let Some(tls) = tls {
        phdrs.push(tls);
    }
    phdrs.extend(note_plan.headers(sections));
    if let Some((start, size)) = relro {
        phdrs.push((object::elf::PT_GNU_RELRO, 4, start, size, size, 1));
    }
    phdrs.push((object::elf::PT_GNU_STACK, 6, 0, 0, stack_size, 16));
    if phdrs.len() != phnum {
        return Err("inconsistent ELF program header count".into());
    }
    Ok(phdrs)
}
/// `SHF_GNU_RETAIN` only has a meaning in files with the GNU OS ABI.
fn os_abi(mut section_flags: impl Iterator<Item = u64>) -> u8 {
    if section_flags.any(|flags| flags & u64::from(object::elf::SHF_GNU_RETAIN) != 0) {
        object::elf::ELFOSABI_GNU
    } else {
        object::elf::ELFOSABI_NONE
    }
}

/// Write an ELF64 little-endian file header. Executables supply the entry
/// address and program header count; partial links have no program headers.
fn write_file_header(
    bytes: &mut [u8],
    machine: Machine,
    os_abi: u8,
    executable: Option<(u64, usize)>,
    (shoff, section_count): (u64, usize),
) {
    use object::elf::*;
    bytes[..16].copy_from_slice(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0");
    bytes[7] = os_abi;
    let kind = if let Some((entry, count)) = executable {
        put64(bytes, 24, entry);
        put64(bytes, 32, 64);
        put16(bytes, 54, 56);
        put16(bytes, 56, count as u16);
        ET_EXEC
    } else {
        ET_REL
    };
    put16(bytes, 16, kind);
    put16(
        bytes,
        18,
        match machine {
            Machine::Aarch64 => EM_AARCH64,
            Machine::X86_64 => EM_X86_64,
        },
    );
    put32(bytes, 20, 1);
    put64(bytes, 40, shoff);
    put16(bytes, 52, 64);
    put16(bytes, 58, 64);
    let reserved = usize::from(SHN_LORESERVE);
    let strings = section_count - 1;
    put16(
        bytes,
        60,
        if section_count >= reserved {
            0
        } else {
            section_count as u16
        },
    );
    put16(
        bytes,
        62,
        if strings >= reserved {
            SHN_XINDEX
        } else {
            strings as u16
        },
    );
}

fn write_program_header(
    bytes: &mut [u8],
    index: usize,
    (kind, flags, offset, file_size, memory_size, alignment): ProgramHeader,
    [virtual_address, physical_address]: [u64; 2],
) {
    let at = 64 + index * 56;
    put32(bytes, at, kind);
    put32(bytes, at + 4, flags);
    put64(bytes, at + 8, offset);
    put64(bytes, at + 16, virtual_address);
    put64(bytes, at + 24, physical_address);
    put64(bytes, at + 32, file_size);
    put64(bytes, at + 40, memory_size);
    put64(bytes, at + 48, alignment);
}

/// Append .symtab, .strtab, .shstrtab and the section header table, and
/// return the header table offset. `symbols` starts with the null record, and
/// its first `locals` records (null included) are the local symbols.
fn symbol_and_section_tables(
    bytes: &mut Vec<u8>,
    headers: &mut Vec<[u8; 64]>,
    mut names: Vec<u8>,
    parts: &[SymbolPart],
    locals: u32,
) -> Result<u64> {
    let sym_offset = align(bytes.len() as u64, 8)?;
    bytes.resize(sym_offset as usize, 0);
    let mut strings = 0;
    for part in parts {
        let start = bytes.len();
        bytes.extend_from_slice(&part.symbols);
        for record in bytes[start..].as_chunks_mut::<24>().0 {
            let [name, ..] = record.as_chunks_mut::<4>().0 else {
                unreachable!("a record starts with its name");
            };
            *name = (u32::from_le_bytes(*name) + strings).to_le_bytes();
        }
        strings += part.strings.len() as u32;
    }
    let sym_index = headers.len();
    let str_index = sym_index + 1;
    headers.push(shdr(
        string(&mut names, ".symtab"),
        object::elf::SHT_SYMTAB,
        0,
        0,
        sym_offset,
        bytes.len() as u64 - sym_offset,
        str_index as u32,
        locals,
        8,
        24,
    ));
    let str_offset = bytes.len() as u64;
    for part in parts {
        bytes.extend_from_slice(&part.strings);
    }
    headers.push(shdr(
        string(&mut names, ".strtab"),
        object::elf::SHT_STRTAB,
        0,
        0,
        str_offset,
        u64::from(strings),
        0,
        0,
        1,
        0,
    ));
    let extended = parts.iter().map(|part| &part.extended[..]);
    extended_symbol_sections(
        bytes,
        headers,
        &mut names,
        &extended.collect::<Vec<_>>().concat(),
        sym_index,
        ".symtab_shndx",
    )?;
    name_and_section_tables(bytes, headers, names)
}

/// Append .shstrtab and the section header table, and return the header table
/// offset.
fn name_and_section_tables(
    bytes: &mut Vec<u8>,
    headers: &mut Vec<[u8; 64]>,
    mut names: Vec<u8>,
) -> Result<u64> {
    let names_name = string(&mut names, ".shstrtab");
    let names_offset = bytes.len() as u64;
    bytes.extend_from_slice(&names);
    headers.push(shdr(
        names_name,
        object::elf::SHT_STRTAB,
        0,
        0,
        names_offset,
        names.len() as u64,
        0,
        0,
        1,
        0,
    ));
    if headers.len() >= 0xff00 {
        let count = headers.len() as u64;
        put64(&mut headers[0], 32, count);
    }
    if headers.len() > 0xff00 {
        let strings = (headers.len() - 1) as u32;
        put32(&mut headers[0], 40, strings);
    }
    let shoff = align(bytes.len() as u64, 8)?;
    bytes.resize(shoff as usize, 0);
    for h in headers.iter() {
        bytes.extend_from_slice(h);
    }
    Ok(shoff)
}

fn extended_symbol_sections(
    bytes: &mut Vec<u8>,
    headers: &mut Vec<[u8; 64]>,
    names: &mut Vec<u8>,
    indexes: &[u32],
    symbols: usize,
    name: &str,
) -> Result<()> {
    if indexes.iter().any(|&index| index != 0) {
        let offset = align(bytes.len() as u64, 4)?;
        bytes.resize(offset as usize, 0);
        for index in indexes {
            bytes.extend_from_slice(&index.to_le_bytes());
        }
        headers.push(shdr(
            string(names, name),
            object::elf::SHT_SYMTAB_SHNDX,
            0,
            0,
            offset,
            (indexes.len() * 4) as u64,
            symbols as u32,
            0,
            4,
            4,
        ));
    }
    Ok(())
}
/// One Elf64_Sym record.
/// A `.symtab` record before its name and section index are encoded:
/// `(st_info, st_other, header, absolute, st_value, st_size)`.
type Entry = (u8, u8, usize, bool, u64, u64);

fn symbol_record(name: u32, info: u8, other: u8, section: u16, value: u64, size: u64) -> [u8; 24] {
    let mut record = [0u8; 24];
    put32(&mut record, 0, name);
    record[4] = info;
    record[5] = other;
    put16(&mut record, 6, section);
    put64(&mut record, 8, value);
    put64(&mut record, 16, size);
    record
}
fn string(table: &mut Vec<u8>, name: &str) -> u32 {
    let at = table.len() as u32;
    table.extend_from_slice(name.as_bytes());
    table.push(0);
    at
}
#[allow(clippy::too_many_arguments)]
fn shdr(
    name: u32,
    kind: u32,
    flags: u64,
    address: u64,
    offset: u64,
    size: u64,
    link: u32,
    info: u32,
    alignment: u64,
    entry_size: u64,
) -> [u8; 64] {
    let mut h = [0; 64];
    put32(&mut h, 0, name);
    put32(&mut h, 4, kind);
    put64(&mut h, 8, flags);
    put64(&mut h, 16, address);
    put64(&mut h, 24, offset);
    put64(&mut h, 32, size);
    put32(&mut h, 40, link);
    put32(&mut h, 44, info);
    put64(&mut h, 48, alignment);
    put64(&mut h, 56, entry_size);
    h
}

fn x86_stub_size(ibt: bool) -> u64 {
    if ibt { 16 } else { 8 }
}

fn x86_stub(bytes: &mut [u8], start: usize, vaddr: u64, slot: u64, ibt: bool) -> Result<()> {
    // `endbr64` when IBT is on, then `jmp *slot(%rip)` and padding.
    let jump = if ibt { start + 4 } else { start };
    let jump_vaddr = if ibt { vaddr + 4 } else { vaddr };
    if ibt {
        bytes[start..jump].copy_from_slice(&[0xf3, 0x0f, 0x1e, 0xfa]);
    }
    let displacement =
        i32::try_from(i128::from(slot) - i128::from(jump_vaddr + 6)).map_err(|_| {
            Error::new(
                ErrorKind::RelocationOverflow,
                "import stub displacement overflow",
            )
        })?;
    bytes[jump..jump + 2].copy_from_slice(&[0xff, 0x25]);
    put32(bytes, jump + 2, displacement as u32);
    if ibt {
        bytes[jump + 6..jump + 12].copy_from_slice(&[0x66, 0x0f, 0x1f, 0x44, 0x00, 0x00]);
    } else {
        bytes[jump + 6..jump + 8].copy_from_slice(&[0x66, 0x90]);
    }
    Ok(())
}

fn put16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// Encode a symbol section while keeping reserved absolute indexes distinct.
fn symbol_section(index: usize, absolute: bool, extended: &mut Vec<u32>) -> Result<u16> {
    let large = !absolute && index >= 0xff00;
    extended.push(if large {
        u32::try_from(index).map_err(|_| "section index exceeds ELF32 range")?
    } else {
        0
    });
    Ok(if large {
        object::elf::SHN_XINDEX
    } else {
        index as u16
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Six objects that call, address and point into each other, with
    /// unwind records, plus an absolute 32-bit field that overflows in each
    /// object listed in `overflow`.
    fn objects(overflow: &[usize]) -> Vec<(String, Vec<u8>)> {
        (0..6)
            .map(|i| {
                let next = (i + 1) % 6;
                let mut source = format!(
                    ".text\n.globl f{i}\n.type f{i},@function\nf{i}:\n.cfi_startproc\ncall f{next}\nlea rax, [rip+data{i}]\nmov rax, qword ptr [rip+ptr{i}]\nret\n.cfi_endproc\n.data\n.globl data{i}\ndata{i}: .quad f{i}, data{next}\nptr{i}: .quad data{i}\n"
                );
                if i == 0 {
                    source.push_str(".text\n.globl _start\n_start:\ncall f0\nmov eax, 60\nsyscall\n");
                }
                if overflow.contains(&i) {
                    source.push_str(".data\n.long far\n");
                }
                if i == 5 {
                    source.push_str(".globl far\n.set far, 0x123456789\n");
                }
                let bytes = keel_asm::x86::assemble_object(&source).unwrap();
                (format!("object{i}.o"), bytes)
            })
            .collect()
    }

    fn link_with_workers(objects: &[(String, Vec<u8>)], workers: usize) -> Result<Vec<u8>> {
        let inputs: Vec<_> = objects
            .iter()
            .map(|(name, bytes)| Input { name, bytes })
            .collect();
        crate::parallel::FORCED_WORKERS.set(Some(workers));
        let linked = link(&inputs, Options::default());
        crate::parallel::FORCED_WORKERS.set(None);
        linked.map(|executable| executable.bytes)
    }

    #[test]
    fn parallel_parse_and_section_writes_match_one_worker() {
        let objects = objects(&[]);
        let serial = link_with_workers(&objects, 1).unwrap();
        for workers in [2, 3, 8] {
            assert!(
                link_with_workers(&objects, workers).unwrap() == serial,
                "{workers} workers"
            );
        }
    }

    #[test]
    fn parallel_section_writes_report_the_first_relocation_error() {
        let objects = objects(&[4, 2]);
        let serial = link_with_workers(&objects, 1).unwrap_err();
        assert!(serial.message().starts_with("object2.o: "), "{serial:?}");
        for workers in [2, 3, 8] {
            assert_eq!(link_with_workers(&objects, workers).unwrap_err(), serial);
        }
    }
}
