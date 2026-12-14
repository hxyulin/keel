use super::zero_fill;
use crate::{Error, ErrorKind, Result, fail, fail_kind};
use std::borrow::Cow;

pub(crate) struct Reader<'a>(pub &'a [u8]);
impl<'a> Reader<'a> {
    pub fn bytes(&self, at: usize, len: usize) -> Result<&'a [u8]> {
        self.0
            .get(at..at.checked_add(len).ok_or("offset overflow")?)
            .ok_or_else(|| "truncated Mach-O input".into())
    }
    pub fn u32(&self, at: usize) -> Result<u32> {
        Ok(u32::from_le_bytes(self.bytes(at, 4)?.try_into().unwrap()))
    }
    pub fn u64(&self, at: usize) -> Result<u64> {
        Ok(u64::from_le_bytes(self.bytes(at, 8)?.try_into().unwrap()))
    }
    pub fn string(&self, at: usize, len: usize) -> Result<String> {
        let bytes = self.bytes(at, len)?;
        let end = bytes.iter().position(|b| *b == 0).unwrap_or(len);
        Ok(std::str::from_utf8(&bytes[..end])
            .map_err(|_| "non-UTF8 Mach-O name")?
            .into())
    }
    /// The NUL-terminated name at `at`, borrowed from the input.
    pub fn name(&self, at: usize) -> Result<&'a str> {
        let bytes = self.0.get(at..).ok_or("truncated Mach-O input")?;
        std::ffi::CStr::from_bytes_until_nul(bytes)
            .map_err(|_| "unterminated symbol name")?
            .to_str()
            .map_err(|_| "non-UTF8 Mach-O name".into())
    }
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Operation {
    #[default]
    Foreign,
    Single,
    Difference,
    PagePair,
}
#[derive(Debug, Clone, Default)]
pub(crate) struct Reloc {
    pub offset: u32,
    pub symbol: u32,
    pub external: bool,
    pub pc: bool,
    pub width: u8,
    pub kind: u8,
    /// Zero for foreign Mach-O records; native operations carry explicit addends.
    pub operation: Operation,
    pub addend: i64,
    /// Subtracted symbol ID for a difference, low instruction offset for a pair.
    pub aux: u32,
}
#[derive(Debug, Clone)]
pub(crate) struct Symbol<'a> {
    /// Borrowed from the input's string table, owned for native objects.
    pub name: Cow<'a, str>,
    pub kind: u8,
    pub section: usize,
    pub desc: u16,
    pub value: u64,
}
fn read_reloc(record: &[u8; 8]) -> Reloc {
    let bits = u32::from_le_bytes(record[4..].try_into().unwrap());
    Reloc {
        offset: u32::from_le_bytes(record[..4].try_into().unwrap()),
        symbol: bits & 0xffffff,
        external: bits & (1 << 27) != 0,
        pc: bits & (1 << 24) != 0,
        width: 1 << ((bits >> 25) & 3),
        kind: (bits >> 28) as u8,
        ..Reloc::default()
    }
}
fn section_payload<'a>(
    r: &Reader<'a>,
    header: usize,
    size: usize,
    zero_fill: bool,
) -> Result<(&'a [u8], &'a [[u8; 8]])> {
    let data = if zero_fill {
        &[]
    } else {
        r.bytes(r.u32(header + 48)? as usize, size)?
    };
    let count = r.u32(header + 60)? as usize;
    let start = r.u32(header + 56)? as usize;
    let relocations = r.bytes(start, count.checked_mul(8).ok_or("relocation overflow")?)?;
    Ok((data, relocations.as_chunks::<8>().0))
}

#[derive(Clone, Copy)]
pub(crate) enum Relocations<'a> {
    Decoded(&'a [Reloc]),
    Packed(&'a [[u8; 8]]),
}

impl<'a> Relocations<'a> {
    pub(crate) fn len(self) -> usize {
        match self {
            Self::Decoded(relocs) => relocs.len(),
            Self::Packed(relocs) => relocs.len(),
        }
    }

    pub(crate) fn get(self, index: usize) -> Option<Reloc> {
        match self {
            Self::Decoded(relocs) => relocs.get(index).cloned(),
            Self::Packed(relocs) => relocs.get(index).map(read_reloc),
        }
    }

    pub(crate) fn slice(self, range: std::ops::Range<usize>) -> Self {
        match self {
            Self::Decoded(relocs) => Self::Decoded(&relocs[range]),
            Self::Packed(relocs) => Self::Packed(&relocs[range]),
        }
    }

    pub(crate) fn iter(self) -> impl ExactSizeIterator<Item = Reloc> + use<'a> {
        (0..self.len()).map(move |i| self.get(i).expect("relocation iterator index"))
    }
}

pub(crate) const UNSIGNED: u8 = object::macho::ARM64_RELOC_UNSIGNED;
pub(crate) const SUBTRACTOR: u8 = object::macho::ARM64_RELOC_SUBTRACTOR;
pub(crate) const ADDEND: u8 = object::macho::ARM64_RELOC_ADDEND;

/// One relocation after ARM64_RELOC_ADDEND prefixes and
/// SUBTRACTOR/UNSIGNED pairs are decoded and validated.
#[derive(Clone)]
pub(crate) enum Fixup {
    Native(Reloc),
    /// `addend` is the signed 24-bit value of a preceding ADDEND, or 0.
    Single {
        reloc: Reloc,
        addend: i64,
    },
    /// SUBTRACTOR (`minus`) followed by UNSIGNED (`plus`) at the same field.
    Difference {
        minus: Reloc,
        plus: Reloc,
    },
}

/// Decode the fixups whose first record lies in `range`. Records outside it
/// are skipped one at a time without validation.
pub(crate) fn fixups(relocs: &[Reloc], range: std::ops::Range<usize>) -> Fixups<'_> {
    fixups_from(Relocations::Decoded(relocs), range)
}

pub(crate) fn fixups_from(relocs: Relocations<'_>, range: std::ops::Range<usize>) -> Fixups<'_> {
    Fixups {
        relocs,
        at: 0,
        range,
    }
}
pub(crate) struct Fixups<'a> {
    relocs: Relocations<'a>,
    at: usize,
    range: std::ops::Range<usize>,
}
impl Fixups<'_> {
    fn decode(&mut self, r: Reloc) -> Result<Fixup> {
        if r.operation != Operation::Foreign {
            return Ok(Fixup::Native(r));
        }
        match r.kind {
            ADDEND => {
                if r.external || r.pc || (r.width as usize) != 4 {
                    return fail("invalid ARM64_RELOC_ADDEND");
                }
                let next = self.relocs.get(self.at).ok_or("unpaired ADDEND")?;
                if next.offset != r.offset || !matches!(next.kind, 2..=4) {
                    return fail("ADDEND must precede matching branch/page relocation");
                }
                self.at += 1;
                Ok(Fixup::Single {
                    reloc: next,
                    addend: (((r.symbol as usize) as i32) << 8 >> 8) as i64,
                })
            }
            SUBTRACTOR => {
                let plus = self.relocs.get(self.at).ok_or("unpaired SUBTRACTOR")?;
                if !r.external
                    || r.pc
                    || plus.kind != UNSIGNED
                    || (plus.offset as usize) != (r.offset as usize)
                    || (plus.width as usize) != (r.width as usize)
                    || plus.pc
                    || !matches!(r.width as usize, 4 | 8)
                {
                    return fail("invalid SUBTRACTOR/UNSIGNED pair");
                }
                self.at += 1;
                Ok(Fixup::Difference { minus: r, plus })
            }
            _ => Ok(Fixup::Single {
                reloc: r,
                addend: 0,
            }),
        }
    }
}
impl Iterator for Fixups<'_> {
    type Item = Result<Fixup>;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let r = self.relocs.get(self.at)?;
            self.at += 1;
            if self.range.contains(&(r.offset as usize)) {
                return Some(self.decode(r));
            }
        }
    }
}
pub(crate) const COMPACT_UNWIND_SIZE: usize = 32;

#[derive(Clone, Debug, Default)]
pub(crate) struct Section<'a> {
    pub segment: String,
    pub name: String,
    pub address: u64,
    pub size: usize,
    pub alignment: u32,
    pub flags: u32,
    pub data: Cow<'a, [u8]>,
    pub relocs: Vec<Reloc>,
    pub(crate) packed_relocs: &'a [[u8; 8]],
    /// Mach-O records visit offsets from high to low, including pairs.
    pub(crate) descending_relocations: bool,
    pub output: Option<usize>,
    pub offset: usize,
    /// The atoms of a section that dead stripping split, when some of them
    /// are dead, or the strings of a C-string section. Empty when the
    /// section is placed whole.
    pub atoms: Vec<Atom>,
}
/// A byte range of an input section that the linker places on its own.
#[derive(Clone, Debug)]
pub(crate) struct Atom {
    pub start: usize,
    pub end: usize,
    /// Whether the output holds these bytes.
    pub live: bool,
    /// Identical code folding replaced these bytes with a live copy in the
    /// same output section. Labels here take that copy's addresses.
    pub folded: bool,
    /// Its offset in the output section, once placed. A folded atom has the
    /// offset of the copy that stays.
    pub offset: usize,
}
impl Section<'_> {
    pub(crate) fn is_compact_unwind(&self) -> bool {
        self.segment == "__LD" && self.name == "__compact_unwind"
    }

    pub(crate) fn relocations(&self) -> Relocations<'_> {
        if self.packed_relocs.is_empty() {
            Relocations::Decoded(&self.relocs)
        } else {
            Relocations::Packed(self.packed_relocs)
        }
    }

    pub(crate) fn compact_personalities(&self) -> impl Iterator<Item = Reloc> {
        self.relocations()
            .iter()
            .filter(|r| (r.offset as usize) % COMPACT_UNWIND_SIZE == 16)
    }

    /// The atom that a symbol at `offset` belongs to.
    fn atom(&self, offset: usize) -> Option<&Atom> {
        let i = self.atoms.partition_point(|a| a.start <= offset);
        self.atoms.get(i.checked_sub(1)?)
    }
    /// Whether the output holds the bytes at `offset`.
    pub fn live_at(&self, offset: usize) -> bool {
        self.atom(offset).is_none_or(|a| a.live)
    }
    /// Whether a label at `offset` has an address: its bytes are live, or
    /// were folded into a live copy.
    pub fn placed_at(&self, offset: usize) -> bool {
        self.atom(offset).is_none_or(|a| a.live || a.folded)
    }
    /// One atom per NUL-terminated string of a `cstring_literals` section,
    /// live where the section's bytes are live. `None` if the section does
    /// not end in NUL.
    pub(crate) fn string_atoms(&self) -> Option<Vec<Atom>> {
        if self.data.last() != Some(&0) {
            return None;
        }
        let mut start = 0;
        let atoms = self.data.split_inclusive(|&b| b == 0).map(|string| {
            let atom = Atom {
                start,
                end: start + string.len(),
                live: self.live_at(start),
                folded: false,
                offset: 0,
            };
            start = atom.end;
            atom
        });
        Some(atoms.collect())
    }
    fn live_offset(&self, atom: Option<&Atom>, offset: usize) -> Option<usize> {
        match atom {
            None => Some(self.offset + offset),
            Some(a) if a.live => Some(a.offset + (offset - a.start)),
            Some(_) => None,
        }
    }
    /// The output-section offset of a label at input offset `offset`, in a
    /// live atom or in the copy that a folded atom's labels moved to.
    pub(crate) fn placed_offset(&self, offset: usize) -> Option<usize> {
        match self.atom(offset) {
            Some(a) if a.folded => Some(a.offset + (offset - a.start)),
            atom => self.live_offset(atom, offset),
        }
    }
    /// The output-section offset of input offset `offset`.
    pub fn place(&self, offset: usize) -> Result<usize> {
        self.placed_offset(offset)
            .ok_or_else(|| "reference to a dead-stripped atom".into())
    }

    /// Input fixups normally walk atoms backwards. Follow them once instead
    /// of searching the full atom table for liveness and again for placement.
    pub(crate) fn relocation_offsets(&self) -> impl FnMut(usize) -> Option<usize> + '_ {
        let mut atoms = self.atoms.as_slice();
        move |offset| {
            let atom = if self.descending_relocations {
                while atoms.last().is_some_and(|a| offset < a.start) {
                    atoms = &atoms[..atoms.len() - 1];
                }
                atoms.last()
            } else {
                self.atom(offset)
            };
            self.live_offset(atom, offset)
        }
    }
}
#[derive(Clone, Debug)]
pub(crate) struct Object<'a> {
    pub name: String,
    pub sections: Vec<Section<'a>>,
    pub symbols: Cow<'a, [Symbol<'a>]>,
    pub unwind: Vec<NativeUnwind>,
    pub minimum: u32,
    pub debug_bytes: Option<&'a [u8]>,
    /// MH_SUBSECTIONS_VIA_SYMBOLS: no reference between two symbols' bytes
    /// in one section was resolved without a relocation.
    pub subsections: bool,
}
#[derive(Debug, Clone)]
pub(crate) struct NativeUnwind {
    pub owner: usize,
    pub length: u32,
    pub encoding: u32,
    pub personality: Option<usize>,
    pub lsda: Option<usize>,
}

#[derive(Clone, Copy)]
enum ObjectRead {
    Decoded,
    Packed,
}

impl<'a> Object<'a> {
    pub(crate) fn compact_unwind_sections(&self) -> impl Iterator<Item = &Section<'a>> {
        self.sections.iter().filter(|s| s.is_compact_unwind())
    }

    pub(crate) fn from_owned(name: String, object: keel_object::Object) -> Result<Self> {
        let keel_object::Object {
            sections,
            atoms,
            unwind,
            symbols,
            minimum,
            subsections,
        } = object;
        Self::from_native(
            name,
            (minimum, subsections),
            &atoms,
            symbols.into_iter(),
            unwind.into_iter(),
            sections.into_iter(),
            |s, map| {
                Ok(Section {
                    segment: s.segment,
                    name: s.name,
                    size: s.size,
                    alignment: s.alignment,
                    flags: s.flags,
                    data: Cow::Owned(s.data),
                    relocs: native_relocs(s.fixups.into_iter(), map)?,
                    ..Section::default()
                })
            },
        )
    }

    pub(crate) fn from_cache(name: String, cache: keel_object::Cache<'a>) -> Result<Self> {
        let atoms: Vec<_> = cache.atoms().collect();
        Self::from_native(
            name,
            (cache.minimum(), cache.subsections()),
            &atoms,
            cache.symbols().map(|s| s.to_symbol()),
            cache.unwind(),
            cache.sections(),
            |s, map| {
                Ok(Section {
                    segment: s.segment.into(),
                    name: s.name.into(),
                    size: s.size,
                    alignment: s.alignment,
                    flags: s.flags,
                    data: Cow::Borrowed(s.data),
                    relocs: native_relocs(s.fixups(), map)?,
                    ..Section::default()
                })
            },
        )
    }

    fn from_native<S>(
        name: String,
        (minimum, subsections): (u32, bool),
        atoms: &[keel_object::Atom],
        symbols: impl ExactSizeIterator<Item = keel_object::Symbol>,
        unwind: impl Iterator<Item = keel_object::Unwind>,
        sections: impl Iterator<Item = S>,
        load_section: impl Fn(S, &NativeMap) -> Result<Section<'a>>,
    ) -> Result<Self> {
        let (symbols, map) = native_symbols(atoms, symbols)?;
        let unwind = unwind
            .map(|u| native_unwind(u, &map))
            .collect::<Result<_>>()?;
        let object = Self {
            name,
            sections: sections
                .map(|s| load_section(s, &map))
                .collect::<Result<_>>()?,
            symbols: symbols.into(),
            unwind,
            minimum,
            subsections,
            debug_bytes: None,
        };
        validate_object(&object)?;
        Ok(object)
    }

    /// Decode selected archive members for ordinary file links and prepare
    /// mutable relocation records for dead stripping. Section payloads stay
    /// borrowed until relocation or dead stripping writes to them.
    pub(crate) fn decode_relocations(&mut self) {
        for section in &mut self.sections {
            section.relocs = section.packed_relocs.iter().map(read_reloc).collect();
            section.packed_relocs = &[];
        }
    }

    pub fn parse(name: &str, bytes: &'a [u8], retain_debug: bool) -> Result<Self> {
        Self::read(name, bytes, retain_debug, ObjectRead::Decoded)
            .map_err(|e| format!("{name}: {e}").into())
    }
    pub(crate) fn parse_packed(name: &str, bytes: &'a [u8], retain_debug: bool) -> Result<Self> {
        Self::read(name, bytes, retain_debug, ObjectRead::Packed)
            .map_err(|e| format!("{name}: {e}").into())
    }
    fn read(name: &str, bytes: &'a [u8], retain_debug: bool, mode: ObjectRead) -> Result<Self> {
        let packed = matches!(mode, ObjectRead::Packed);
        let r = Reader(bytes);
        if r.u32(0)? != 0xfeedfacf || r.u32(4)? != 0x100000c || r.u32(12)? != 1 {
            return fail("expected a thin little-endian arm64 MH_OBJECT");
        }
        if r.u32(8)? & 0xffffff != 0 {
            return fail("arm64e/authenticated objects are unsupported");
        }
        let ncmds = r.u32(16)? as usize;
        let end = 32usize
            .checked_add(r.u32(20)? as usize)
            .ok_or("command overflow")?;
        r.bytes(32, end - 32)?;
        let mut at = 32;
        let mut sections = Vec::new();
        let mut symtab = None;
        let mut minimum = None;
        let mut catalyst = false;
        for _ in 0..ncmds {
            let cmd = r.u32(at)?;
            let size = r.u32(at + 4)? as usize;
            if size < 8 || !size.is_multiple_of(8) || at + size > end {
                return fail("invalid load command bounds");
            }
            if matches!(cmd, 0x24 | 0x29) && size != 16 {
                return fail("invalid load command size");
            }
            match cmd {
                0x19 => {
                    let count = r.u32(at + 64)? as usize;
                    if size != 72 + count * 80 {
                        return fail("invalid segment section count");
                    }
                    for i in 0..count {
                        let s = at + 72 + i * 80;
                        let flags = r.u32(s + 64)?;
                        let len: usize =
                            r.u64(s + 40)?.try_into().map_err(|_| "section too large")?;
                        let address = r.u64(s + 32)?;
                        address
                            .checked_add(len as u64)
                            .ok_or("section address overflow")?;
                        let alignment = r.u32(s + 52)?;
                        if alignment > 16 {
                            return fail("section alignment exceeds 64 KiB");
                        }
                        let kind = flags & 255;
                        if kind == 0x15 {
                            return fail(
                                "legacy TLS initializer pointer sections are unsupported; use compiler-generated guarded TLS initialization",
                            );
                        }
                        if !supported_section_type(kind) {
                            return fail(format!(
                                "unsupported section type {kind:#x} in {} (unsupported TLS/ObjC/indirect section form)",
                                r.string(s, 16)?
                            ));
                        }
                        let zero = zero_fill(flags);
                        if len > 512 * 1024 * 1024 {
                            return fail("section exceeds basic linker's 512 MiB limit");
                        }
                        let segment = r.string(s + 16, 16)?;
                        let (data, relocations) = section_payload(&r, s, len, zero)?;
                        // Validate every record, including DWARF. Debug maps
                        // use the original snapshot and never patch its sections.
                        let debug = segment == "__DWARF";
                        let decode = !packed && !debug;
                        let mut relocs =
                            Vec::with_capacity(if decode { relocations.len() } else { 0 });
                        let mut descending = true;
                        let mut previous = u32::MAX;
                        for relocation in relocations.iter().map(read_reloc) {
                            if (relocation.offset as usize) & 0x80000000 != 0 {
                                return fail("scattered/negative relocations are unsupported");
                            }
                            if (relocation.offset as usize) + (relocation.width as usize) > len
                                || zero
                            {
                                return fail("relocation outside file-backed section");
                            }
                            descending &= previous >= relocation.offset;
                            previous = relocation.offset;
                            if decode {
                                relocs.push(relocation);
                            }
                        }
                        // GC and import queries read the input directly. The
                        // first relocation to write a surviving section owns it.
                        let data = Cow::Borrowed(if debug { &[][..] } else { data });
                        sections.push(Section {
                            name: r.string(s, 16)?,
                            segment,
                            address,
                            size: len,
                            alignment,
                            flags,
                            data,
                            relocs,
                            packed_relocs: if packed && !debug { relocations } else { &[] },
                            descending_relocations: descending,
                            ..Section::default()
                        });
                    }
                }
                2 => {
                    if size != 24 || symtab.is_some() {
                        return fail("invalid/duplicate symbol table");
                    }
                    symtab = Some((
                        r.u32(at + 8)? as usize,
                        r.u32(at + 12)? as usize,
                        r.u32(at + 16)? as usize,
                        r.u32(at + 20)? as usize,
                    ));
                }
                0x32 => {
                    if size < 24 {
                        return fail("invalid load command size");
                    }
                    // Darwin compiler-rt also advertises Mac Catalyst. Its
                    // deployment target does not apply to the macOS slice.
                    match r.u32(at + 8)? {
                        1 => minimum = Some(r.u32(at + 12)?),
                        6 => catalyst = true,
                        _ => return fail("only macOS build versions are supported"),
                    }
                }
                0x24 => {
                    minimum = Some(r.u32(at + 8)?);
                }
                0xb | 0x2e | 0x29 => {} // dysymtab, optimization hints, data-in-code (checked below)
                _ => return fail(format!("unsupported object load command {cmd:#x}")),
            }
            if cmd == 0x29 && r.u32(at + 12)? != 0 {
                return fail("LC_DATA_IN_CODE requires the system linker");
            }
            at += size;
        }
        if at != end {
            return fail("load command size mismatch");
        }
        if catalyst && minimum.is_none() {
            return fail("only macOS build versions are supported");
        }
        let minimum = minimum.unwrap_or(11 << 16);
        let (so, count, st, sl) = symtab.ok_or("missing LC_SYMTAB")?;
        r.bytes(so, count.checked_mul(16).ok_or("symbol overflow")?)?;
        let strings = Reader(r.bytes(st, sl)?);
        let mut symbols = Vec::with_capacity(count);
        for i in 0..count {
            let s = so + i * 16;
            let strx = r.u32(s)? as usize;
            if strx >= sl {
                return fail("invalid string index");
            }
            let kind = r.bytes(s + 4, 1)?[0];
            let section = r.bytes(s + 5, 1)?[0] as usize;
            let desc = u16::from_le_bytes(r.bytes(s + 6, 2)?.try_into().unwrap());
            symbol_shape(kind, section, desc)?;
            let value = r.u64(s + 8)?;
            let name = strings.name(strx)?;
            if kind & 0xe == 0xe {
                let sec = sections
                    .get(section.wrapping_sub(1))
                    .ok_or("symbol has invalid section")?;
                if value < sec.address || value - sec.address > sec.size as u64 {
                    return fail("symbol outside its section");
                }
            }
            symbols.push(Symbol {
                name: Cow::Borrowed(name),
                kind,
                section,
                desc,
                value,
            });
        }
        let debug_bytes =
            (retain_debug && sections.iter().any(|s| s.segment == "__DWARF")).then_some(bytes);
        Ok(Self {
            name: name.into(),
            sections,
            symbols: symbols.into(),
            minimum,
            debug_bytes,
            unwind: Vec::new(),
            subsections: r.u32(24)? & 0x2000 != 0,
        })
    }
}

pub(crate) enum ArchiveMember<'a> {
    Parsed(Object<'a>),
    Lazy {
        name: String,
        bytes: &'a [u8],
        retain_debug: bool,
    },
}

impl<'a> ArchiveMember<'a> {
    pub(crate) fn parse(&mut self) -> Result<&Object<'a>> {
        if let Self::Lazy {
            name,
            bytes,
            retain_debug,
        } = self
        {
            let object = Object::read(name, bytes, *retain_debug, ObjectRead::Packed)
                .map_err(|e| format!("{name}: {e}"))?;
            *self = Self::Parsed(object);
        }
        match self {
            Self::Parsed(object) => Ok(object),
            Self::Lazy { .. } => unreachable!(),
        }
    }

    pub(crate) fn into_object(self) -> Object<'a> {
        match self {
            Self::Parsed(object) => object,
            Self::Lazy { .. } => panic!("unparsed archive member selected"),
        }
    }
}

pub(crate) struct Archive<'a> {
    pub members: Vec<ArchiveMember<'a>>,
    /// Parsed `__.SYMDEF*` symbol table mapping each indexed symbol name to its
    /// local member index in `members`. `None` when absent or malformed (in
    /// which case every member has already been eagerly parsed).
    pub index: Option<Vec<(&'a str, usize)>>,
}

/// Parse a BSD/Mach-O `__.SYMDEF` / `__.SYMDEF SORTED` (32-bit) or
/// `__.SYMDEF_64` / `__.SYMDEF_64 SORTED` (64-bit) ranlib symbol table.
/// Returns `None` if malformed so callers can fall back to a full member scan.
fn parse_symdef<'a>(
    body: &'a [u8],
    is_64: bool,
    offsets: &crate::fx::Map<u64, usize>,
) -> Option<Vec<(&'a str, usize)>> {
    let r = Reader(body);
    let (ranlib_bytes, entries_start, entry_size, strtab_len_off, strtab_bytes, strtab_start) =
        if is_64 {
            let ranlib_bytes = usize::try_from(r.u64(0).ok()?).ok()?;
            if !ranlib_bytes.is_multiple_of(16) {
                return None;
            }
            let strtab_len_off = 8usize.checked_add(ranlib_bytes)?;
            let strtab_bytes = usize::try_from(r.u64(strtab_len_off).ok()?).ok()?;
            let strtab_start = strtab_len_off.checked_add(8)?;
            (
                ranlib_bytes,
                8,
                16,
                strtab_len_off,
                strtab_bytes,
                strtab_start,
            )
        } else {
            let ranlib_bytes = r.u32(0).ok()? as usize;
            if !ranlib_bytes.is_multiple_of(8) {
                return None;
            }
            let strtab_len_off = 4usize.checked_add(ranlib_bytes)?;
            let strtab_bytes = r.u32(strtab_len_off).ok()? as usize;
            let strtab_start = strtab_len_off.checked_add(4)?;
            (
                ranlib_bytes,
                4,
                8,
                strtab_len_off,
                strtab_bytes,
                strtab_start,
            )
        };
    let _ = strtab_len_off;
    let strtab_end = strtab_start.checked_add(strtab_bytes)?;
    let strtab = Reader(body.get(strtab_start..strtab_end)?);
    let count = ranlib_bytes / entry_size;
    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let entry_at = entries_start + i * entry_size;
        let (strx, off) = if is_64 {
            (
                usize::try_from(r.u64(entry_at).ok()?).ok()?,
                r.u64(entry_at + 8).ok()?,
            )
        } else {
            (
                r.u32(entry_at).ok()? as usize,
                u64::from(r.u32(entry_at + 4).ok()?),
            )
        };
        if strx >= strtab_bytes {
            return None;
        }
        let symbol = strtab.name(strx).ok()?;
        let &member = offsets.get(&off)?;
        entries.push((symbol, member));
    }
    Some(entries)
}

/// Parse a GNU/SysV `/` (32-bit big-endian) or `/SYM64/` (64-bit big-endian)
/// archive symbol table. Returns `None` if malformed so callers fall back to a
/// full member scan.
fn parse_sysv_symtab<'a>(
    body: &'a [u8],
    is_64: bool,
    offsets: &crate::fx::Map<u64, usize>,
) -> Option<Vec<(&'a str, usize)>> {
    let word_size = if is_64 { 8 } else { 4 };
    if body.len() < word_size {
        return None;
    }
    let count = if is_64 {
        usize::try_from(u64::from_be_bytes(body[..8].try_into().ok()?)).ok()?
    } else {
        u32::from_be_bytes(body[..4].try_into().ok()?) as usize
    };
    let table_bytes = count.checked_mul(word_size)?;
    let names_start = word_size.checked_add(table_bytes)?;
    if names_start > body.len() {
        return None;
    }
    let mut name_pos = names_start;
    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let off_at = word_size + i * word_size;
        let off = if is_64 {
            u64::from_be_bytes(body[off_at..off_at + 8].try_into().ok()?)
        } else {
            u64::from(u32::from_be_bytes(
                body[off_at..off_at + 4].try_into().ok()?,
            ))
        };
        let &member = offsets.get(&off)?;
        let nul = body[name_pos..].iter().position(|&b| b == 0)?;
        let symbol = std::str::from_utf8(&body[name_pos..name_pos + nul]).ok()?;
        name_pos += nul + 1;
        entries.push((symbol, member));
    }
    Some(entries)
}

fn gnu_extended_name(table: &[u8], offset: usize) -> Result<String> {
    let rest = table.get(offset..).ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidInput,
            "GNU ar extended name offset out of range",
        )
    })?;
    let end = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
    let mut slice = &rest[..end];
    if let Some(stripped) = slice.strip_suffix(b"/") {
        slice = stripped;
    }
    if slice.is_empty() || slice.contains(&0) {
        return fail_kind(ErrorKind::InvalidInput, "invalid GNU ar extended name");
    }
    std::str::from_utf8(slice)
        .map(str::to_owned)
        .map_err(|_| Error::new(ErrorKind::InvalidInput, "non-UTF8 GNU ar extended name"))
}

enum ArchiveIndex<'a> {
    Bsd { is_64: bool, body: &'a [u8] },
    Sysv { is_64: bool, body: &'a [u8] },
}

/// Read a BSD or GNU/SysV ar archive. Supports BSD `#1/<len>` and GNU `//` +
/// `/<offset>` extended member names. When a valid `__.SYMDEF*`, `/`, or
/// `/SYM64/` symbol table is present, members stay lazy until demanded by
/// extraction; otherwise every member is eagerly validated in input order.
pub(crate) fn archive<'a>(name: &str, bytes: &'a [u8], retain_debug: bool) -> Result<Archive<'a>> {
    let r = Reader(bytes);
    if r.bytes(0, 8)? != b"!<arch>\n" {
        return fail_kind(ErrorKind::InvalidInput, "expected ar archive");
    }
    let mut at = 8;
    let mut first_member = true;
    let mut index: Option<ArchiveIndex<'a>> = None;
    let mut gnu_names: Option<&'a [u8]> = None;
    let mut raw_members: Vec<(u64, String, &'a [u8])> = Vec::new();
    while at < bytes.len() {
        let header = r.bytes(at, 60)?;
        if &header[58..] != b"`\n" {
            return fail_kind(
                ErrorKind::InvalidInput,
                format!("{name}: invalid archive header"),
            );
        }
        let raw = std::str::from_utf8(&header[..16])
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "invalid archive name"))?
            .trim();
        let size: usize = std::str::from_utf8(&header[48..58])
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "invalid ar size"))?
            .trim()
            .parse()
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "invalid ar size"))?;
        let data = r.bytes(at + 60, size)?;
        if raw == "//" {
            gnu_names = Some(data);
        } else if matches!(raw, "/" | "/SYM64/" | "/SYM64") {
            if first_member {
                index = Some(ArchiveIndex::Sysv {
                    is_64: raw != "/",
                    body: data,
                });
            }
        } else {
            let (member, body) = if let Some(len) = raw.strip_prefix("#1/") {
                let len: usize = len.parse().map_err(|_| {
                    Error::new(ErrorKind::InvalidInput, "invalid BSD ar name length")
                })?;
                if len > data.len() {
                    return fail_kind(ErrorKind::InvalidInput, "truncated ar extended name");
                }
                (Reader(data).string(0, len)?, &data[len..])
            } else if let Some(off) = raw.strip_prefix('/') {
                let off: usize = off.parse().map_err(|_| {
                    Error::new(ErrorKind::InvalidInput, "invalid GNU ar name offset")
                })?;
                let table = gnu_names.ok_or_else(|| {
                    Error::new(
                        ErrorKind::InvalidInput,
                        "GNU ar extended name without string table",
                    )
                })?;
                (gnu_extended_name(table, off)?, data)
            } else {
                (raw.trim_end_matches('/').into(), data)
            };
            if first_member
                && matches!(
                    member.as_str(),
                    "__.SYMDEF" | "__.SYMDEF SORTED" | "__.SYMDEF_64" | "__.SYMDEF_64 SORTED"
                )
            {
                index = Some(ArchiveIndex::Bsd {
                    is_64: member.starts_with("__.SYMDEF_64"),
                    body,
                });
            } else if !member.starts_with("__.SYMDEF") && !member.is_empty() {
                raw_members.push((at as u64, format!("{name}({member})"), body));
            }
        }
        first_member = false;
        at = (at + 60 + size + 1) & !1;
    }
    if let Some(index) = index {
        let mut offsets = crate::fx::Map::default();
        offsets.reserve(raw_members.len());
        for (i, &(offset, _, _)) in raw_members.iter().enumerate() {
            offsets.insert(offset, i);
        }
        let entries = match index {
            ArchiveIndex::Bsd { is_64, body } => parse_symdef(body, is_64, &offsets),
            ArchiveIndex::Sysv { is_64, body } => parse_sysv_symtab(body, is_64, &offsets),
        };
        if let Some(entries) = entries {
            let members = raw_members
                .into_iter()
                .map(|(_, member_name, body)| ArchiveMember::Lazy {
                    name: member_name,
                    bytes: body,
                    retain_debug,
                })
                .collect();
            return Ok(Archive {
                members,
                index: Some(entries),
            });
        }
    }
    let mut members = Vec::with_capacity(raw_members.len());
    for (_, member_name, body) in raw_members {
        let object = Object::read(&member_name, body, retain_debug, ObjectRead::Packed)
            .map_err(|e| e.with_context(&member_name))?;
        members.push(ArchiveMember::Parsed(object));
    }
    Ok(Archive {
        members,
        index: None,
    })
}

fn supported_section_type(kind: u32) -> bool {
    matches!(
        kind,
        0 | 1 | 2 | 3 | 4 | 5 | 9 | 0xb | 0xe | 0x11 | 0x12 | 0x13
    )
}

fn symbol_shape(kind: u8, section: usize, desc: u16) -> std::result::Result<(), &'static str> {
    let ty = kind & 0xe;
    if kind & 0xe0 != 0 || !matches!(ty, 0 | 2 | 0xe) {
        return Err("STABS/indirect symbols are unsupported");
    }
    if ty != 0 && desc & 0x100 != 0 {
        return Err("resolver symbols require the system linker");
    }
    if desc & 0x80 != 0 && ty != 0 && (ty != 0xe || kind & 1 == 0) {
        return Err(
            "weak definitions require external section symbols; local/absolute weak definitions are unsupported",
        );
    }
    if ty != 0xe && section != 0 {
        return Err("undefined/absolute symbol has a section ordinal");
    }
    if ty == 0 && kind & 1 == 0 {
        return Err("non-external undefined symbol");
    }
    Ok(())
}

/// Owned/cache inputs receive the same structural checks as decoded Mach-O.
fn validate_object(object: &Object<'_>) -> Result<()> {
    for section in &object.sections {
        let kind = section.flags & 255;
        let zero = zero_fill(section.flags);
        if section.alignment > 16
            || section.size > 512 * 1024 * 1024
            || section.address.checked_add(section.size as u64).is_none()
            || !supported_section_type(kind)
            || (if zero {
                !section.data.is_empty()
            } else {
                section.data.len() != section.size
            })
            || section.name.is_empty()
            || section.segment.is_empty()
            || section.name.contains('\0')
            || section.segment.contains('\0')
        {
            return fail("invalid owned section");
        }
        let mut previous_end = 0usize;
        for r in &section.relocs {
            if (r.operation == Operation::Difference
                && (r.aux as usize >= object.symbols.len()
                    || r.kind != 0
                    || !matches!(r.width as usize, 4 | 8)))
                || (r.operation == Operation::PagePair
                    && (!matches!(r.kind, 3 | 5 | 8)
                        || r.aux as usize + 4 > section.size
                        || r.offset.checked_add(4) != Some(r.aux)))
                || zero
                || !matches!(r.width as usize, 1 | 2 | 4 | 8)
                || (r.offset as usize)
                    .checked_add(r.width as usize)
                    .is_none_or(|end| end > section.size)
                || r.kind > 10
                || (r.kind != 10
                    && if r.external {
                        (r.symbol as usize) >= object.symbols.len()
                    } else {
                        (r.symbol as usize) == 0 || (r.symbol as usize) > object.sections.len()
                    })
                || (r.kind == 10 && (r.symbol as usize) > 0xffffff)
            {
                return fail("invalid owned relocation");
            }
            if r.operation != Operation::Foreign {
                if (r.offset as usize) < previous_end {
                    return fail("native fixups must be ordered and nonoverlapping");
                }
                previous_end = if r.operation == Operation::PagePair {
                    r.aux as usize + 4
                } else {
                    r.offset as usize + r.width as usize
                };
            }
        }
    }
    for s in object.symbols.iter() {
        let kind = s.kind & 0xe;
        if s.name.contains('\0') || symbol_shape(s.kind, s.section, s.desc).is_err() {
            return fail("invalid owned symbol");
        }
        if kind == 0xe {
            let section = object
                .sections
                .get(s.section.wrapping_sub(1))
                .ok_or("invalid owned symbol section")?;
            if s.value < section.address || s.value - section.address > section.size as u64 {
                return fail("owned symbol outside its section");
            }
        }
    }
    Ok(())
}

struct NativeMap {
    atoms: usize,
    symbols: usize,
}
fn native_symbols(
    atoms: &[keel_object::Atom],
    named: impl ExactSizeIterator<Item = keel_object::Symbol>,
) -> Result<(Vec<Symbol<'static>>, NativeMap)> {
    use keel_object::Definition;
    for a in atoms {
        a.section
            .checked_add(1)
            .ok_or("invalid native atom section")?;
    }
    let count = named.len();
    let mut symbols = Vec::with_capacity(count + atoms.len());
    for s in named {
        let defined = matches!(s.definition, Definition::Atom(_));
        if s.name.is_empty()
            || s.name.contains('\0')
            || (s.weak_definition && !defined)
            || (s.weak_reference && !matches!(s.definition, Definition::Undefined))
            || (s.weak_can_be_hidden && !s.weak_definition)
            || matches!(s.definition,Definition::Common{size,alignment} if size==0 || alignment>15)
        {
            return fail("invalid native linkage symbol");
        }
        let (kind, section, value, alignment) = match s.definition {
            Definition::Undefined => (1, 0, 0, 0),
            Definition::Common { size, alignment } => (1, 0, size, alignment),
            Definition::Atom(id) => {
                let a = atoms.get(id).ok_or("invalid native symbol atom")?;
                (0xf, a.section as usize + 1, a.offset as u64, 0)
            }
        };
        symbols.push(Symbol {
            name: s.name.into(),
            kind: kind | if s.private { 0x10 } else { 0 },
            section,
            value,
            desc: (u16::from(alignment) << 8)
                | if s.no_dead_strip { 0x20 } else { 0 }
                | if s.weak_definition { 0x80 } else { 0 }
                | if s.weak_reference || s.weak_can_be_hidden {
                    0x40
                } else {
                    0
                },
        });
    }
    for a in atoms {
        symbols.push(Symbol {
            name: Cow::Borrowed(""),
            kind: 0xe,
            section: a.section as usize + 1,
            value: a.offset as u64,
            desc: if a.boundary { 0 } else { 0x200 } | if a.no_dead_strip { 0x20 } else { 0 },
        });
    }
    Ok((
        symbols,
        NativeMap {
            atoms: atoms.len(),
            symbols: count,
        },
    ))
}

fn native_relocs(
    fixups: impl Iterator<Item = keel_object::Fixup>,
    map: &NativeMap,
) -> Result<Vec<Reloc>> {
    fixups.map(|f| native_fixup(f, map)).collect()
}

fn native_fixup(f: keel_object::Fixup, map: &NativeMap) -> Result<Reloc> {
    use Operation::{Difference, PagePair, Single};
    use keel_object::FixupKind as K;
    let index = |t| map.index(t);
    let (kind, operation, aux) = match f.kind {
        K::Pointer64 => (0, Single, 0),
        K::Branch26 => (2, Single, 0),
        K::Page21 => (3, Single, 0),
        K::PageOff12 => (4, Single, 0),
        K::GotPage21 => (5, Single, 0),
        K::GotPageOff12 => (6, Single, 0),
        K::PointerToGot => (7, Single, 0),
        K::TlvpPage21 => (8, Single, 0),
        K::TlvpPageOff12 => (9, Single, 0),
        K::Difference32 { minus } | K::Difference64 { minus } => (
            0,
            Difference,
            u32::try_from(index(minus)?).map_err(|_| "native target exceeds 32 bits")?,
        ),
        K::PagePair { low_offset } => (3, PagePair, low_offset),
        K::GotPagePair { low_offset } => (5, PagePair, low_offset),
        K::TlvpPagePair { low_offset } => (8, PagePair, low_offset),
    };
    Ok(Reloc {
        offset: f.offset,
        symbol: u32::try_from(index(f.target)?).map_err(|_| "native target exceeds 32 bits")?,
        external: true,
        pc: matches!(kind, 2 | 3 | 5 | 7 | 8),
        width: f.kind.width() as u8,
        kind,
        operation,
        addend: f.addend,
        aux,
    })
}

fn native_unwind(u: keel_object::Unwind, map: &NativeMap) -> Result<NativeUnwind> {
    Ok(NativeUnwind {
        owner: map
            .index(keel_object::Target::Atom(u.owner))
            .map_err(|_| "invalid native unwind owner")?,
        length: u.length,
        encoding: u.encoding,
        personality: u.personality.map(|t| map.index(t)).transpose()?,
        lsda: u.lsda.map(|t| map.index(t)).transpose()?,
    })
}
impl NativeMap {
    fn index(&self, t: keel_object::Target) -> Result<usize> {
        match t {
            keel_object::Target::Atom(id) if (id as usize) < self.atoms => {
                Ok(self.symbols + id as usize)
            }
            keel_object::Target::Atom(_) => fail("invalid native atom target"),
            keel_object::Target::Symbol(id) if (id as usize) < self.symbols => Ok(id as usize),
            _ => fail("invalid native symbol target"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relocation_offsets_follow_atom_boundaries_across_dead_runs() {
        let mut section = Section {
            atoms: (0..4)
                .map(|i| Atom {
                    start: i * 8,
                    end: i * 8 + 8,
                    live: i == 0 || i == 3,
                    folded: false,
                    offset: 64 - i * 8,
                })
                .collect(),
            ..Section::default()
        };
        for offsets in [[31, 24, 16, 15, 8, 7, 0], [0, 24, 16, 8, 7, 31, 15]] {
            section.descending_relocations = offsets[0] == 31;
            let mut locate = section.relocation_offsets();
            for offset in offsets {
                assert_eq!(locate(offset), section.place(offset).ok());
            }
        }
    }

    #[test]
    fn a_folded_atom_places_labels_but_no_bytes() {
        let atom = |start, live, folded, offset| Atom {
            start,
            end: start + 8,
            live,
            folded,
            offset,
        };
        let section = Section {
            atoms: vec![
                atom(0, true, false, 32),
                atom(8, false, true, 96),
                atom(16, false, false, 0),
            ],
            ..Section::default()
        };
        assert_eq!(section.placed_offset(4), Some(36));
        assert_eq!(section.placed_offset(12), Some(100));
        assert_eq!(section.placed_offset(16), None);
        assert!(section.placed_at(8) && !section.live_at(8));
        assert!(!section.placed_at(16));
        // Fixups in a folded atom are not written.
        let mut locate = section.relocation_offsets();
        assert_eq!([4, 12, 20].map(&mut locate), [Some(36), None, None]);
    }

    #[test]
    fn catalyst_build_version_requires_a_macos_version() {
        let read = |platforms: &[u32]| {
            // A thin MH_OBJECT with LC_BUILD_VERSION commands and an empty LC_SYMTAB.
            let count = platforms.len() as u32 + 1;
            let mut words = vec![0xfeedfacf, 0x100000c, 0, 1, count, count * 24, 0, 0];
            for &platform in platforms {
                let minimum = if platform == 1 { 13 } else { 18 };
                words.extend([0x32, 24, platform, minimum << 16, 0, 0]);
            }
            words.extend([2, 24, 0, 0, 0, 0]);
            let bytes: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
            Object::parse("version.o", &bytes, false).map(|o| o.minimum)
        };
        for platforms in [[1, 6], [6, 1]] {
            assert_eq!(read(&platforms).unwrap(), 13 << 16);
        }
        assert!(read(&[6]).is_err());
        assert!(read(&[1, 2]).is_err());
    }

    fn ar_member(name: &str, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(60 + body.len() + 1);
        let header = format!(
            "{name:<16}0           0     0     100644  {:<10}`\n",
            body.len()
        );
        assert_eq!(header.len(), 60);
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(body);
        if out.len() % 2 == 1 {
            out.push(b'\n');
        }
        out
    }

    #[test]
    fn gnu_archive_supports_extended_names_and_sysv_symbol_tables() {
        let helper =
            keel_asm::assemble_object(".text\n.globl _helper\n_helper:\nmov w0, #42\nret\n")
                .unwrap();
        let main =
            keel_asm::assemble_object(".text\n.globl _main\n_main:\nbl _helper\nret\n").unwrap();
        let long_a = "very_long_helper_object_name.o";
        let long_b = "another_unused_corrupt_member_name.o";
        let strtab = format!("{long_a}/\n{long_b}/\n");
        let off_b = long_a.len() + 2;

        // 1. Unindexed GNU archive with `//` extended names and `/offset` member.
        let mut unindexed = b"!<arch>\n".to_vec();
        unindexed.extend_from_slice(&ar_member("//", strtab.as_bytes()));
        unindexed.extend_from_slice(&ar_member("/0", &helper));
        let parsed = archive("libgnu.a", &unindexed, false).unwrap();
        assert!(parsed.index.is_none());
        assert_eq!(parsed.members.len(), 1);
        let obj = parsed.members.into_iter().next().unwrap().into_object();
        assert_eq!(obj.name, format!("libgnu.a({long_a})"));

        // 2. Indexed GNU/SysV archive (`/` 32-bit and `/SYM64/` 64-bit) with
        //    `//` extended names: unreferenced corrupt member stays lazy and
        //    linking succeeds!
        for is_64 in [false, true] {
            let sym_name = if is_64 { "/SYM64/" } else { "/" };
            let strtab_member = ar_member("//", strtab.as_bytes());
            let word = if is_64 { 8 } else { 4 };
            let symtab_body_len = word + word + "_helper\0".len();
            let symtab_member_len = (60 + symtab_body_len + 1) & !1;
            let helper_offset = (8 + symtab_member_len + strtab_member.len()) as u64;

            let mut symtab = Vec::new();
            if is_64 {
                symtab.extend_from_slice(&1u64.to_be_bytes());
                symtab.extend_from_slice(&helper_offset.to_be_bytes());
            } else {
                symtab.extend_from_slice(&1u32.to_be_bytes());
                symtab.extend_from_slice(&(helper_offset as u32).to_be_bytes());
            }
            symtab.extend_from_slice(b"_helper\0");

            let mut ar = b"!<arch>\n".to_vec();
            ar.extend_from_slice(&ar_member(sym_name, &symtab));
            ar.extend_from_slice(&strtab_member);
            assert_eq!(ar.len() as u64, helper_offset);
            ar.extend_from_slice(&ar_member("/0", &helper));
            ar.extend_from_slice(&ar_member(&format!("/{off_b}"), b"not a valid mach-o"));

            let parsed = archive("libgnu.a", &ar, false).unwrap();
            assert_eq!(parsed.index, Some(vec![("_helper", 0)]));
            assert_eq!(parsed.members.len(), 2);

            // End-to-end Mach-O link extracts only `_helper` and ignores the corrupt member.
            let exe = crate::link(
                &[
                    crate::Input {
                        name: "main.o",
                        bytes: &main,
                    },
                    crate::Input {
                        name: "libgnu.a",
                        bytes: &ar,
                    },
                ],
                crate::Options {
                    dylibs: vec![crate::Dylib {
                        install_name: "/usr/lib/libSystem.B.dylib".into(),
                        exports: Default::default(),
                        weak_exports: Default::default(),
                    }],
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(!exe.bytes.is_empty());
        }

        // 3. Invalid `/offset` without `//` table or out-of-range offset fails with InvalidInput.
        let mut missing_table = b"!<arch>\n".to_vec();
        missing_table.extend_from_slice(&ar_member("/0", &helper));
        let err = archive("bad.a", &missing_table, false).err().unwrap();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);

        let mut oob = b"!<arch>\n".to_vec();
        oob.extend_from_slice(&ar_member("//", b"short.o/\n"));
        oob.extend_from_slice(&ar_member("/999", &helper));
        let err = archive("bad.a", &oob, false).err().unwrap();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }
}
