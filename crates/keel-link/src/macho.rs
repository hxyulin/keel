//! Arm64 Darwin Mach-O executable, dylib, and JIT image linker.
mod chained;
pub(crate) mod dylib;
mod extract;
mod gc;
mod islands;
mod jit;
mod prepared;
mod read;
mod sign;
mod symbols;
mod unwind;
mod write;

pub use jit::{JitOutput, JitSegment, JitSymbols, link_jit};
pub use prepared::{MachOInput, PreparedObject};

use crate::{Dylib, Error, ErrorKind, Input, PAGE, Result, fail, fail_kind, parallel};
use read::{Object, Symbol};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use symbols::{GlobalId, Globals};

pub(super) const BASE: u64 = 0x1_0000_0000;
pub(super) fn align(n: usize, a: usize) -> usize {
    (n + a - 1) & !(a - 1)
}
pub(super) fn zero_fill(flags: u32) -> bool {
    matches!(flags & 255, 1 | 0x12)
}

/// Explicit system interfaces. No implicit flat-namespace symbol lookup.
#[derive(Debug)]
pub struct Options {
    /// Remove what no root reaches. Default off. Sections of objects with
    /// MH_SUBSECTIONS_VIA_SYMBOLS are removed atom by atom, an atom starting at
    /// each defined symbol; other sections only whole.
    pub dead_strip: bool,
    /// Fold identical code: functions with equal bytes, equivalent
    /// relocation targets and equal unwind information share one copy, and
    /// every symbol of a folded function takes the address of the copy that
    /// stays. Constants in `__const` sections fold the same way when they
    /// have no name but linker-private labels. Default off, and independent
    /// of `dead_strip`. Only for inputs that never compare the addresses of
    /// two functions, or of two such constants.
    pub icf: bool,
    /// Leave out of the symbol table every definition that the image does
    /// not export: local symbols and private externs. Default off, because
    /// `dladdr`, debuggers without debug information and symbolication
    /// without a dSYM read those names. Function starts, the export trie
    /// and a debug map are written as without it.
    pub strip_local_symbols: bool,
    /// Selected-input definitions required by runtime DSO/dlsym consumers. These
    /// are roots, not an export filter, and do not force archive extraction.
    pub required_exports: Vec<String>,
    pub dylibs: Vec<Dylib>,
    pub minimum_macos: u32,
    pub sdk_version: u32,
    /// Absolute directory for retained copies of debug inputs. No input name is
    /// treated as a filesystem path. `write_signed` materializes these artifacts.
    /// Use a distinct directory for each executable; keep it for debug-map use,
    /// or explicitly run dsymutil before removing it.
    pub debug_directory: Option<std::path::PathBuf>,
    /// Write an `MH_DYLIB` with this identity instead of an executable.
    pub library: Option<Library>,
    /// `LC_RPATH` entries that dyld substitutes for `@rpath/` in install names.
    pub rpaths: Vec<String>,
}
/// The identity a dylib records in `LC_ID_DYLIB`. Versions use the packed
/// `X.Y.Z` form: `X << 16 | Y << 8 | Z`.
#[derive(Clone, Debug)]
pub struct Library {
    pub install_name: String,
    pub current_version: u32,
    pub compatibility_version: u32,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            dead_strip: false,
            icf: false,
            strip_local_symbols: false,
            required_exports: Vec::new(),
            dylibs: Vec::new(),
            minimum_macos: 11 << 16,
            sdk_version: 0,
            debug_directory: None,
            library: None,
            rpaths: Vec::new(),
        }
    }
}
#[derive(Debug)]
pub struct DebugObject {
    pub path: std::path::PathBuf,
    pub bytes: Vec<u8>,
}
#[derive(Debug)]
pub struct Executable {
    /// Exact object snapshots referenced by the native Darwin debug map.
    pub debug_objects: Vec<DebugObject>,
    pub bytes: Vec<u8>,
    pub warnings: Vec<String>,
}
/// Artifacts returned when the unsigned image is written directly to a sink.
#[derive(Debug)]
pub struct LinkArtifacts {
    pub debug_objects: Vec<DebugObject>,
    pub warnings: Vec<String>,
}
#[derive(Clone)]
pub(super) struct OutputSection {
    pub segment: String,
    pub name: String,
    pub flags: u32,
    pub alignment: u32,
    pub data: Vec<u8>,
    /// The relocated input spans supply these bytes during emission.
    pub direct_contributions: bool,
    pub size: usize,
    pub address: u64,
    pub file: usize,
    pub ordinal: u8,
}
#[derive(Clone, Copy, Debug)]
pub(super) enum Target {
    Definition(usize, usize),
    Common(usize),
    Header,
    SectionBoundary(usize, bool),
    Import(usize),
}
pub(super) struct Linker<'a> {
    objects: Vec<Object<'a>>,
    discarded: BTreeSet<(usize, usize)>,
    demanded: Option<Vec<Vec<bool>>>,
    outputs: Vec<OutputSection>,
    globals: Globals<'a>,
    imports: Vec<(String, i32)>,
    weak_imports: BTreeSet<usize>,
    weak_names: BTreeSet<String>,
    /// Names with a private extern weak definition in some object, by global ID.
    hidden_weak: Vec<bool>,
    weak_binds: BTreeMap<u64, (String, i64)>,
    got: BTreeMap<String, usize>,
    stubs: BTreeMap<String, usize>,
    got_targets: BTreeMap<String, Target>,
    /// GOT keys whose `adrp`/`ldr` pairs address the target directly.
    got_direct: BTreeSet<String>,
    got_section: usize,
    stub_section: usize,
    unwind_section: usize,
    common_section: usize,
    private_commons: BTreeSet<String>,
    rebases: Vec<u64>,
    binds: BTreeMap<u64, (usize, i64)>,
    options: Options,
    warnings: Vec<String>,
    /// Interned identities through each object's last non-local symbol.
    symbol_globals: Vec<Vec<Option<GlobalId>>>,
    // Live definition offsets within their output sections. These survive
    // provisional layouts that move sections while planning unwind info.
    symbol_offsets: Vec<Vec<u32>>,
    /// Resolved addresses for an in-process image; `None` for a file.
    jit: Option<jit::State>,
    /// Each folded atom, as (object, section, atom index), and the copy that
    /// stays, as (object, section, input offset).
    folds: Vec<([usize; 3], [usize; 3])>,
    islands: islands::Islands,
    /// How far a branch reaches either way. Tests shorten it.
    reach: u64,
}

/// The output segment of an input section. Constant data that only dyld
/// writes, while it applies fixups, goes to `__DATA_CONST`, which dyld then
/// makes read-only, as ld64 does: `__DATA,__const` and initializer pointers.
pub(super) fn output_segment<'s>(segment: &'s str, name: &str, flags: u32) -> &'s str {
    if segment == "__DATA" && (name == "__const" || flags & 255 == 9) {
        "__DATA_CONST"
    } else {
        segment
    }
}

// These names are assembler labels: no C ABI underscore is added.
fn section_boundary(name: &str) -> Result<Option<(&str, &str, bool)>> {
    let (rest, end) = if let Some(rest) = name.strip_prefix("section$start$") {
        (rest, false)
    } else if let Some(rest) = name.strip_prefix("section$end$") {
        (rest, true)
    } else {
        return Ok(None);
    };
    let (segment, section) = rest.split_once('$').ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("malformed section boundary `{name}`"),
        )
    })?;
    if segment.is_empty()
        || segment.len() > 16
        || section.is_empty()
        || section.len() > 16
        || section.contains('$')
    {
        return fail_kind(
            ErrorKind::InvalidInput,
            format!("malformed section boundary `{name}`"),
        );
    }
    Ok(Some((segment, section, end)))
}

pub fn link(inputs: &[Input<'_>], options: Options) -> Result<Executable> {
    link_with_objects(inputs, Vec::new(), options)
}

/// One undefined symbol selected by the arm64 Darwin linker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveImport {
    /// Mach-O symbol name, including any ABI underscore.
    pub name: String,
    /// The selected interface's install name. `None` means weak flat lookup:
    /// no supplied interface exports the name and dyld may leave it null.
    pub install_name: Option<Arc<str>>,
    /// Every surviving reference to this name is weak.
    pub weak: bool,
}

/// Report the imports that would enter the undefined symbol table of an arm64
/// Mach-O link with the same object/archive bytes and options, one per name in
/// name order. Uses the linker's archive selection, symbol coalescing and
/// optional dead stripping. The supplying interface is the link-time choice;
/// dyld can resolve a weak export to a different image at runtime.
///
/// This runs without placing sections, applying relocations or writing an image.
///
/// # Errors
/// Returns errors from reading inputs, resolving symbols and dead stripping.
/// A full link also checks section placement, the entry point, relocations
/// and output constraints.
pub fn live_imports(inputs: &[Input<'_>], options: Options) -> Result<Vec<LiveImport>> {
    let mut linker = read_inputs(
        inputs.iter().copied().map(MachOInput::Bytes),
        Vec::new(),
        options,
        None,
    )?;
    let commons = linker.select_definitions(false)?;
    linker.resolve_imports(&mut None, Some(&commons))?;
    // One candidate interface can supply tens of thousands of imports.
    let libraries: Vec<Arc<str>> = linker
        .options
        .dylibs
        .into_iter()
        .map(|d| d.install_name.into())
        .collect();
    Ok(linker
        .imports
        .into_iter()
        .enumerate()
        .map(|(i, (name, ordinal))| LiveImport {
            name,
            install_name: (ordinal > 0).then(|| libraries[ordinal as usize - 1].clone()),
            weak: linker.weak_imports.contains(&i),
        })
        .collect())
}

/// An owned AArch64 Darwin unit prepared by keel-asm or decoded from its cache.
#[derive(Debug)]
pub struct ObjectInput {
    pub name: String,
    pub object: keel_object::Object,
}

/// Link owned units alongside ordinary object/archive bytes. Section payloads
/// move into the linker without Mach-O serialization, parsing or copying.
/// Owned units precede byte inputs in symbol-selection order.
///
/// # Errors
/// Returns a link error for invalid inputs or unresolved symbols. Native debug
/// maps require Mach-O snapshots and are unsupported for owned inputs.
pub fn link_objects(
    objects: Vec<ObjectInput>,
    inputs: &[Input<'_>],
    options: Options,
) -> Result<Executable> {
    if !objects.is_empty() && options.debug_directory.is_some() {
        return fail_kind(
            ErrorKind::Unsupported,
            "owned link inputs do not support Darwin debug maps; use Mach-O inputs",
        );
    }
    let objects = parallel::map(
        objects,
        |input| {
            input.object.symbols.len()
                + input
                    .object
                    .sections
                    .iter()
                    .map(|s| s.fixups.len())
                    .sum::<usize>()
        },
        32768,
        |input| Object::from_owned(input.name, input.object),
    )
    .into_iter()
    .collect::<Result<Vec<_>>>()?;
    link_with_objects(inputs, objects, options)
}

/// Link flat cache entries without copying their input section payloads.
/// Cache units precede ordinary object/archive byte inputs. The cache bytes
/// remain borrowed until linking completes. Linker metadata is materialized;
/// payloads become owned only when relocation or unwind rewriting needs it.
///
/// # Errors
/// Returns a link error for invalid units, unresolved symbols or debug maps.
pub fn link_caches(
    caches: &[Input<'_>],
    inputs: &[Input<'_>],
    options: Options,
) -> Result<Executable> {
    if !caches.is_empty() && options.debug_directory.is_some() {
        return fail_kind(
            ErrorKind::Unsupported,
            "cached link inputs do not support Darwin debug maps; use Mach-O inputs",
        );
    }
    let objects = parallel::map(
        caches.iter().collect(),
        |input| input.bytes.len(),
        2 * 1024 * 1024,
        |input| {
            let cache = keel_object::Cache::parse(input.bytes)
                .map_err(|e| Error::new(ErrorKind::InvalidInput, format!("{}: {e}", input.name)))?;
            Object::from_cache(input.name.into(), cache)
        },
    )
    .into_iter()
    .collect::<Result<Vec<_>>>()?;
    link_with_objects(inputs, objects, options)
}

fn link_with_objects<'a>(
    inputs: &[Input<'a>],
    objects: Vec<Object<'a>>,
    options: Options,
) -> Result<Executable> {
    let mut image = std::io::Cursor::new(Vec::new());
    let (artifacts, _) =
        prepare_with_objects(inputs, objects, options)?.emit_to(&mut image, |image, _, size| {
            image.get_mut().reserve(size);
            Ok(())
        })?;
    Ok(Executable {
        bytes: image.into_inner(),
        debug_objects: artifacts.debug_objects,
        warnings: artifacts.warnings,
    })
}

/// Write an unsigned Mach-O image to an empty, seekable output, leaving its
/// cursor at the end. On error, the sink may contain a partial image. Callers
/// installing an executable should use a temporary file or `link_signed`.
/// Input bytes must remain stable until this function returns.
pub fn link_to<W: std::io::Write + std::io::Seek>(
    inputs: &[Input<'_>],
    options: Options,
    output: &mut W,
) -> Result<LinkArtifacts> {
    if output.seek(std::io::SeekFrom::End(0))? != 0 {
        return fail_kind(ErrorKind::InvalidOption, "link output must be empty");
    }
    prepare_linker(inputs, options)?
        .emit_to(output, |_, _, _| Ok(()))
        .map(|(artifacts, _)| artifacts)
}

fn prepare_linker<'a>(inputs: &[Input<'a>], options: Options) -> Result<Linker<'a>> {
    prepare_with_objects(inputs, Vec::new(), options)
}

fn prepare_with_objects<'a>(
    inputs: &[Input<'a>],
    objects: Vec<Object<'a>>,
    options: Options,
) -> Result<Linker<'a>> {
    prepare_inputs(
        inputs.iter().copied().map(MachOInput::Bytes),
        objects,
        options,
        None,
    )
}

/// Prepare a file link, or with `jit` an image at that base whose undefined
/// names resolve through the given symbols.
pub(super) fn prepare_inputs<'a>(
    inputs: impl Iterator<Item = MachOInput<'a>> + Clone,
    objects: Vec<Object<'a>>,
    options: Options,
    mut jit: Option<(u64, &mut dyn JitSymbols)>,
) -> Result<Linker<'a>> {
    let mut linker = read_inputs(inputs, objects, options, jit.as_mut())?;
    linker.prepare(jit.map(|(_, symbols)| symbols))?;
    Ok(linker)
}

fn read_inputs<'a>(
    inputs: impl Iterator<Item = MachOInput<'a>> + Clone,
    mut objects: Vec<Object<'a>>,
    options: Options,
    mut jit: Option<&mut (u64, &mut dyn JitSymbols)>,
) -> Result<Linker<'a>> {
    if let Some(directory) = &options.debug_directory
        && (!directory.is_absolute() || directory.to_str().is_none_or(|p| p.contains('\0')))
    {
        return fail_kind(
            ErrorKind::InvalidOption,
            "debug directory must be an absolute UTF-8 path without NUL bytes",
        );
    }
    if options.minimum_macos < 11 << 16 {
        return fail_kind(
            ErrorKind::InvalidOption,
            "arm64 executables require macOS 11 or newer",
        );
    }
    if options.dylibs.is_empty() && jit.is_none() {
        return fail_kind(
            ErrorKind::InvalidInput,
            "explicit libSystem TBD interface is required",
        );
    }
    let mut install_names = BTreeSet::new();
    for dylib in &options.dylibs {
        let located = ["/", "@rpath/", "@executable_path/", "@loader_path/"]
            .iter()
            .any(|prefix| dylib.install_name.starts_with(prefix));
        if !located
            || dylib.install_name.contains('\0')
            || !install_names.insert(&dylib.install_name)
        {
            return fail_kind(
                ErrorKind::InvalidOption,
                "dylib interfaces need unique absolute or @rpath, @executable_path or @loader_path install names without NUL bytes",
            );
        }
        if dylib
            .exports
            .iter()
            .any(|name| name.is_empty() || name.contains('\0'))
        {
            return fail_kind(
                ErrorKind::InvalidInput,
                "dylib interface contains an invalid export name",
            );
        }
    }
    if let Some(library) = &options.library
        && (library.install_name.is_empty() || library.install_name.contains('\0'))
    {
        return fail_kind(
            ErrorKind::InvalidOption,
            "dylib install name must be nonempty without NUL bytes",
        );
    }
    if options
        .rpaths
        .iter()
        .any(|path| path.is_empty() || path.contains('\0'))
    {
        return fail_kind(
            ErrorKind::InvalidOption,
            "rpaths must be nonempty without NUL bytes",
        );
    }
    if options.icf && jit.is_some() {
        return fail_kind(
            ErrorKind::InvalidOption,
            "identical code folding is unsupported for JIT images",
        );
    }
    if options.strip_local_symbols && jit.is_some() {
        return fail_kind(
            ErrorKind::InvalidOption,
            "a JIT image keeps its local symbols",
        );
    }
    let retain_debug = options.debug_directory.is_some();
    // Dead stripping and folding both read decoded relocations per atom.
    let atoms = options.dead_strip || options.icf;
    let packed_relocations = jit.is_some() && !atoms && !retain_debug;
    // Objects parse in parallel; errors still surface in input order.
    let mut parsed = parallel::map(
        inputs
            .clone()
            .filter(|input| input.archive().is_none())
            .collect(),
        |input| match input {
            MachOInput::Bytes(input) => input.bytes.len(),
            MachOInput::Prepared(_) => 0,
        },
        1 << 20,
        |input| match input {
            MachOInput::Prepared(object) => Ok(object.for_link(retain_debug, atoms)),
            MachOInput::Bytes(input) => {
                if packed_relocations {
                    Object::parse_packed(input.name, input.bytes, false)
                } else {
                    Object::parse(input.name, input.bytes, retain_debug)
                }
            }
        },
    )
    .into_iter();
    let mut archives = Vec::new();
    for input in inputs {
        if let Some(input) = input.archive() {
            archives.push(read::archive(input.name, input.bytes, retain_debug)?);
        } else {
            objects.push(parsed.next().expect("one result per object")?);
        }
    }
    // A standalone JIT image has dylib layout but needs an executable entry.
    let standalone = jit
        .as_ref()
        .is_some_and(|(_, symbols)| symbols.standalone());
    // A JIT image does not extract members for names earlier images define.
    let mut outside = |name: &str| {
        jit.as_mut()
            .is_some_and(|(_, symbols)| symbols.prior(name).is_some())
    };
    extract::archives(
        &mut objects,
        archives,
        packed_relocations,
        options.library.is_none() || standalone,
        &mut outside,
    )?;
    if objects.is_empty() {
        return fail_kind(ErrorKind::InvalidInput, "no input objects");
    }
    let mut l = Linker {
        objects,
        discarded: BTreeSet::new(),
        demanded: None,
        outputs: Vec::new(),
        globals: Globals::default(),
        imports: Vec::new(),
        weak_imports: BTreeSet::new(),
        weak_names: BTreeSet::new(),
        hidden_weak: Vec::new(),
        weak_binds: BTreeMap::new(),
        got: BTreeMap::new(),
        stubs: BTreeMap::new(),
        got_targets: BTreeMap::new(),
        got_direct: BTreeSet::new(),
        got_section: 0,
        stub_section: 0,
        unwind_section: 0,
        common_section: 0,
        private_commons: BTreeSet::new(),
        rebases: Vec::new(),
        binds: BTreeMap::new(),
        options,
        warnings: Vec::new(),
        symbol_globals: Vec::new(),
        symbol_offsets: Vec::new(),
        jit: jit.as_ref().map(|(base, _)| jit::State {
            base: *base,
            standalone,
            ..jit::State::default()
        }),
        folds: Vec::new(),
        islands: Default::default(),
        reach: islands::REACH,
    };
    // Embedded LLVM bitcode (`__LLVM,__bitcode` and `__LLVM,__cmdline`, as
    // in Rust's prebuilt standard library) is input for LLVM's tools, never
    // part of the image. Apple's linker drops it too.
    for (oi, o) in l.objects.iter().enumerate() {
        for (si, s) in o.sections.iter().enumerate() {
            if s.segment == "__LLVM" {
                l.discarded.insert((oi, si));
            }
        }
    }
    Ok(l)
}
type Commons = BTreeMap<String, (u64, u32, bool)>;

struct ObjectGotUses {
    offsets: Vec<u32>,
    got: Vec<(String, Target)>,
    stubs: Vec<String>,
}

impl Linker<'_> {
    fn output(&mut self, segment: &str, name: &str, flags: u32, alignment: u32) -> Result<usize> {
        if let Some(id) = self
            .outputs
            .iter()
            .position(|s| s.segment == segment && s.name == name)
        {
            let s = &mut self.outputs[id];
            if s.flags & 255 != flags & 255 {
                return fail_kind(
                    ErrorKind::InvalidInput,
                    format!("incompatible section flags for {segment},{name}"),
                );
            }
            s.flags |= flags;
            s.alignment = s.alignment.max(alignment);
            return Ok(id);
        }
        let id = self.outputs.len();
        self.outputs.push(OutputSection {
            segment: segment.into(),
            name: name.into(),
            flags,
            alignment,
            data: Vec::new(),
            direct_contributions: false,
            size: 0,
            address: 0,
            file: 0,
            ordinal: 0,
        });
        Ok(id)
    }
    /// The address of the Mach-O header. Executables reserve the low 4 GiB
    /// for `__PAGEZERO`; dylibs start at 0 and dyld slides them.
    pub(super) fn base(&self) -> u64 {
        if let Some(jit) = &self.jit {
            jit.base
        } else if self.options.library.is_some() {
            0
        } else {
            BASE
        }
    }
    /// Only the executable header is exported. `__mh_dylib_header` and
    /// `___dso_handle` are private extern, as ld64 makes them.
    pub(super) fn exported_header(&self, name: &str) -> bool {
        self.options.library.is_none() && name == "__mh_execute_header"
    }
    fn select_definitions(&mut self, emit_image: bool) -> Result<Commons> {
        let header = if self.options.library.is_some() {
            "__mh_dylib_header"
        } else {
            "__mh_execute_header"
        };
        // C++ static destructors pass `___dso_handle` to `__cxa_atexit`.
        // Define it only when an input refers to it and none defines it.
        let (mut used, mut defined) = (false, false);
        let mut definitions = 0;
        for s in self.objects.iter().flat_map(|o| o.symbols.iter()) {
            // Strong definitions are unique. Many inputs may repeat a weak
            // or common definition, so leave those out of the estimate.
            if s.kind & 1 != 0
                && s.kind & 0xe != 0
                && s.desc & 0x80 == 0
                && matches!(s.name, std::borrow::Cow::Borrowed(_))
            {
                definitions += 1;
            }
            if s.name == "___dso_handle" && s.kind & 1 != 0 {
                used |= s.kind & 0xe == 0 && s.value == 0;
                defined |= s.kind & 0xe != 0 || s.value != 0;
            }
        }
        self.globals.reserve_definitions(definitions + 1);
        self.globals.insert(header.into(), Target::Header)?;
        if used && !defined {
            self.globals
                .insert("___dso_handle".into(), Target::Header)?;
        }
        for o in &self.objects {
            let end = o
                .symbols
                .iter()
                .rposition(|s| s.kind & 1 != 0 || s.kind & 0xe == 0)
                .map_or(0, |i| i + 1);
            let mut ids = Vec::with_capacity(end);
            for s in &o.symbols[..end] {
                ids.push(
                    if (s.kind & 1 != 0 || s.kind & 0xe == 0) && (s.kind & 0xe != 0 || s.value != 0)
                    {
                        Some(self.globals.intern_input(&s.name)?)
                    } else {
                        None
                    },
                );
            }
            self.symbol_globals.push(ids);
        }
        self.hidden_weak = vec![false; self.globals.id_count()];
        // The JIT resolves imports itself. It needs weak definition names
        // only to compute the Mach-O header flag.
        let mut weak_ids = self
            .jit
            .is_some()
            .then(|| vec![false; self.globals.id_count()]);
        let mut commons = Commons::new();
        for (oi, o) in self.objects.iter().enumerate() {
            self.options.minimum_macos = self.options.minimum_macos.max(o.minimum);
            for (si, s) in o
                .symbols
                .iter()
                .enumerate()
                .filter(|(_, s)| s.kind & 1 != 0)
            {
                if s.kind & 0xe == 0 {
                    if s.value != 0 {
                        let c = commons.entry(s.name.to_string()).or_insert((0, 0, true));
                        c.0 = c.0.max(s.value);
                        c.1 = c.1.max(u32::from((s.desc >> 8) & 15));
                        c.2 &= s.kind & 0x10 != 0;
                    }
                    continue;
                }
                let id = self.symbol_globals[oi][si].expect("external symbol has global ID");
                if s.desc & 0x80 != 0 {
                    if let Some(weak) = &mut weak_ids {
                        weak[id.index()] = true;
                    } else if emit_image {
                        self.weak_names.insert(s.name.to_string());
                    }
                }
                let private_weak = |s: &Symbol| s.desc & 0x80 != 0 && s.kind & 0x10 != 0;
                self.hidden_weak[id.index()] |= private_weak(s);
                if let Some(previous) = self.globals.target(id) {
                    let previous = match previous {
                        Target::Definition(o, sym) => Some(&self.objects[o].symbols[sym]),
                        _ => None,
                    };
                    // The first weak definition wins, but a public one replaces
                    // a private one, so input order cannot hide the symbol.
                    if s.desc & 0x80 != 0 {
                        if s.kind & 0x10 == 0 && previous.is_some_and(private_weak) {
                            self.globals.set(id, Target::Definition(oi, si));
                        }
                        continue;
                    }
                    if previous.is_none_or(|p| p.desc & 0x80 == 0) {
                        return fail_kind(
                            ErrorKind::DuplicateSymbol,
                            format!("{}: duplicate definition `{}`", o.name, s.name),
                        );
                    }
                }
                self.globals.set(id, Target::Definition(oi, si));
            }
        }
        if let Some(weak) = weak_ids {
            let has_weak_definitions = self.globals.targets().zip(weak).any(|(target, weak)| {
                weak && matches!(target, Some(Target::Definition(o, s))
                    if self.objects[o].symbols[s].kind & 0x10 == 0)
            });
            self.jit.as_mut().expect("JIT state").weak_definitions = has_weak_definitions;
        }
        // Definitions are final before binding forward references. Unknown
        // names stay uninterned until a live reference demands them after GC.
        let objects = std::mem::take(&mut self.symbol_globals)
            .into_iter()
            .zip(&self.objects)
            .collect();
        let globals = &self.globals;
        self.symbol_globals = parallel::map(
            objects,
            |(_, object)| object.symbols.len(),
            8192,
            |(mut ids, object)| {
                for (si, symbol) in object.symbols.iter().enumerate() {
                    if symbol.kind & 0xe == 0 && symbol.value == 0 {
                        ids[si] = globals.id(&symbol.name);
                    }
                }
                ids
            },
        );
        if self.options.dead_strip || self.options.icf {
            let dead_strip = self.options.dead_strip;
            // Folding alone still builds the atom graph, with every atom a root.
            let live_commons = self.collect().map_err(|e| {
                if dead_strip {
                    e
                } else {
                    e.with_prefix_renamed("dead_strip: ", "icf: ")
                }
            })?;
            commons.retain(|name, _| live_commons.contains(name));
        }
        Ok(commons)
    }

    fn place_sections(&mut self, commons: Commons) -> Result<()> {
        // Each output's C strings, by contents, at their placed offsets.
        let mut strings: BTreeMap<usize, crate::fx::Map<Box<[u8]>, usize>> = BTreeMap::new();
        let mut padded_tls = BTreeSet::new();
        for oi in 0..self.objects.len() {
            for si in 0..self.objects[oi].sections.len() {
                if self.discarded.contains(&(oi, si)) {
                    continue;
                }
                let s = &self.objects[oi].sections[si];
                if s.flags & 255 == 0x13 && !s.size.is_multiple_of(24) {
                    return fail_kind(
                        ErrorKind::InvalidInput,
                        "arm64 TLS descriptors must be 8-byte aligned triples of pointers",
                    );
                }
                if s.flags & 255 == 9 && !s.size.is_multiple_of(8) {
                    return fail_kind(
                        ErrorKind::InvalidInput,
                        "incomplete Mach-O initializer pointer",
                    );
                }
                if s.segment == "__DWARF" {
                    continue;
                }
                if s.is_compact_unwind() {
                    continue;
                }
                if !matches!(s.segment.as_str(), "__TEXT" | "__DATA" | "__DATA_CONST") {
                    return fail_kind(
                        ErrorKind::Unsupported,
                        format!(
                            "{}: unsupported segment `{}`",
                            self.objects[oi].name, s.segment
                        ),
                    );
                }
                if matches!(s.name.as_str(), "__stubs" | "__got" | "__unwind_info") {
                    return fail_kind(
                        ErrorKind::InvalidInput,
                        "input uses a reserved linker section",
                    );
                }
                if s.flags & 0xff == 0xb && !(s.segment == "__TEXT" && s.name == "__eh_frame") {
                    return fail_kind(
                        ErrorKind::Unsupported,
                        "coalesced sections require the system linker",
                    );
                }
                let seg = output_segment(&s.segment, &s.name, s.flags).to_owned();
                // Only metadata crosses the mutable output lookup; cloning
                // Section here would also duplicate its payload and relocations.
                let name = s.name.clone();
                let flags = s.flags & !(0x300 | 0x02000000);
                let alignment = if matches!(flags & 255, 9 | 0x13) {
                    s.alignment.max(3)
                } else {
                    s.alignment
                };
                let id = self.output(&seg, &name, flags, alignment)?;
                let s = &mut self.objects[oi].sections[si];
                let out = &mut self.outputs[id];
                let offset = align(out.size, 1 << s.alignment);
                // Both tables are walked by stride. Initializers must also
                // keep input order, so we cannot move them to fill a gap.
                if offset != out.size {
                    match flags & 255 {
                        0x13 => {
                            padded_tls.insert(id);
                        }
                        9 => {
                            return fail_kind(
                                ErrorKind::Unsupported,
                                "alignment would pad the initializer table",
                            );
                        }
                        _ => {}
                    }
                }
                // Plan placement now; append bytes once after relocation.
                let end = if s.flags & 255 == 2
                    && let Some(atoms) = s.string_atoms()
                {
                    // Like ld64, equal C strings share one copy. A string may
                    // reuse an earlier copy whose offset meets its alignment.
                    s.atoms = atoms;
                    let a = 1 << s.alignment;
                    let strings = strings.entry(id).or_default();
                    let mut cursor = out.size;
                    for atom in s.atoms.iter_mut().filter(|atom| atom.live) {
                        let bytes = &s.data[atom.start..atom.end];
                        if let Some(&at) = strings.get(bytes)
                            && at % a == 0
                        {
                            atom.offset = at;
                            continue;
                        }
                        atom.offset = align(cursor, a);
                        strings.insert(bytes.into(), atom.offset);
                        cursor = atom
                            .offset
                            .checked_add(atom.end - atom.start)
                            .filter(|&end| end <= 512 * 1024 * 1024)
                            .ok_or("merged section exceeds 512 MiB")?;
                    }
                    cursor
                } else if s.atoms.is_empty() {
                    offset.checked_add(s.size).ok_or("section size overflow")?
                } else {
                    // Each live atom keeps its offset modulo the section
                    // alignment, so alignment inside an atom still holds, and
                    // atoms that follow each other need no padding.
                    let mask = (1 << s.alignment) - 1;
                    let mut cursor = out.size;
                    for a in s.atoms.iter_mut().filter(|a| a.live) {
                        a.offset = cursor + (a.start.wrapping_sub(cursor) & mask);
                        cursor = a
                            .offset
                            .checked_add(a.end - a.start)
                            .filter(|&end| end <= 512 * 1024 * 1024)
                            .ok_or("merged section exceeds 512 MiB")?;
                    }
                    cursor
                };
                if end > 512 * 1024 * 1024 {
                    return fail("merged section exceeds 512 MiB");
                }
                out.size = end;
                s.output = Some(id);
                s.offset = offset;
            }
        }
        for id in padded_tls {
            self.pack_tls_descriptors(id)?;
        }
        self.place_folds()?;
        if self.options.debug_directory.is_none()
            && self.objects.iter().any(|object| {
                object
                    .sections
                    .iter()
                    .any(|section| section.segment == "__DWARF")
            })
        {
            self.warnings.push(
                "DWARF input omitted; request --debug-map or --dsym to retain source debugging"
                    .into(),
            );
        }
        self.common_section = self.output("__DATA", "__common", 1, 3)?;
        for (name, (size, alignment, private)) in commons {
            if self.globals.contains_key(&name) {
                continue;
            }
            let s = &mut self.outputs[self.common_section];
            let off = align(s.size, 1 << alignment);
            s.size = off
                .checked_add(size.try_into().map_err(|_| "common too large")?)
                .ok_or("common overflow")?;
            if s.size > 512 * 1024 * 1024 {
                return fail("common section exceeds 512 MiB");
            }
            s.alignment = s.alignment.max(alignment);
            if private {
                self.private_commons.insert(name.clone());
            }
            self.globals.insert(name.into(), Target::Common(off))?;
        }
        Ok(())
    }

    /// Gives a folded atom's labels the addresses of the copy that stays.
    fn place_folds(&mut self) -> Result<()> {
        for &([oi, si, ai], [ko, ks, start]) in &self.folds {
            let keeper = &self.objects[ko].sections[ks];
            let placed = keeper
                .placed_offset(start)
                .filter(|_| {
                    keeper.output.is_some() && keeper.output == self.objects[oi].sections[si].output
                })
                .ok_or("internal: folded code has no placed copy in its output section")?;
            self.objects[oi].sections[si].atoms[ai].offset = placed;
        }
        Ok(())
    }

    /// Only revisit descriptor tables that required padding. At each
    /// boundary prefer the strictest alignment that fits, retaining input
    /// order within each alignment. The unpadded result can only shrink.
    fn pack_tls_descriptors(&mut self, id: usize) -> Result<()> {
        let mut groups = BTreeMap::<u32, Vec<_>>::new();
        for s in self.objects.iter_mut().flat_map(|o| &mut o.sections).rev() {
            if s.output == Some(id) {
                groups.entry(s.alignment).or_default().push(s);
            }
        }
        let mut end = 0usize;
        while !groups.is_empty() {
            let Some((&alignment, group)) = groups.range_mut(..=end.trailing_zeros()).next_back()
            else {
                return fail_kind(
                    ErrorKind::Unsupported,
                    "cannot align TLS descriptors without padding",
                );
            };
            let section = group.pop().expect("nonempty alignment group");
            if group.is_empty() {
                groups.remove(&alignment);
            }
            section.offset = end;
            if section.atoms.is_empty() {
                end += section.size;
            } else {
                // Dead stripping splits descriptors only at record boundaries.
                for atom in section.atoms.iter_mut().filter(|a| a.live) {
                    atom.offset = end;
                    end += atom.end - atom.start;
                }
            }
        }
        self.outputs[id].size = end;
        Ok(())
    }

    /// Commons already have targets during a link. A probe supplies the live
    /// commons without assigning addresses or synthesizing boundary sections.
    fn resolve_imports(
        &mut self,
        jit: &mut Option<&mut dyn JitSymbols>,
        unplaced_commons: Option<&Commons>,
    ) -> Result<()> {
        let mut undefined = vec![None; self.globals.id_count()];
        let mut imports = Vec::new();
        for (oi, o) in self.objects.iter().enumerate() {
            for (si, s) in o.symbols.iter().enumerate() {
                if s.kind & 0xe == 0
                    && s.value == 0
                    && self.demanded.as_ref().is_none_or(|d| d[oi][si])
                {
                    let id = if let Some(id) = self.symbol_globals[oi][si] {
                        id
                    } else {
                        let id = self.globals.intern_input(&s.name)?;
                        self.symbol_globals[oi][si] = Some(id);
                        id
                    };
                    if undefined.len() <= id.index() {
                        undefined.resize(id.index() + 1, None);
                    }
                    let entry = &mut undefined[id.index()];
                    if entry.is_none()
                        && self.globals.target(id).is_none()
                        && unplaced_commons.is_none_or(|commons| !commons.contains_key(&*s.name))
                    {
                        imports.push((s.name.to_string(), id));
                    }
                    let weak = entry.get_or_insert(true);
                    *weak &= s.desc & 0x40 != 0;
                }
            }
        }
        imports.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        for (name, global) in imports {
            let weak = undefined[global.index()].expect("demanded import has reference flags");
            if let Some(symbols) = jit.as_deref_mut() {
                let address = match symbols.prior(&name) {
                    Some(address) => address,
                    None => {
                        if let Some((segment, section, end)) = section_boundary(&name)? {
                            self.boundary(global, segment, section, end, true)?;
                            continue;
                        }
                        match symbols.system(&name) {
                            Some(address) => address,
                            None if weak => 0,
                            None => {
                                return fail_kind(
                                    ErrorKind::UndefinedSymbol,
                                    format!("undefined symbol `{name}`"),
                                );
                            }
                        }
                    }
                };
                let id = self.imports.len();
                if weak {
                    self.weak_imports.insert(id);
                }
                // Flat lookup: the loader, not dyld, resolved the name.
                let slot = symbols.slot(&name);
                let state = self.jit.as_mut().expect("JIT state");
                state.imports.push(address);
                if let Some(slot) = slot {
                    state.slots.insert(name.clone(), slot);
                }
                self.imports.push((name, -2));
                self.globals.set(global, Target::Import(id));
                continue;
            }
            // Prefer a strong export, breaking ties by interface order. Only
            // invent boundary atoms when no interface supplies the symbol.
            let provider = self
                .options
                .dylibs
                .iter()
                .enumerate()
                .filter(|(_, d)| d.exports.contains(&name))
                .map(|(i, d)| (d.weak_exports.contains(&name), i))
                .min();
            let ordinal = if let Some((weak_export, i)) = provider {
                if weak_export && unplaced_commons.is_none() {
                    self.weak_names.insert(name.clone());
                }
                (i + 1) as i32
            } else if let Some((segment, section, end)) = section_boundary(&name)? {
                self.boundary(global, segment, section, end, unplaced_commons.is_none())?;
                continue;
            } else if weak {
                -2 // Weak flat lookup. Dyld writes zero if absent.
            } else {
                return fail_kind(
                    ErrorKind::UndefinedSymbol,
                    format!(
                        "undefined symbol `{name}`: absent from input definitions and selected macOS arm64 TBD interfaces"
                    ),
                );
            };
            let id = self.imports.len();
            if weak {
                self.weak_imports.insert(id);
            }
            self.imports.push((name, ordinal));
            self.globals.set(global, Target::Import(id));
        }
        Ok(())
    }

    fn prepare(&mut self, mut jit: Option<&mut dyn JitSymbols>) -> Result<()> {
        let commons = self.select_definitions(true)?;
        self.place_sections(commons)?;
        self.resolve_imports(&mut jit, None)?;
        for dylib in &self.options.dylibs {
            self.weak_names.extend(
                dylib
                    .weak_exports
                    .iter()
                    .filter(|n| matches!(self.globals.get(n), Some(Target::Definition(_, _))))
                    .map(str::to_owned),
            );
        }
        // Private extern definitions coalesce statically, never across images.
        self.weak_names.retain(|name| !matches!(self.globals.get(name), Some(Target::Definition(o,s)) if self.objects[*o].symbols[*s].kind & 0x10 != 0));
        if let Some(symbols) = jit
            && symbols.redirects_definitions()
        {
            self.redirect(symbols);
        }
        self.got_direct = self.direct_got_keys()?;
        let uses = parallel::map(
            (0..self.objects.len()).collect(),
            |&oi| {
                self.objects[oi]
                    .sections
                    .iter()
                    .map(|s| s.relocations().len())
                    .sum()
            },
            32768,
            |oi| self.object_got_uses(oi),
        );
        for uses in uses {
            let ObjectGotUses {
                got,
                stubs,
                offsets,
            } = uses?;
            self.symbol_offsets.push(offsets);
            for (key, target) in got {
                let next = self.got.len();
                self.got.entry(key.clone()).or_insert(next);
                self.got_targets.insert(key, target);
            }
            for name in stubs {
                let next = self.stubs.len();
                self.stubs.entry(name).or_insert(next);
            }
        }
        for (oi, o) in self.objects.iter().enumerate() {
            let mut seen = vec![false; o.symbols.len()];
            for u in &o.unwind {
                if let Some(si) = u.personality {
                    let done = seen
                        .get_mut(si)
                        .ok_or("invalid unwind personality symbol")?;
                    if std::mem::replace(done, true) {
                        continue;
                    }
                    let key = self.got_key(oi, si)?;
                    let next = self.got.len();
                    self.got.entry(key.clone()).or_insert(next);
                    self.got_targets.insert(key, self.symbol_target(oi, si)?);
                }
            }
        }
        self.got_section = self.output("__DATA_CONST", "__got", 6, 3)?;
        self.outputs[self.got_section].size = self.got.len() * 8;
        self.outputs[self.got_section].data = vec![0; self.got.len() * 8];
        self.stub_section = self.output("__TEXT", "__stubs", 0x80000408, 2)?;
        self.outputs[self.stub_section].size = self.stubs.len() * 12;
        self.outputs[self.stub_section].data = vec![0; self.stubs.len() * 12];
        self.unwind_section = self.output("__TEXT", "__unwind_info", 0, 2)?;
        Ok(())
    }
    /// Ask which global function definitions references reach through a
    /// stand-in address instead of the body.
    fn redirect(&mut self, symbols: &mut dyn JitSymbols) {
        let mut redirects = BTreeMap::new();
        let mut slots = BTreeMap::new();
        for (name, &target) in &self.globals {
            let Target::Definition(o, s) = target else {
                continue;
            };
            let symbol = &self.objects[o].symbols[s];
            let code = self.objects[o]
                .sections
                .get(symbol.section.wrapping_sub(1))
                .is_some_and(|section| section.flags & 0x8000_0400 != 0);
            if code
                && symbol.kind & 0xe == 0xe
                && let Some(address) = symbols.redirect(name)
            {
                redirects.insert((o, s), address);
                if let Some(slot) = symbols.slot(name) {
                    slots.insert(name.to_owned(), slot);
                }
            }
        }
        let state = self.jit.as_mut().expect("JIT state");
        state.redirects = redirects;
        state.slots.extend(slots);
    }
    /// The outside GOT word that replaces this key's image GOT entry.
    pub(super) fn jit_slot(&self, key: &str) -> Option<u64> {
        self.jit.as_ref()?.slots.get(key).copied()
    }
    fn redirected(&self, target: Target) -> bool {
        matches!(target, Target::Definition(o, s)
            if self.jit.as_ref().is_some_and(|jit| jit.redirects.contains_key(&(o, s))))
    }
    /// The address that references to `target` use: the resolved address of
    /// a JIT import, the stand-in of a redirected definition, or else the
    /// target's own address.
    pub(super) fn reference_address(&self, target: Target) -> Result<u64> {
        if let Some(jit) = &self.jit {
            match target {
                Target::Import(i) => return Ok(jit.imports[i]),
                Target::Definition(o, s) => {
                    if let Some(&address) = jit.redirects.get(&(o, s)) {
                        return Ok(address);
                    }
                }
                _ => {}
            }
        }
        self.address(target)
    }
    /// Define a `section$start$` or `section$end$` name as a section boundary.
    fn boundary(
        &mut self,
        global: GlobalId,
        segment: &str,
        section: &str,
        end: bool,
        place: bool,
    ) -> Result<()> {
        if !matches!(segment, "__TEXT" | "__DATA" | "__DATA_CONST") {
            return fail_kind(
                ErrorKind::Unsupported,
                format!("unsupported boundary segment `{segment}`"),
            );
        }
        // Match the mapping of input contributions. Boundaries of
        // initializer sections are rejected below as special.
        let segment = output_segment(segment, section, 0);
        if matches!(section, "__stubs" | "__got" | "__unwind_info" | "__common") {
            return fail_kind(
                ErrorKind::Unsupported,
                format!("boundary for reserved linker section `{section}` is unsupported"),
            );
        }
        if !place {
            return Ok(());
        }
        let id = if let Some(id) = self
            .outputs
            .iter()
            .position(|s| s.segment == segment && s.name == section)
        {
            if !matches!(self.outputs[id].flags & 255, 0 | 1) {
                return fail_kind(
                    ErrorKind::Unsupported,
                    format!("boundary for special section `{section}` is unsupported"),
                );
            }
            id
        } else {
            // Like ld64/lld, a missing section denotes an empty span.
            self.output(segment, section, 0, 0)?
        };
        self.globals.set(global, Target::SectionBoundary(id, end));
        Ok(())
    }
    /// Each object scans its own relocation stream. The caller assigns slot and
    /// stub indexes in input order after every object's uses are known.
    fn object_got_uses(&self, oi: usize) -> Result<ObjectGotUses> {
        let o = &self.objects[oi];
        let mut got = Vec::new();
        let mut stubs = Vec::new();
        // GOT use and branch use are independent: a static branch may need
        // no entry, while a later page or personality reference still does.
        let mut got_seen = vec![false; o.symbols.len()];
        let mut branch_seen = vec![false; o.symbols.len()];
        for (si, s) in o.sections.iter().enumerate() {
            if self.discarded.contains(&(oi, si)) || s.segment == "__DWARF" {
                continue;
            }
            let mut offset_for = s.relocation_offsets();
            for r in s.relocations().iter() {
                // Dead code's references need no GOT slot or stub, and
                // their imports may not exist.
                if r.external
                    && matches!(r.kind, 2 | 5 | 6 | 7 | 8 | 9)
                    && offset_for(r.offset as usize).is_some()
                {
                    let symbol = r.symbol as usize;
                    let sym = o
                        .symbols
                        .get(symbol)
                        .ok_or("relocation symbol index out of range")?;
                    if r.kind == 2 && branch_seen[symbol] || r.kind != 2 && got_seen[symbol] {
                        continue;
                    }
                    let target = self.symbol_target(oi, symbol)?;
                    let stub = r.kind == 2
                        && (matches!(target, Target::Import(_))
                            || self.coalesces(target, &sym.name)
                            || self.redirected(target));
                    if (r.kind != 2 || stub) && !got_seen[symbol] {
                        let key = self.got_key(oi, symbol)?;
                        if matches!(r.kind, 5 | 6) && self.got_direct.contains(&key) {
                            continue;
                        }
                        if self.jit_slot(&key).is_some() {
                            got_seen[symbol] = true;
                            if r.kind == 2 {
                                branch_seen[symbol] = true;
                                stubs.push(sym.name.to_string());
                            }
                            continue;
                        }
                        got.push((key, target));
                        got_seen[symbol] = true;
                    }
                    if r.kind == 2 {
                        branch_seen[symbol] = true;
                        if stub {
                            stubs.push(sym.name.to_string());
                        }
                    }
                }
            }
            if s.name == "__compact_unwind" {
                for r in s.compact_personalities().filter(|r| r.external) {
                    let symbol = r.symbol as usize;
                    let seen = got_seen
                        .get_mut(symbol)
                        .ok_or("relocation symbol index out of range")?;
                    if !*seen {
                        let key = self.got_key(oi, symbol)?;
                        got.push((key, self.symbol_target(oi, symbol)?));
                        *seen = true;
                    }
                }
            }
        }
        Ok(ObjectGotUses {
            got,
            stubs,
            offsets: self.placed_symbols(oi),
        })
    }

    /// Resolve atom placement once per symbol rather than once per
    /// reference. A merged section is at most 512 MiB, so u32::MAX
    /// is available for absolute, undefined and discarded symbols.
    fn placed_symbols(&self, oi: usize) -> Vec<u32> {
        let o = &self.objects[oi];
        if o.sections.iter().all(|s| s.atoms.is_empty()) {
            return Vec::new();
        }
        o.symbols
            .iter()
            .map(|sym| {
                if sym.kind & 0xe != 0xe {
                    return u32::MAX;
                }
                let section = &o.sections[sym.section - 1];
                if section.output.is_none() {
                    return u32::MAX;
                }
                section
                    .placed_offset((sym.value - section.address) as usize)
                    .and_then(|offset| u32::try_from(offset).ok())
                    .unwrap_or(u32::MAX)
            })
            .collect()
    }

    /// Like ld64, a GOT load of an address fixed at link time becomes
    /// `adrp` + `add`, and needs no slot unless other references use it. The
    /// target must be in this image and not coalesce with other images, and
    /// every page-offset use must be a 64-bit `ldr` that can become an `add`.
    fn direct_got_keys(&self) -> Result<BTreeSet<String>> {
        let mut direct = BTreeSet::new();
        let mut indirect = BTreeSet::new();
        for (oi, o) in self.objects.iter().enumerate() {
            for (si, s) in o.sections.iter().enumerate() {
                if self.discarded.contains(&(oi, si)) || s.segment == "__DWARF" {
                    continue;
                }
                for r in s
                    .relocations()
                    .iter()
                    .filter(|r| r.external && matches!(r.kind, 5 | 6))
                {
                    if !s.live_at(r.offset as usize) {
                        continue;
                    }
                    let symbol = r.symbol as usize;
                    let key = self.got_key(oi, symbol)?;
                    let name = &o
                        .symbols
                        .get(symbol)
                        .ok_or("relocation symbol index out of range")?
                        .name;
                    let fixed = match self.symbol_target(oi, symbol)? {
                        Target::Import(_) => false,
                        Target::Definition(o, s) => {
                            self.objects[o].symbols[s].kind & 0xe != 2
                                && !self.coalesces(Target::Definition(o, s), name)
                        }
                        Target::Common(_) | Target::Header | Target::SectionBoundary(..) => true,
                    };
                    let at = r.offset as usize;
                    let load = r.kind == 5
                        || s.data.get(at..at + 4).is_some_and(|w| {
                            u32::from_le_bytes(w.try_into().unwrap()) & 0xffc0_0000 == 0xf940_0000
                        });
                    if fixed && load && self.jit_slot(&key).is_none() {
                        direct.insert(key);
                    } else {
                        indirect.insert(key);
                    }
                }
            }
        }
        Ok(&direct - &indirect)
    }
    fn coalesces(&self, target: Target, name: &str) -> bool {
        match target {
            Target::Definition(o, s) => {
                self.objects[o].symbols[s].desc & 0x80 != 0
                    && self.objects[o].symbols[s].kind & 0x10 == 0
            }
            Target::Import(_) => self.weak_names.contains(name),
            _ => false,
        }
    }
    fn got_key(&self, oi: usize, si: usize) -> Result<String> {
        let s = self.objects[oi]
            .symbols
            .get(si)
            .ok_or("invalid GOT symbol index")?;
        Ok(if s.kind & 1 != 0 || s.kind & 0xe == 0 {
            s.name.to_string()
        } else {
            format!("\x01{oi}:{si}")
        })
    }
    fn symbol_target(&self, oi: usize, si: usize) -> Result<Target> {
        let s = self.objects[oi]
            .symbols
            .get(si)
            .ok_or("relocation symbol index out of range")?;
        let target = if s.kind & 1 != 0 || s.kind & 0xe == 0 {
            self.global_target(oi, si)
        } else {
            Some(Target::Definition(oi, si))
        };
        target.ok_or_else(|| {
            Error::new(
                ErrorKind::UndefinedSymbol,
                format!("undefined symbol `{}`", s.name),
            )
        })
    }
    /// The selected target for a source symbol that participates in linkage.
    fn global_target(&self, oi: usize, si: usize) -> Option<Target> {
        self.symbol_globals[oi][si].and_then(|id| self.globals.target(id))
    }
    fn symbol_address(&self, oi: usize, symbol: &Symbol) -> Result<u64> {
        if symbol.kind & 0xe == 2 {
            return Ok(symbol.value);
        }
        let s = self.objects[oi]
            .sections
            .get(symbol.section.wrapping_sub(1))
            .ok_or("invalid symbol section")?;
        let out = self
            .outputs
            .get(s.output.ok_or("reference to discarded metadata section")?)
            .ok_or("invalid output section")?;
        Ok(out.address + s.place((symbol.value - s.address) as usize)? as u64)
    }
    fn address(&self, target: Target) -> Result<u64> {
        match target {
            Target::Definition(oi, si) => {
                let symbol = &self.objects[oi].symbols[si];
                if let Some(&offset) = self.symbol_offsets.get(oi).and_then(|v| v.get(si))
                    && offset != u32::MAX
                {
                    let section = &self.objects[oi].sections[symbol.section - 1];
                    let output = section
                        .output
                        .expect("cached offset belongs to a placed section");
                    Ok(self.outputs[output].address + u64::from(offset))
                } else {
                    self.symbol_address(oi, symbol)
                }
            }
            Target::Common(off) => Ok(self.outputs[self.common_section].address + off as u64),
            Target::Header => Ok(self.base()),
            Target::SectionBoundary(id, end) => {
                let section = &self.outputs[id];
                Ok(section.address + if end { section.size as u64 } else { 0 })
            }
            Target::Import(_) => fail("import requires a stub, GOT, or pointer binding"),
        }
    }
}

/// Link directly to a sibling temporary file, sign, and atomically install it.
/// This avoids a complete executable byte buffer. Returns linker warnings.
pub fn link_signed(inputs: &[Input<'_>], options: Options, path: &Path) -> Result<Vec<String>> {
    link_signed_inputs(inputs.iter().copied().map(MachOInput::Bytes), options, path)
}

/// Link with reusable objects, sign, and install the output as in [`link_signed`].
///
/// Pass objects and archives in the same order as for [`link_signed`]. Symbol
/// selection, archive extraction, dead stripping and layout run for each link.
///
/// # Errors
///
/// Returns a link or output error. A failed link leaves the destination intact.
pub fn link_signed_prepared(
    inputs: &[MachOInput<'_>],
    options: Options,
    path: &Path,
) -> Result<Vec<String>> {
    link_signed_inputs(inputs.iter().copied(), options, path)
}

fn link_signed_inputs<'a>(
    inputs: impl Iterator<Item = MachOInput<'a>> + Clone,
    options: Options,
    path: &Path,
) -> Result<Vec<String>> {
    let mut warnings = Vec::new();
    install_output(path, true, |file| {
        let (artifacts, pages) =
            prepare_inputs(inputs, Vec::new(), options, None)?.emit_to(file, |_, _, _| Ok(()))?;
        write_debug_objects(&artifacts.debug_objects)?;
        warnings = artifacts.warnings;
        Ok(Some(pages))
    })?;
    Ok(warnings)
}

/// Sign to a sibling temporary file, then replace the destination only on success.
/// Uses a host-independent linker ad-hoc signature, without external tools.
/// The image must be an unsigned Keel executable as returned by `link`.
/// This supplies local integrity checking, not Developer ID or notarization.
pub fn write_signed(executable: &Executable, path: &Path) -> Result<()> {
    write_debug_objects(&executable.debug_objects)?;
    install_output(path, true, |file| write_hashed(file, &executable.bytes))
}

/// Write `image` and return its page hashes. Workers hash a large image
/// from memory while this thread writes it, so signing does not read the
/// file back. A small image returns `None` and is hashed as it is read back.
fn write_hashed(file: &mut std::fs::File, image: &[u8]) -> Result<Option<Vec<[u8; 32]>>> {
    use std::io::Write;
    let workers = parallel::workers(image.len(), 1024 * 1024);
    if workers <= 1 {
        file.write_all(image)?;
        return Ok(None);
    }
    std::thread::scope(|scope| {
        // The writing thread counts against the same limit.
        let pages = scope.spawn(move || sign::hash_spans(&[(0, image)], image.len(), workers - 1));
        let written = file.write_all(image);
        let pages = pages.join().expect("page hash worker panicked");
        written?;
        Ok(pages)
    })
}

fn write_debug_objects(objects: &[DebugObject]) -> Result<()> {
    for object in objects {
        std::fs::create_dir_all(
            object
                .path
                .parent()
                .ok_or("debug object has no directory")?,
        )?;
        // Snapshot paths may themselves be mapped inputs on a later link.
        // Atomic replacement keeps the old inode stable until maps are dropped.
        install_output(&object.path, false, |file| {
            use std::io::Write;
            file.write_all(&object.bytes)?;
            Ok(None)
        })
        .map_err(|e| e.with_context(format!("debug object {}", object.path.display())))?;
    }
    Ok(())
}

/// Write `path` through a fresh temporary file. A signed output is an
/// executable and gets that mode.
/// `write` may return the page hashes of the image it wrote, which signing
/// then reuses instead of reading the image back.
fn install_output(
    path: &Path,
    sign: bool,
    write: impl FnOnce(&mut std::fs::File) -> Result<Option<Vec<[u8; 32]>>>,
) -> Result<()> {
    // Never mmap the output: Darwin can cache a signature at mmap time. The
    // helper closes this fully signed inode before it replaces the
    // destination, so a running executable keeps its previous inode intact.
    // ld64 names the code after the output file.
    let identifier = path
        .file_name()
        .map_or(&b"a.out"[..], |name| name.as_encoded_bytes());
    keel_util::fs::replace(path, sign, |file| {
        let pages = write(file).map_err(std::io::Error::other)?;
        if sign {
            sign::sign_hashed(file, identifier, pages.as_deref()).map_err(std::io::Error::other)?;
        }
        Ok(())
    })
    .map_err(|e| {
        if let Some(link_err) = e.get_ref().and_then(|inner| inner.downcast_ref::<Error>()) {
            link_err.clone()
        } else {
            Error::from(e)
        }
    })
}
