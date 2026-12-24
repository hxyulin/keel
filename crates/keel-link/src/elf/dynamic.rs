//! Shared-library interfaces and eagerly bound dynamic executable metadata.
use super::{Section, lifecycle, put16, put32, put64, string};
use crate::{ErrorKind, Result, fail_kind};
use object::read::elf::{Dyn, ElfFile64, FileHeader, ProgramHeader, SectionHeader};
use object::{Object, ObjectSection, ObjectSymbol, SymbolFlags};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Export<'data> {
    pub kind: u8,
    pub version: Option<&'data str>,
    /// `st_size`, and the alignment implied by the address and its section:
    /// what a copy relocation needs to reserve.
    pub size: u64,
    pub align: u64,
}
// Interfaces live only for this link. Borrow validated names/versions from the
// caller-owned DSO bytes; demand and reference sets can share the same strings.
pub(super) struct Library<'data> {
    pub arm: bool,
    pub needed: String,
    pub exports: BTreeMap<&'data str, Export<'data>>,
    pub required: BTreeSet<&'data str>,
    // Runtime lookups are separate from undefined strong archive demand.
    // Includes weak and preemptible defined symbols, but not locally bound
    // definitions. None may lose a selected executable property provider.
    pub references: BTreeSet<&'data str>,
    /// Whether `DT_NEEDED` lists the library only when it is used.
    pub as_needed: bool,
}
impl<'data> Library<'data> {
    pub fn parse_file(
        name: &str,
        bytes: &'data [u8],
        file: ElfFile64<'data, object::Endianness>,
    ) -> Result<Self> {
        if !matches!(
            file.architecture(),
            object::Architecture::X86_64 | object::Architecture::Aarch64
        ) || !file.is_little_endian()
            || file.kind() != object::ObjectKind::Dynamic
        {
            return Err("expected an x86-64 or AArch64 little-endian ELF shared library".into());
        }
        if !matches!(file.elf_header().e_ident().os_abi, 0 | 3)
            || file.elf_header().e_flags(file.endian()) != 0
        {
            return Err("unsupported shared-library OS ABI or machine flags".into());
        }
        let mut needed = std::path::Path::new(name)
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("shared library needs a UTF-8 basename")?
            .to_owned();
        let (entries, _) = file
            .elf_section_table()
            .dynamic(file.endian(), bytes)
            .map_err(|e| e.to_string())?
            .ok_or("shared library is missing its dynamic table")?;
        if entries.iter().any(|e| {
            e.tag32(file.endian()) == Some(object::elf::DT_FLAGS_1)
                && e.d_val(file.endian()) & u64::from(object::elf::DF_1_PIE) != 0
        }) {
            return Err("PIE executables cannot be used as shared libraries".into());
        }
        let strings = file.elf_dynamic_symbol_table().strings();
        if !entries
            .iter()
            .any(|e| e.tag32(file.endian()) == Some(object::elf::DT_NULL))
        {
            return Err("unterminated shared-library dynamic table".into());
        }
        for entry in entries
            .iter()
            .take_while(|e| e.tag32(file.endian()) != Some(object::elf::DT_NULL))
        {
            if entry.tag32(file.endian()) == Some(object::elf::DT_SONAME) {
                needed = std::str::from_utf8(
                    entry
                        .string(file.endian(), strings)
                        .map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?
                .into();
            }
        }
        if needed.is_empty() || needed.contains('\0') {
            return Err("invalid shared library SONAME".into());
        }
        let versions = file
            .elf_section_table()
            .versions(file.endian(), bytes)
            .map_err(|e| e.to_string())?;
        let mut exports = BTreeMap::new();
        let mut required = BTreeSet::new();
        let mut references = BTreeSet::new();
        let lookup_symbols = relocation_symbols(&file, bytes, entries)?;
        let symbolic = entries
            .iter()
            .take_while(|e| e.tag32(file.endian()) != Some(object::elf::DT_NULL))
            .any(|e| {
                e.tag32(file.endian()) == Some(object::elf::DT_SYMBOLIC)
                    || (e.tag32(file.endian()) == Some(object::elf::DT_FLAGS)
                        && e.d_val(file.endian()) & u64::from(object::elf::DF_SYMBOLIC) != 0)
            });
        for s in file.dynamic_symbols() {
            let SymbolFlags::Elf { st_info, st_other } = s.flags() else {
                unreachable!()
            };
            // A defined export alone is not a reference. A real symbol-based
            // runtime relocation can preempt it unless visibility, local
            // binding, or DT_SYMBOLIC/DF_SYMBOLIC binds it to this DSO.
            // A nondefault version is not itself local visibility.
            if !s.is_undefined()
                && lookup_symbols.contains(&s.index().0)
                && st_other & 3 == object::elf::STV_DEFAULT
                && !symbolic
            {
                match st_info >> 4 {
                    object::elf::STB_LOCAL => {}
                    object::elf::STB_GLOBAL
                    | object::elf::STB_WEAK
                    | object::elf::STB_GNU_UNIQUE => {
                        references.insert(s.name().map_err(|e| e.to_string())?);
                    }
                    binding => {
                        return Err(format!("unsupported dynamic lookup binding {binding}").into());
                    }
                }
            }
            if s.is_undefined() && (s.is_global() || s.is_weak()) {
                let name = s.name().map_err(|e| e.to_string())?;
                references.insert(name);
                if !s.is_weak() {
                    required.insert(name);
                }
            }
            if s.is_undefined() || (!s.is_global() && !s.is_weak()) {
                continue;
            }
            if !matches!(st_other & 3, 0 | 3) {
                continue;
            }
            let version = if let Some(table) = &versions {
                let index = table.version_index(file.endian(), s.index());
                if index.is_hidden() || index.is_local() {
                    continue;
                }
                table
                    .version(index)
                    .map_err(|e| e.to_string())?
                    .map(|v| std::str::from_utf8(v.name()).map_err(|e| e.to_string()))
                    .transpose()?
            } else {
                None
            };
            let section_align = s
                .section_index()
                .and_then(|i| file.section_by_index(i).ok())
                .map_or(1, |section| section.align().max(1));
            let address_align = 1u64 << s.address().trailing_zeros().min(63);
            exports.insert(
                s.name().map_err(|e| e.to_string())?,
                Export {
                    kind: st_info & 15,
                    version,
                    size: s.size(),
                    align: section_align.min(address_align),
                },
            );
        }
        Ok(Self {
            arm: file.architecture() == object::Architecture::Aarch64,
            needed,
            exports,
            required,
            references,
            as_needed: false,
        })
    }
}

/// The address and output section index of each definition in `.dynsym`.
pub(super) type Addresses<'a> = crate::fx::Map<&'a str, (u64, u32)>;

/// Inspect the loader's REL/RELA and PLT tables, not section names or
/// Object::dynamic_relocations (which silently skips bad sh_link/tails).
/// This interface reader requires runtime tables to have matching allocated
/// section metadata and LOAD bytes. RELR has no symbol indices; NONE,
/// RELATIVE[64] and IRELATIVE likewise do not perform symbol lookup.
fn relocation_symbols(
    file: &ElfFile64<'_>,
    bytes: &[u8],
    entries: &[object::elf::Dyn64<object::Endianness>],
) -> Result<BTreeSet<usize>> {
    use object::elf::*;
    let endian = file.endian();
    let mut tags = BTreeMap::new();
    for entry in entries
        .iter()
        .take_while(|e| e.tag32(endian) != Some(DT_NULL))
    {
        if let Some(tag) = entry.tag32(endian) {
            // Android packed REL/RELA also contain symbol lookups; do not
            // silently treat a table we cannot inspect as reference-free.
            if matches!(tag, 0x6000_000f..=0x6000_0012) {
                return Err("packed dynamic symbol relocations are unsupported".into());
            }
            if matches!(
                tag,
                DT_REL
                    | DT_RELSZ
                    | DT_RELENT
                    | DT_RELA
                    | DT_RELASZ
                    | DT_RELAENT
                    | DT_JMPREL
                    | DT_PLTRELSZ
                    | DT_PLTREL
                    | DT_SYMTAB
                    | DT_SYMENT
                    | DT_STRTAB
                    | DT_STRSZ
                    | DT_FLAGS
                    | DT_SYMBOLIC
            ) && tags.insert(tag, entry.d_val(endian)).is_some()
            {
                return Err(format!("duplicate dynamic relocation/symbol tag {tag}").into());
            }
        }
    }
    let mut tables = Vec::new();
    for (address, size, entry, kind, width) in [
        (DT_RELA, DT_RELASZ, DT_RELAENT, SHT_RELA, 24),
        (DT_REL, DT_RELSZ, DT_RELENT, SHT_REL, 16),
    ] {
        if tags.get(&size).copied().unwrap_or(0) != 0 {
            if tags.get(&entry) != Some(&width) {
                return Err("invalid dynamic relocation entry size".into());
            }
            tables.push((
                *tags
                    .get(&address)
                    .ok_or("missing dynamic relocation address")?,
                tags[&size],
                kind,
                width,
            ));
        } else if tags.contains_key(&address) && !tags.contains_key(&size) {
            return Err("missing dynamic relocation table size".into());
        }
    }
    if tags.get(&DT_PLTRELSZ).copied().unwrap_or(0) != 0 {
        let (kind, width) = match tags.get(&DT_PLTREL).copied() {
            Some(v) if v == u64::from(DT_RELA) => (SHT_RELA, 24),
            Some(v) if v == u64::from(DT_REL) => (SHT_REL, 16),
            _ => return Err("invalid dynamic PLT relocation format".into()),
        };
        tables.push((
            *tags
                .get(&DT_JMPREL)
                .ok_or("missing dynamic PLT relocation address")?,
            tags[&DT_PLTRELSZ],
            kind,
            width,
        ));
    } else if tags.contains_key(&DT_JMPREL) && !tags.contains_key(&DT_PLTRELSZ) {
        return Err("missing dynamic PLT relocation size".into());
    }
    let mut symbols = BTreeSet::new();
    let mut dynamic_segments = 0;
    for p in file.elf_program_headers() {
        if p.p_type(endian) == PT_DYNAMIC {
            dynamic_segments += 1;
            let segment = p
                .dynamic(endian, bytes)
                .map_err(|e| e.to_string())?
                .unwrap();
            if !segment
                .iter()
                .map(|e| (e.d_tag(endian), e.d_val(endian)))
                .eq(entries.iter().map(|e| (e.d_tag(endian), e.d_val(endian))))
            {
                return Err("dynamic relocation section/segment tables disagree".into());
            }
        }
    }
    if tables.is_empty() {
        return Ok(symbols);
    }
    if dynamic_segments != 1 {
        return Err("dynamic relocations require one matching PT_DYNAMIC".into());
    }
    let symtab = file.elf_dynamic_symbol_table();
    let section = file
        .section_by_index(symtab.section())
        .map_err(|e| e.to_string())?;
    if tags.get(&DT_SYMTAB) != Some(&section.address())
        || tags.get(&DT_SYMENT) != Some(&24)
        || section.elf_section_header().sh_entsize(endian) != 24
        || !section.size().is_multiple_of(24)
    {
        return Err("dynamic relocations require the selected SHT_DYNSYM association".into());
    }
    let strings = file
        .section_by_index(object::SectionIndex(
            section.elf_section_header().sh_link(endian) as usize,
        ))
        .map_err(|e| e.to_string())?;
    if tags.get(&DT_STRTAB) != Some(&strings.address())
        || tags.get(&DT_STRSZ) != Some(&strings.size())
    {
        return Err("dynamic relocations require matching dynamic symbol strings".into());
    }
    for section in [section, strings] {
        let data = section.data().map_err(|e| e.to_string())?;
        if section.elf_section_header().sh_flags(endian) & u64::from(SHF_ALLOC) == 0
            || !file.elf_program_headers().iter().any(|p| {
                p.p_type(endian) == PT_LOAD
                    && p.data_range(endian, bytes, section.address(), section.size())
                        .ok()
                        .flatten()
                        == Some(data)
            })
        {
            return Err("dynamic symbols/strings are not backed by matching LOAD bytes".into());
        }
    }
    for (address, size, kind, width) in tables {
        if !size.is_multiple_of(width) || address.checked_add(size).is_none() {
            return Err("invalid dynamic relocation table bounds".into());
        }
        let mut data = None;
        for section in file.sections() {
            let raw = section.elf_section_header();
            if raw.sh_type(endian) != kind || raw.sh_flags(endian) & u64::from(SHF_ALLOC) == 0 {
                continue;
            }
            if let Some(range) = section
                .data_range(address, size)
                .map_err(|e| e.to_string())?
            {
                if raw.sh_link(endian) as usize != symtab.section().0
                    || raw.sh_entsize(endian) != width
                    || !(address - section.address()).is_multiple_of(width)
                    || !section.size().is_multiple_of(width)
                {
                    return Err("invalid dynamic relocation section/symbol association".into());
                }
                if data.replace(range).is_some() {
                    return Err("ambiguous dynamic relocation section association".into());
                }
            }
        }
        let data =
            data.ok_or("dynamic relocation table lacks matching allocated section metadata")?;
        if !file.elf_program_headers().iter().any(|p| {
            p.p_type(endian) == PT_LOAD
                && p.data_range(endian, bytes, address, size).ok().flatten() == Some(data)
        }) {
            return Err("dynamic relocation table is not backed by matching LOAD bytes".into());
        }
        for row in data.chunks_exact(width as usize) {
            let info = u64::from_le_bytes(row[8..16].try_into().unwrap());
            let kind = info as u32;
            let symbol = (info >> 32) as usize;
            let arm = file.architecture() == object::Architecture::Aarch64;
            if kind
                == if arm {
                    R_AARCH64_IRELATIVE
                } else {
                    R_X86_64_IRELATIVE
                }
                && symbol != 0
            {
                return Err("IRELATIVE dynamic relocation must be symbol-free".into());
            }
            // COPY lookup excludes the executable from its provider scope.
            if if arm {
                matches!(
                    kind,
                    0 | R_AARCH64_RELATIVE | R_AARCH64_IRELATIVE | R_AARCH64_COPY
                )
            } else {
                matches!(
                    kind,
                    R_X86_64_NONE
                        | R_X86_64_RELATIVE
                        | R_X86_64_RELATIVE64
                        | R_X86_64_IRELATIVE
                        | R_X86_64_COPY
                )
            } {
                continue;
            }
            if symbol >= symtab.len() {
                return Err("dynamic relocation references an invalid symbol index".into());
            }
            if symbol != 0 {
                symbols.insert(symbol);
            }
        }
    }
    Ok(symbols)
}
#[derive(Clone, Copy)]
pub(super) struct Import<'a> {
    pub index: u32,
    pub kind: u8,
    pub weak: bool,
    pub library: Option<usize>,
    pub version: Option<&'a str>,
    /// A shared library's own preemptible definition. Its `.dynsym` entry is
    /// a definition, and references that need a runtime lookup bind through
    /// its GOT slot or stub.
    pub defined: bool,
    /// Whether references load the symbol's address from a GOT slot.
    pub slot: bool,
    /// Whether calls go through a stub.
    pub stub: bool,
    /// Offset of this import's GOT slot in `.got.imports`, if any.
    pub slot_offset: Option<u64>,
    /// Whether the executable's stub is the function's address in every
    /// module, because code here refers to the address directly. GOT loads
    /// then use a second slot, since the stub's own slot holds the target.
    pub canonical: bool,
    /// Offset of this import's PLT stub in `.plt`, if any.
    pub stub_offset: Option<u64>,
    /// `(offset, size)` in `.dynbss` for copy-relocated imported data, if any.
    pub copy: Option<(u64, u64)>,
}
/// Imports that an executable's code or read-only data refers to directly.
#[derive(Default)]
pub(super) struct Direct<'a> {
    /// Data that needs a copy relocation.
    pub copied: BTreeSet<&'a str>,
    /// Functions whose stub becomes their address.
    pub functions: BTreeSet<&'a str>,
}
pub(super) struct Definition<'a> {
    pub name: &'a str,
    pub info: u8,
    pub other: u8,
    pub size: u64,
    /// Its `.gnu.version` entry.
    pub version: u16,
}
/// Each synthesized section carries its ELF header metadata separately from
/// normal PROGBITS/NOBITS contributions.
struct Header {
    index: usize,
    kind: u32,
    link: u32,
    info: u32,
    entsize: u64,
}
pub(super) struct Dynamic<'a> {
    arm: bool,
    /// Sorted imports in name order, paired with an O(1) lookup index.
    imports: Vec<(&'a str, Import<'a>)>,
    import_index: crate::fx::Map<&'a str, usize>,
    has_stubs: bool,
    definitions: Vec<Definition<'a>>,
    pub interp: Option<usize>,
    pub table: usize,
    pub got: usize,
    plt: usize,
    dynstr: usize,
    dynsym: usize,
    /// The SysV `.hash` table.
    hash: Option<usize>,
    /// The number of undefined `.dynsym` entries, which precede the definitions.
    undefined: usize,
    /// The defined `.dynsym` entries, in order, and the index of each.
    hashed: Vec<&'a str>,
    positions: crate::fx::Map<&'a str, u32>,
    /// The `.gnu.hash` table, with its bucket and Bloom filter word counts.
    gnu_hash: Option<(usize, usize, usize)>,
    rela: usize,
    versym: usize,
    verneed: usize,
    headers: Vec<Header>,
    strings: Vec<u8>,
    symbol_names: crate::fx::Map<&'a str, u32>,
    /// The `.dynstr` offset of each library's name, unless it is unused.
    needed: Vec<Option<u32>>,
    /// The tag and value of `DT_RUNPATH` or `DT_RPATH`.
    runpath: Option<(u32, u32)>,
    /// The `.gnu.version_d` section and its contents.
    verdef: Option<(usize, Vec<u8>, usize)>,
    /// `(version_index, dynstr_offset)` per `(library, version)`.
    versions: BTreeMap<(usize, &'a str), (u16, u32)>,
    pub relocations: Vec<(u64, u32, u32, i64)>,
    expected_relocations: usize,
    dynbss: usize,
    ibt: bool,
    shared: bool,
    soname: Option<u32>,
    /// `DT_FLAGS` and `DT_FLAGS_1`.
    flags: [u32; 2],
    /// The address of image offset 0.
    base: u64,
    lifecycle: lifecycle::Plan,
}
impl<'a> Dynamic<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        sections: &mut Vec<Section<'a>>,
        imports: &BTreeMap<&'a str, Import<'a>>,
        definitions: Vec<Definition<'a>>,
        libraries: &[Library<'a>],
        used: &[bool],
        options: &super::Options,
        nodes: &[super::export::Node],
        absolute_relocations: usize,
        Direct { copied, functions }: &Direct<'a>,
        ibt: bool,
        lifecycle: lifecycle::Plan,
    ) -> Result<Self> {
        let arm = options.machine == super::Machine::Aarch64;
        // IBT stubs start with ENDBR64 and keep the 16-byte PLT entry size.
        let stub_size = if arm { 16 } else { super::x86_stub_size(ibt) };
        let interpreter = &options.interpreter;
        let runpath = &options.runpath;
        let lifecycle_tags = lifecycle.tag_count(sections);
        if !interpreter.starts_with('/') || interpreter.contains('\0') {
            return fail_kind(
                ErrorKind::InvalidOption,
                "ELF interpreter must be an absolute path without NUL bytes",
            );
        }
        if runpath.iter().any(|s| s.contains('\0')) {
            return fail_kind(ErrorKind::InvalidOption, "invalid runtime library path");
        }
        if let Some(soname) = &options.soname
            && (soname.is_empty() || soname.contains('\0'))
        {
            return fail_kind(
                ErrorKind::InvalidOption,
                "ELF soname must be non-empty and without NUL bytes",
            );
        }
        let style = options.hash_style;
        // Undefined imports come first. Every definition follows: exports, a
        // shared library's preemptible definitions and an executable's copies
        // of library data. The last two keep their import entries. Other
        // modules look definitions up, so `.gnu.hash` covers exactly them.
        let mut imports: Vec<(&'a str, Import<'a>)> =
            imports.iter().map(|(&n, &i)| (n, i)).collect();
        for (name, import) in &mut imports {
            if functions.contains(name) {
                import.canonical = true;
                import.slot = true;
                import.stub = true;
            }
        }
        let looked_up = |name: &str| copied.contains(name) || functions.contains(name);
        let in_image = |name: &str, import: &Import<'_>| import.defined || looked_up(name);
        let undefined = imports.iter().filter(|(n, i)| !in_image(n, i)).count();
        let mut hashed: Vec<&'a str> = definitions
            .iter()
            .map(|d| d.name)
            .chain(
                imports
                    .iter()
                    .filter(|(n, i)| !i.defined && looked_up(n))
                    .map(|&(n, _)| n),
            )
            .collect();
        // `.gnu.hash` chains each bucket's symbols as a contiguous run of
        // `.dynsym`, so they go in bucket order. The sizes follow LLD: four
        // symbols per bucket and 12 Bloom bits each.
        let buckets = (hashed.len() / 4).max(1);
        let bloom_words = (hashed.len() * 12 / 64).max(1).next_power_of_two();
        if style != super::HashStyle::Sysv {
            hashed.sort_by_key(|n| gnu_hash(n.as_bytes()) as usize % buckets);
        }
        let mut positions: crate::fx::Map<&'a str, u32> = Default::default();
        positions.reserve(hashed.len());
        for (i, &n) in hashed.iter().enumerate() {
            positions.insert(n, (undefined + 1 + i) as u32);
        }
        let mut next = 1;
        for (name, import) in &mut imports {
            import.index = match positions.get(*name) {
                Some(&position) => position,
                None if !in_image(name, import) => {
                    next += 1;
                    next - 1
                }
                None => return Err("internal dynamic definition missing from .dynsym".into()),
            };
        }
        let mut strings = vec![0];
        let needed = libraries
            .iter()
            .zip(used)
            .map(|(l, used)| used.then(|| string(&mut strings, &l.needed)))
            .collect::<Vec<_>>();
        let runpath = (!runpath.is_empty()).then(|| {
            let tag = if options.legacy_rpath {
                object::elf::DT_RPATH
            } else {
                object::elf::DT_RUNPATH
            };
            (tag, string(&mut strings, &runpath.join(":")))
        });
        let soname = options.soname.as_ref().map(|s| string(&mut strings, s));
        let mut symbol_names: crate::fx::Map<&'a str, u32> = Default::default();
        symbol_names.reserve(undefined + hashed.len());
        for &(n, _) in &imports {
            if !positions.contains_key(n) {
                symbol_names.insert(n, string(&mut strings, n));
            }
        }
        for &n in &hashed {
            symbol_names.insert(n, string(&mut strings, n));
        }
        let symbol_count = undefined + hashed.len() + 1;
        let mut versions = BTreeMap::new();
        for (_, import) in &imports {
            if let (Some(lib), Some(version)) = (import.library, import.version) {
                let key = (lib, version);
                if !versions.contains_key(&key) {
                    let index = versions.len() + 2 + nodes.len();
                    if index >= 0x8000 {
                        return Err("too many symbol versions".into());
                    }
                    versions.insert(key, (index as u16, string(&mut strings, version)));
                }
            }
        }
        let version_definitions = (!nodes.is_empty()).then(|| {
            version_definitions(nodes, options.soname.as_deref().unwrap_or(""), &mut strings)
        });
        let mut headers = Vec::new();
        let mut add = |name: &'static str,
                       kind: u32,
                       flags: u64,
                       alignment: u64,
                       data: Vec<u8>,
                       link: u32,
                       info: u32,
                       entsize: u64| {
            let index = sections.len();
            sections.push(Section {
                merge: None,
                name: name.into(),
                flags,
                kind,
                align: alignment,
                size: data.len() as u64,
                bss: false,
                data: data.into(),
                offset: 0,
                file_offset: 0,
            });
            headers.push(Header {
                index,
                kind,
                link,
                info,
                entsize,
            });
            index
        };
        let interp = (!options.shared && !options.no_interpreter).then(|| {
            let mut interp_data = interpreter.as_bytes().to_vec();
            interp_data.push(0);
            add(".interp", 1, 2, 1, interp_data, 0, 0, 0)
        });
        let dynstr = add(".dynstr", 3, 2, 1, strings.clone(), 0, 0, 0);
        let dynsym = add(
            ".dynsym",
            11,
            2,
            8,
            vec![0; symbol_count * 24],
            dynstr as u32 + 1,
            1,
            24,
        );
        let hash = (style != super::HashStyle::Gnu).then(|| {
            add(
                ".hash",
                5,
                2,
                4,
                vec![0; (2 + 2 * symbol_count) * 4],
                dynsym as u32 + 1,
                0,
                4,
            )
        });
        let gnu_hash = (style != super::HashStyle::Sysv).then(|| {
            let size = 16 + 8 * bloom_words + 4 * (buckets + hashed.len());
            let index = add(
                ".gnu.hash",
                object::elf::SHT_GNU_HASH,
                2,
                8,
                vec![0; size],
                dynsym as u32 + 1,
                0,
                0,
            );
            (index, buckets, bloom_words)
        });
        let versym = add(
            ".gnu.version",
            0x6fffffff,
            2,
            2,
            vec![0; symbol_count * 2],
            dynsym as u32 + 1,
            0,
            2,
        );
        let verdef = version_definitions.map(|table| {
            let index = add(
                ".gnu.version_d",
                object::elf::SHT_GNU_VERDEF,
                2,
                4,
                vec![0; table.len()],
                dynstr as u32 + 1,
                nodes.len() as u32 + 1,
                0,
            );
            (index, table, nodes.len() + 1)
        });
        let version_libraries = versions
            .keys()
            .map(|(l, _)| *l)
            .collect::<std::collections::BTreeSet<_>>();
        let verneed_size = version_libraries.len() * 16 + versions.len() * 16;
        let verneed = add(
            ".gnu.version_r",
            0x6ffffffe,
            2,
            4,
            vec![0; verneed_size],
            dynstr as u32 + 1,
            version_libraries.len() as u32,
            0,
        );
        // One GOT slot per import. Function stubs jump through the same slot as
        // address-taking code, preserving function pointer identity.
        let mut slot_count = 0u64;
        let mut stub_count = 0u64;
        let mut import_index: crate::fx::Map<&'a str, usize> = Default::default();
        import_index.reserve(imports.len());
        for (idx, (name, import)) in imports.iter_mut().enumerate() {
            import_index.insert(*name, idx);
            if import.slot {
                import.slot_offset = Some(slot_count * 8);
                slot_count += 1 + u64::from(import.canonical);
            }
            if import.stub {
                import.stub_offset = Some(stub_count * stub_size);
                stub_count += 1;
            }
        }
        let got = add(
            ".got.imports",
            1,
            3,
            8,
            vec![0; slot_count as usize * 8],
            0,
            0,
            0,
        );
        let mut dynbss = Section {
            merge: None,
            name: ".dynbss".into(),
            flags: 3,
            kind: 8,
            align: 1,
            size: 0,
            bss: true,
            data: Vec::new().into(),
            offset: 0,
            file_offset: 0,
        };
        let mut copy_count = 0usize;
        for &name in copied {
            let idx = import_index[name];
            let export = imports[idx]
                .1
                .library
                .and_then(|l| libraries[l].exports.get(name))
                .ok_or("internal copy relocation without a library definition")?;
            if export.size == 0 {
                return Err(format!(
                    "imported data `{name}` has no size to copy; compile its references with -fPIC"
                )
                .into());
            }
            let offset = super::align(dynbss.size, export.align)?;
            imports[idx].1.copy = Some((offset, export.size));
            copy_count += 1;
            dynbss.size = super::end(offset, export.size)?;
            dynbss.align = dynbss.align.max(export.align);
        }

        let plt = add(
            ".plt",
            1,
            6,
            8,
            vec![0; stub_count as usize * stub_size as usize],
            0,
            0,
            8,
        );
        let expected_relocations = slot_count as usize + absolute_relocations + copy_count;
        let rela = add(
            ".rela.dyn",
            4,
            2,
            8,
            vec![0; expected_relocations * 24],
            dynsym as u32 + 1,
            0,
            24,
        );
        let flags = dynamic_flags(options);
        // DT_NEEDED + SONAME + hash tables + seven basic tags + DT_DEBUG +
        // version tags + RUNPATH + DT_FLAGS + DT_FLAGS_1 + NULL.
        let count = needed.iter().flatten().count()
            + usize::from(soname.is_some())
            + usize::from(hash.is_some())
            + usize::from(gnu_hash.is_some())
            + 8
            + usize::from(!options.shared)
            + lifecycle_tags
            + usize::from(!versions.is_empty() || verdef.is_some())
            + if versions.is_empty() { 0 } else { 2 }
            + if verdef.is_some() { 2 } else { 0 }
            + usize::from(runpath.is_some())
            + 1
            + usize::from(flags[1] != 0);
        let table = add(
            ".dynamic",
            6,
            3,
            8,
            vec![0; count * 16],
            dynstr as u32 + 1,
            0,
            16,
        );
        let dynbss_index = sections.len();
        sections.push(dynbss);
        Ok(Self {
            arm,
            imports,
            import_index,
            has_stubs: stub_count != 0,
            definitions,
            interp,
            table,
            got,
            plt,
            dynstr,
            dynsym,
            hash,
            undefined,
            hashed,
            positions,
            gnu_hash,
            rela,
            versym,
            verneed,
            headers,
            strings,
            symbol_names,
            needed,
            runpath,
            versions,
            relocations: Vec::new(),
            expected_relocations,
            dynbss: dynbss_index,
            ibt,
            flags,
            verdef,
            shared: options.shared,
            soname,
            base: super::image_base(options),
            lifecycle,
        })
    }
    /// The names of the definitions in `.dynsym`.
    pub fn definitions(&self) -> impl Iterator<Item = &'a str> {
        self.definitions.iter().map(|d| d.name)
    }
    pub fn has_stubs(&self) -> bool {
        self.has_stubs
    }
    pub fn import(&self, name: &str) -> &Import<'a> {
        &self.imports[self.import_index[name]].1
    }
    /// The address that direct references to an import use: its PLT stub, or
    /// its copy for imported data.
    pub fn stub(&self, name: &str, sections: &[Section]) -> Result<u64> {
        let import = self.import(name);
        if let Some((offset, _)) = import.copy {
            return Ok(self.base + sections[self.dynbss].offset + offset);
        }
        import
            .stub_offset
            .map(|o| self.base + sections[self.plt].offset + o)
            .ok_or_else(|| {
                format!("imported data `{name}` needs a GOT relocation or a copy relocation").into()
            })
    }
    pub fn copy_address(&self, name: &str, sections: &[Section]) -> Option<u64> {
        let (offset, _) = self.import(name).copy?;
        Some(self.base + sections[self.dynbss].offset + offset)
    }
    pub fn slot(&self, name: &str, sections: &[Section]) -> u64 {
        let import = self.import(name);
        let offset = import.slot_offset.expect("import has a GOT slot")
            + if import.canonical { 8 } else { 0 };
        self.base + sections[self.got].offset + offset
    }
    pub fn section_header(&self, index: usize) -> Option<(u32, u32, u32, u64)> {
        self.headers
            .iter()
            .find(|h| h.index == index)
            .map(|h| (h.kind, h.link, h.info, h.entsize))
    }
    pub(super) fn extended_sections(&self, definitions: &Addresses<'_>) -> (usize, Vec<u32>) {
        let mut indexes = vec![0; self.undefined + self.hashed.len() + 1];
        for d in &self.definitions {
            let index = definitions[d.name].1;
            if index >= 0xff00 && index != u32::MAX {
                indexes[self.positions[d.name] as usize] = index;
            }
        }
        (self.dynsym + 1, indexes)
    }
    pub fn emit(
        &mut self,
        bytes: &mut [u8],
        sections: &[Section],
        definitions: &Addresses<'_>,
        headers: &[usize],
        resolvers: Vec<(u64, u32, u32, i64)>,
    ) -> Result<()> {
        let at = |i: usize| sections[i].file_offset as usize;
        let symbol_count = self.undefined + self.hashed.len() + 1;
        let mut dynsym = vec![0; symbol_count * 24];
        let mut versym = vec![0; symbol_count * 2];
        for &(name, import) in &self.imports {
            let i = import.index as usize;
            if import.defined {
                if let Some(slot_offset) = import.slot_offset {
                    self.relocations.push((
                        self.base + sections[self.got].offset + slot_offset,
                        import.index,
                        if self.arm { 1025 } else { 6 },
                        0,
                    ));
                }
                continue;
            }
            put32(&mut dynsym, i * 24, self.symbol_names[name]);
            dynsym[i * 24 + 4] = (if import.weak { 2 } else { 1 }) << 4
                | if import.kind == 10 { 2 } else { import.kind };
            let version = match (import.library, import.version) {
                (Some(l), Some(v)) => self.versions[&(l, v)].0,
                _ => 1,
            };
            put16(&mut versym, i * 2, version);
            if let Some((offset, size)) = import.copy {
                // The copy is a definition here, so the library's own
                // references bind to it as well.
                let address = self.base + sections[self.dynbss].offset + offset;
                let section = u16::try_from(headers[self.dynbss])
                    .ok()
                    .filter(|i| *i < object::elf::SHN_LORESERVE)
                    .ok_or("too many sections for a copy relocation")?;
                dynsym[i * 24 + 4] = (object::elf::STB_GLOBAL << 4) | object::elf::STT_OBJECT;
                put16(&mut dynsym, i * 24 + 6, section);
                put64(&mut dynsym, i * 24 + 8, address);
                put64(&mut dynsym, i * 24 + 16, size);
                self.relocations.push((
                    address,
                    import.index,
                    if self.arm {
                        object::elf::R_AARCH64_COPY
                    } else {
                        object::elf::R_X86_64_COPY
                    },
                    0,
                ));
            }
            let Some(slot_offset) = import.slot_offset else {
                continue;
            };
            let slot = self.base + sections[self.got].offset + slot_offset;
            let load = if self.arm { 1025 } else { 6 };
            if !import.canonical {
                self.relocations.push((slot, import.index, load, 0));
                continue;
            }
            // An undefined symbol with an address stands for the function in
            // every lookup but that of a jump slot, which finds the target.
            let stub = import.stub_offset.expect("canonical import has a stub");
            put64(
                &mut dynsym,
                i * 24 + 8,
                self.base + sections[self.plt].offset + stub,
            );
            self.relocations
                .push((slot, import.index, if self.arm { 1026 } else { 7 }, 0));
            self.relocations.push((slot + 8, import.index, load, 0));
        }
        for d in &self.definitions {
            let i = self.positions[d.name] as usize;
            let (value, section) = definitions
                .get(d.name)
                .ok_or("missing exported definition")?;
            put32(&mut dynsym, i * 24, self.symbol_names[d.name]);
            dynsym[i * 24 + 4] = d.info;
            dynsym[i * 24 + 5] = d.other;
            put16(
                &mut dynsym,
                i * 24 + 6,
                if *section >= 0xff00 && *section != u32::MAX {
                    object::elf::SHN_XINDEX
                } else if *section == u32::MAX {
                    object::elf::SHN_ABS
                } else {
                    *section as u16
                },
            );
            put64(&mut dynsym, i * 24 + 8, *value);
            put64(&mut dynsym, i * 24 + 16, d.size);
            put16(&mut versym, i * 2, d.version);
        }
        bytes[at(self.dynsym)..at(self.dynsym) + dynsym.len()].copy_from_slice(&dynsym);
        bytes[at(self.versym)..at(self.versym) + versym.len()].copy_from_slice(&versym);
        if let Some((index, table, _)) = &self.verdef {
            bytes[at(*index)..at(*index) + table.len()].copy_from_slice(table);
        }
        if let Some(hash) = self.hash {
            // The SysV hash table has one bucket per symbol, because the loader
            // searches the executable first for every symbol that it binds.
            let hash = at(hash);
            put32(bytes, hash, symbol_count as u32);
            put32(bytes, hash + 4, symbol_count as u32);
            let mut buckets = vec![0; symbol_count];
            let mut names = vec![""; symbol_count];
            for &(name, import) in &self.imports {
                names[import.index as usize] = name;
            }
            for (&name, &i) in &self.positions {
                names[i as usize] = name;
            }
            for (i, name) in names.iter().enumerate().skip(1) {
                let bucket = &mut buckets[elf_hash(name.as_bytes()) as usize % symbol_count];
                let next = std::mem::replace(bucket, i as u32);
                put32(bytes, hash + 8 + (symbol_count + i) * 4, next);
            }
            for (i, first) in buckets.into_iter().enumerate() {
                put32(bytes, hash + 8 + i * 4, first);
            }
        }
        if let Some((table, buckets, bloom_words)) = self.gnu_hash {
            self.emit_gnu_hash(&mut bytes[at(table)..], buckets, bloom_words);
        }
        for &(_, import) in &self.imports {
            let Some(offset) = import.stub_offset else {
                continue;
            };
            let slot = self.base
                + sections[self.got].offset
                + import.slot_offset.expect("stubbed import has GOT slot");
            let file_start = at(self.plt) + offset as usize;
            let vaddr_start = self.base + sections[self.plt].offset + offset;
            if self.arm {
                aarch64_stub(bytes, file_start, vaddr_start, slot)?;
                continue;
            }
            super::x86_stub(bytes, file_start, vaddr_start, slot, self.ibt)?;
        }
        let groups = self
            .versions
            .keys()
            .map(|(l, _)| *l)
            .collect::<std::collections::BTreeSet<_>>();
        let mut cursor = at(self.verneed);
        for (gi, lib) in groups.iter().enumerate() {
            let entries = self
                .versions
                .iter()
                .filter(|((l, _), _)| l == lib)
                .collect::<Vec<_>>();
            let length = 16 + entries.len() * 16;
            put16(bytes, cursor, 1);
            put16(bytes, cursor + 2, entries.len() as u16);
            put32(
                bytes,
                cursor + 4,
                self.needed[*lib].ok_or("versioned import from an unused library")?,
            );
            put32(bytes, cursor + 8, 16);
            put32(
                bytes,
                cursor + 12,
                if gi + 1 == groups.len() {
                    0
                } else {
                    length as u32
                },
            );
            for (i, ((_, version), (index, name_offset))) in entries.iter().enumerate() {
                let aux = cursor + 16 + i * 16;
                put32(bytes, aux, elf_hash(version.as_bytes()));
                put16(bytes, aux + 6, *index);
                put32(bytes, aux + 8, *name_offset);
                put32(bytes, aux + 12, if i + 1 == entries.len() { 0 } else { 16 });
            }
            cursor += length;
        }
        // IFUNC resolvers may read relocated data, so they run last.
        self.relocations.extend(resolvers);
        if self.relocations.len() != self.expected_relocations {
            return Err("internal dynamic relocation count mismatch".into());
        }
        for (i, (offset, symbol, kind, addend)) in self.relocations.iter().enumerate() {
            let r = at(self.rela) + i * 24;
            put64(bytes, r, *offset);
            put64(bytes, r + 8, u64::from(*symbol) << 32 | u64::from(*kind));
            put64(bytes, r + 16, *addend as u64);
        }
        let mut tags = self
            .needed
            .iter()
            .flatten()
            .map(|n| (1, u64::from(*n)))
            .collect::<Vec<_>>();
        tags.extend(self.hash.map(|i| (4, self.base + sections[i].offset)));
        tags.extend(self.gnu_hash.map(|(i, ..)| {
            (
                u64::from(object::elf::DT_GNU_HASH),
                self.base + sections[i].offset,
            )
        }));
        tags.extend([
            (5, self.base + sections[self.dynstr].offset),
            (6, self.base + sections[self.dynsym].offset),
            (7, self.base + sections[self.rela].offset),
            (8, sections[self.rela].size),
            (9, 24),
            (10, self.strings.len() as u64),
            (11, 24),
        ]);
        if !self.shared {
            // The loader fills this writable slot with its r_debug rendezvous.
            // GDB's probes interface needs it even though PLT binding is eager.
            tags.push((u64::from(object::elf::DT_DEBUG), 0));
        }
        if let Some(soname) = self.soname {
            tags.push((u64::from(object::elf::DT_SONAME), u64::from(soname)));
        }
        if !self.versions.is_empty() || self.verdef.is_some() {
            tags.push((0x6ffffff0, self.base + sections[self.versym].offset));
        }
        if let Some((index, _, count)) = self.verdef {
            tags.extend([
                (
                    u64::from(object::elf::DT_VERDEF),
                    self.base + sections[index].offset,
                ),
                (u64::from(object::elf::DT_VERDEFNUM), count as u64),
            ]);
        }
        if !self.versions.is_empty() {
            tags.extend([
                (0x6ffffffe, self.base + sections[self.verneed].offset),
                (0x6fffffff, groups.len() as u64),
            ]);
        }
        if let Some((tag, runpath)) = self.runpath {
            tags.push((u64::from(tag), u64::from(runpath)));
        }
        tags.extend(self.lifecycle.tags(sections, self.base)?);
        tags.push((u64::from(object::elf::DT_FLAGS), u64::from(self.flags[0])));
        if self.flags[1] != 0 {
            tags.push((u64::from(object::elf::DT_FLAGS_1), u64::from(self.flags[1])));
        }
        tags.push((0, 0));
        if tags.len() * 16 != sections[self.table].size as usize {
            return Err("internal dynamic table size mismatch".into());
        }
        for (i, (tag, value)) in tags.iter().enumerate() {
            put64(bytes, at(self.table) + i * 16, *tag);
            put64(bytes, at(self.table) + i * 16 + 8, *value);
        }
        Ok(())
    }
}
impl Dynamic<'_> {
    /// Writes `.gnu.hash` for the definitions, which follow the undefined
    /// imports in `.dynsym` and are already sorted by bucket.
    fn emit_gnu_hash(&self, table: &mut [u8], buckets: usize, bloom_words: usize) {
        const SHIFT: u32 = 26;
        let first = self.undefined + 1;
        put32(table, 0, buckets as u32);
        put32(table, 4, first as u32);
        put32(table, 8, bloom_words as u32);
        put32(table, 12, SHIFT);
        let hashes = self
            .hashed
            .iter()
            .map(|n| gnu_hash(n.as_bytes()))
            .collect::<Vec<_>>();
        let mut bloom = vec![0u64; bloom_words];
        let mut heads = vec![0u32; buckets];
        let chains = 16 + 8 * bloom_words + 4 * buckets;
        for (i, &h) in hashes.iter().enumerate() {
            bloom[(h / 64) as usize % bloom_words] |= 1 << (h % 64) | 1 << ((h >> SHIFT) % 64);
            let bucket = h as usize % buckets;
            if heads[bucket] == 0 {
                heads[bucket] = (first + i) as u32;
            }
            // The low bit marks the last symbol of a bucket's chain.
            let last = hashes
                .get(i + 1)
                .is_none_or(|&next| next as usize % buckets != bucket);
            put32(table, chains + 4 * i, h & !1 | u32::from(last));
        }
        for (i, word) in bloom.into_iter().enumerate() {
            put64(table, 16 + 8 * i, word);
        }
        for (i, head) in heads.into_iter().enumerate() {
            put32(table, 16 + 8 * bloom_words + 4 * i, head);
        }
    }
}

/// `DT_FLAGS` and `DT_FLAGS_1`.
fn dynamic_flags(options: &super::Options) -> [u32; 2] {
    use object::elf::*;
    let mut flags = [DF_BIND_NOW, 0];
    // A dynamic list leaves its symbols to the loader, so it rules the flag out.
    if options.shared
        && options.symbolic == super::Symbolic::All
        && options.dynamic_lists.is_empty()
        && options.export_dynamic_symbols.is_empty()
    {
        flags[0] |= DF_SYMBOLIC;
    }
    if options.pie && !options.shared {
        flags[1] |= DF_1_PIE;
    }
    if options.loader_flags.no_delete {
        flags[1] |= DF_1_NODELETE;
    }
    if options.loader_flags.origin {
        flags[0] |= DF_ORIGIN;
        flags[1] |= DF_1_ORIGIN;
    }
    flags
}

/// The `.gnu.version_d` contents: the library itself, then each node with its
/// parent.
fn version_definitions(
    nodes: &[super::export::Node],
    library: &str,
    strings: &mut Vec<u8>,
) -> Vec<u8> {
    let mut table = Vec::new();
    let mut define = |index: usize, names: &[&str], last: bool| {
        let at = table.len();
        let length = 20 + 8 * names.len();
        table.resize(at + length, 0);
        put16(&mut table, at, 1);
        put16(
            &mut table,
            at + 2,
            if index == 1 {
                object::elf::VER_FLG_BASE
            } else {
                0
            },
        );
        put16(&mut table, at + 4, index as u16);
        put16(&mut table, at + 6, names.len() as u16);
        put32(&mut table, at + 8, elf_hash(names[0].as_bytes()));
        put32(&mut table, at + 12, 20);
        put32(&mut table, at + 16, if last { 0 } else { length as u32 });
        for (i, name) in names.iter().enumerate() {
            let aux = at + 20 + 8 * i;
            put32(&mut table, aux, string(strings, name));
            put32(
                &mut table,
                aux + 4,
                if i + 1 == names.len() { 0 } else { 8 },
            );
        }
    };
    define(1, &[library], nodes.is_empty());
    for (i, node) in nodes.iter().enumerate() {
        let names: Vec<_> = std::iter::once(node.name.as_str())
            .chain(node.parent.as_deref())
            .collect();
        define(i + 2, &names, i + 1 == nodes.len());
    }
    table
}

/// Writes `adrp`, `ldr`, `add` and `br` through the slot. IP0 ends up holding
/// the slot address, as in the ABI's PLT entries.
pub(super) fn aarch64_stub(bytes: &mut [u8], start: usize, vaddr: u64, slot: u64) -> Result<()> {
    for (i, (kind, word)) in [(275, 0x90000010u32), (312, 0xf9400211), (277, 0x91000210)]
        .into_iter()
        .enumerate()
    {
        let encoded = super::aarch64::apply(
            kind,
            i128::from(slot),
            i128::from(vaddr + i as u64 * 4),
            &word.to_le_bytes(),
        )?;
        bytes[start + i * 4..start + i * 4 + 4].copy_from_slice(&encoded);
    }
    put32(bytes, start + 12, 0xd61f0220);
    Ok(())
}

fn gnu_hash(name: &[u8]) -> u32 {
    name.iter().fold(5381u32, |h, &b| {
        h.wrapping_mul(33).wrapping_add(u32::from(b))
    })
}

fn elf_hash(name: &[u8]) -> u32 {
    let mut hash = 0u32;
    for &b in name {
        hash = (hash << 4).wrapping_add(u32::from(b));
        let high = hash & 0xf0000000;
        if high != 0 {
            hash ^= high >> 24;
        }
        hash &= !high;
    }
    hash
}
