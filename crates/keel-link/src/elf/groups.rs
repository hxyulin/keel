//! ELF group selection, shared by archive demand and the image reader.
//! Signatures name groups independently of symbol binding or resolution.
use crate::Result;
use object::read::elf::{ElfFile64, ElfSymbol64, SectionHeader, Sym};
use object::{Endianness, Object, ObjectSection, ObjectSymbol, RelocationTarget, SymbolSection};
use std::collections::{BTreeMap, BTreeSet};

type File<'a> = ElfFile64<'a, object::Endianness>;
#[derive(Default)]
pub(super) struct Plan {
    pub membership: BTreeMap<usize, usize>,
    pub discarded: BTreeSet<usize>,
    pub signatures: BTreeSet<String>,
    signature_symbols: BTreeSet<usize>,
    /// GAS and Clang may define a signature in its SHT_GROUP section. These
    /// sections are linker metadata, never providers of program symbols.
    metadata: BTreeSet<usize>,
    pub frames: BTreeMap<usize, super::unwind::Filtered>,
    /// Symbols referenced by retained allocated sections, and by any allocated
    /// section. Empty when [`Plan::dead_symbol`] cannot depend on them.
    pub live: Marks,
    pub referenced: Marks,
}
/// A set of symbol indices, one flag per symbol table entry. Relocations may
/// name indices past the table; only real symbols are ever queried, so those
/// marks are dropped.
#[derive(Default)]
pub(super) struct Marks(Vec<bool>);
impl Marks {
    fn new(symbols: usize) -> Self {
        Self(vec![false; symbols])
    }
    fn insert(&mut self, index: usize) {
        if let Some(mark) = self.0.get_mut(index) {
            *mark = true;
        }
    }
    pub fn contains(&self, index: &usize) -> bool {
        self.0.get(*index).copied().unwrap_or(false)
    }
}
/// The names of an object's symbols. Checking the encoding of the whole table
/// once costs less than checking each name.
#[derive(Clone, Copy)]
pub(super) struct Strings<'a>(Option<&'a str>);
impl<'a> Strings<'a> {
    fn new(file: &File<'a>) -> Self {
        let table = file.section_by_index(file.elf_symbol_table().string_section());
        let bytes = table.ok().and_then(|table| table.data().ok());
        Self(bytes.and_then(|bytes| std::str::from_utf8(bytes).ok()))
    }
    pub fn name(&self, symbol: &ElfSymbol64<'a, '_, Endianness>) -> Result<&'a str> {
        let bytes = symbol.name_bytes().map_err(|e| e.to_string())?;
        let start = symbol.elf_symbol().st_name(symbol.endian()) as usize;
        let checked = self
            .0
            .and_then(|table| table.get(start..start + bytes.len()));
        match checked {
            Some(name) => Ok(name),
            None => symbol.name().map_err(|e| e.to_string().into()),
        }
    }
}
/// Immutable input metadata. Selection never reserves signatures here.
pub(super) struct Metadata<'a> {
    file: File<'a>,
    strings: Strings<'a>,
    membership: BTreeMap<usize, usize>,
    groups: Vec<Group<'a>>,
    signature_symbols: BTreeSet<usize>,
    metadata: BTreeSet<usize>,
    pub symbols: Vec<Symbol<'a>>,
}
struct Group<'a> {
    name: &'a str,
    members: Vec<usize>,
}
pub(super) struct Symbol<'a> {
    pub index: usize,
    pub section: SymbolSection,
    pub name: Result<Option<&'a str>>,
    pub global: bool,
    pub weak: bool,
    pub common: bool,
}
impl<'a> Metadata<'a> {
    pub fn new(bytes: &'a [u8]) -> Result<Self> {
        let file = File::parse(bytes).map_err(|e| match super::input::lto_input(bytes) {
            Some(message) => message.to_owned(),
            None => e.to_string(),
        })?;
        Self::from_file(file)
    }

    pub fn from_file(file: File<'a>) -> Result<Self> {
        let mut signature_symbols = BTreeSet::new();
        let mut metadata = BTreeSet::new();
        let mut groups = Vec::new();
        let mut membership = BTreeMap::new();
        for section in file.sections() {
            let raw = section.elf_section_header();
            if raw.sh_type(file.endian()) != object::elf::SHT_GROUP {
                continue;
            }
            metadata.insert(section.index().0);
            let malformed = || format!("malformed ELF group section {}", section.index().0);
            let data = section.data().map_err(|e| e.to_string())?;
            if raw.sh_flags(file.endian()) != 0
                || raw.sh_entsize(file.endian()) != 4
                || section.align() != 4
                || data.len() < 8
                || data.len() % 4 != 0
                || raw.sh_link(file.endian()) as usize != file.elf_symbol_table().section().0
            {
                return Err(malformed().into());
            }
            let flags = u32::from_le_bytes(data[..4].try_into().unwrap());
            // Without the flag, the members only live and die together.
            let comdat = flags == object::elf::GRP_COMDAT;
            if !comdat && flags != 0 {
                return Err(
                    format!("unsupported ELF group flags {flags:#x}: expected GRP_COMDAT").into(),
                );
            }
            let index = raw.sh_info(file.endian()) as usize;
            if index == 0 {
                return Err(malformed().into());
            }
            signature_symbols.insert(index);
            let signature = file
                .symbol_by_index(object::SymbolIndex(index))
                .map_err(|_| malformed())?;
            let mut name = signature.name().map_err(|e| e.to_string())?;
            // GNU as also uses unnamed STT_SECTION signatures: their section
            // names are the signature (GNU ld and LLD convention).
            if name.is_empty() && signature.kind() == object::SymbolKind::Section {
                let SymbolSection::Section(i) = signature.section() else {
                    return Err(malformed().into());
                };
                name = file
                    .section_by_index(i)
                    .map_err(|_| malformed())?
                    .name()
                    .map_err(|e| e.to_string())?;
            }
            if name.is_empty() {
                return Err("empty ELF COMDAT signature is unsupported".into());
            }
            let mut members = Vec::new();
            for word in data[4..].as_chunks::<4>().0 {
                let member = u32::from_le_bytes(*word) as usize;
                let member_section = file
                    .section_by_index(object::SectionIndex(member))
                    .map_err(|_| malformed())?;
                // Even discarded payloads must have valid file bounds.
                let member_data = member_section.data().map_err(|e| e.to_string())?;
                let header = member_section.elf_section_header();
                if member <= section.index().0
                    || header.sh_flags(file.endian()) & u64::from(object::elf::SHF_GROUP) == 0
                    || membership.insert(member, section.index().0).is_some()
                {
                    return Err(malformed().into());
                }
                match header.sh_type(file.endian()) {
                    object::elf::SHT_PROGBITS
                    | object::elf::SHT_NOBITS
                    | object::elf::SHT_INIT_ARRAY
                    | object::elf::SHT_FINI_ARRAY
                    | object::elf::SHT_PREINIT_ARRAY
                    | object::elf::SHT_X86_64_UNWIND => {}
                    object::elf::SHT_RELA => {
                        if header.sh_entsize(file.endian()) != 24
                            || !member_data.len().is_multiple_of(24)
                        {
                            return Err("malformed ELF group relocation table".into());
                        }
                    }
                    kind => {
                        return Err(format!("unsupported ELF group member type {kind:#x}").into());
                    }
                }
                // Special metadata has additional whole-object contracts. Do
                // not let selection silently weaken any of those contracts.
                let name = member_section.name().map_err(|e| e.to_string())?;
                if name == ".sframe" || name.starts_with(".note") {
                    return Err(format!("ELF group member {name} is unsupported").into());
                }
                members.push(member);
            }
            if comdat {
                groups.push(Group { name, members });
            }
        }
        for section in file.sections() {
            let raw = section.elf_section_header();
            let group = membership.get(&section.index().0);
            if raw.sh_flags(file.endian()) & u64::from(object::elf::SHF_GROUP) != 0
                && group.is_none()
            {
                return Err(format!("orphan SHF_GROUP section {}", section.index().0).into());
            }
            if matches!(
                raw.sh_type(file.endian()),
                object::elf::SHT_REL | object::elf::SHT_RELA
            ) {
                let target = raw.sh_info(file.endian()) as usize;
                // RELA tables must accompany their target atomically, including
                // tables that have incorrectly omitted SHF_GROUP.
                if group != membership.get(&target) {
                    return Err(
                        "ELF group relocation table and target must belong to the same group"
                            .into(),
                    );
                }
            }
        }
        let strings = Strings::new(&file);
        let mut symbols = Vec::with_capacity(file.elf_symbol_table().len());
        for symbol in file.symbols() {
            let global = symbol.is_global();
            let weak = symbol.is_weak();
            symbols.push(Symbol {
                index: symbol.index().0,
                section: symbol.section(),
                // Local symbol names do not participate in archive demand.
                name: if global || weak {
                    strings.name(&symbol).map(Some)
                } else {
                    Ok(None)
                },
                global,
                weak,
                common: symbol.is_common(),
            });
        }
        Ok(Self {
            file,
            strings,
            membership,
            groups,
            signature_symbols,
            metadata,
            symbols,
        })
    }

    pub fn into_file(self) -> (File<'a>, Strings<'a>) {
        (self.file, self.strings)
    }

    /// The names of the COMDAT groups.
    pub fn signatures(&self) -> impl Iterator<Item = &'a str> + Clone {
        self.groups.iter().map(|group| group.name)
    }

    pub fn conflicts(&self, selected: &BTreeSet<String>) -> Vec<bool> {
        self.groups
            .iter()
            .map(|group| selected.contains(group.name))
            .collect()
    }

    pub fn selection_matches(&self, conflicts: &[bool], selected: &BTreeSet<String>) -> bool {
        self.groups
            .iter()
            .zip(conflicts)
            .all(|(group, &discard)| selected.contains(group.name) == discard)
    }

    pub fn select(&self, conflicts: &[bool]) -> Result<Plan> {
        let mut plan = Plan {
            membership: self.membership.clone(),
            signature_symbols: self.signature_symbols.clone(),
            metadata: self.metadata.clone(),
            ..Plan::default()
        };
        for (group, &conflict) in self.groups.iter().zip(conflicts) {
            let keep = !conflict && plan.signatures.insert(group.name.to_owned());
            if !keep {
                plan.discarded.extend(group.members.iter().copied());
            }
        }
        if !plan.discarded.is_empty() {
            for section in self.file.sections() {
                let index = section.index().0;
                if !self.read_only(&section)
                    || plan.discarded.contains(&index)
                    || section.name().map_err(|e| e.to_string())? != ".eh_frame"
                {
                    continue;
                }
                if let Some(filtered) =
                    super::unwind::filter(&section, &self.file, &plan.discarded)?
                {
                    plan.frames.insert(index, filtered);
                }
            }
        }
        if !plan.discarded.is_empty() || self.symbols.iter().any(|s| self.depends_on_use(s)) {
            self.mark(&mut plan)?;
        }
        // Filtered unwind offsets must not silently retarget references.
        for symbol in &self.symbols {
            if matches!(symbol.section, SymbolSection::Section(i) if plan.frames.contains_key(&i.0))
            {
                if symbol.global || symbol.weak {
                    return Err("global symbol in COMDAT-filtered .eh_frame is unsupported".into());
                }
                if plan.live.contains(&symbol.index) {
                    return Err("reference into COMDAT-filtered .eh_frame is unsupported".into());
                }
            }
        }
        Ok(plan)
    }

    /// Whether a symbol names a group without a program definition here, so
    /// that only its uses tell if the object needs it.
    fn depends_on_use(&self, symbol: &Symbol<'_>) -> bool {
        match symbol.section {
            SymbolSection::Undefined => self.signature_symbols.contains(&symbol.index),
            SymbolSection::Section(i) => self.metadata.contains(&i.0),
            _ => false,
        }
    }

    /// Whether a section's flags fit `.eh_frame` and `.sframe`, the only names
    /// that matter here. Most sections fail this cheaper test.
    fn read_only(&self, section: &object::read::elf::ElfSection64<'_, '_, Endianness>) -> bool {
        let flags = section.elf_section_header().sh_flags(self.file.endian());
        let kinds = object::elf::SHF_ALLOC | object::elf::SHF_WRITE | object::elf::SHF_EXECINSTR;
        flags & u64::from(kinds) == u64::from(object::elf::SHF_ALLOC)
    }

    /// Record which symbols the allocated sections refer to.
    fn mark(&self, plan: &mut Plan) -> Result<()> {
        let symbols = self.symbols.last().map_or(0, |s| s.index + 1);
        plan.live = Marks::new(symbols);
        plan.referenced = Marks::new(symbols);
        for section in self.file.sections() {
            let index = section.index().0;
            if section.elf_section_header().sh_flags(self.file.endian())
                & u64::from(object::elf::SHF_ALLOC)
                == 0
            {
                continue;
            }
            let retained = !plan.discarded.contains(&index);
            let sframe = retained
                && self.read_only(&section)
                && section.name().map_err(|e| e.to_string())? == ".sframe";
            let mut visit = |offset: u64, symbol: object::SymbolIndex| -> Result<()> {
                if sframe {
                    let target = self.file.symbol_by_index(symbol);
                    let target = target.map_err(|e| e.to_string())?.section();
                    if matches!(target, SymbolSection::Section(i) if plan.discarded.contains(&i.0))
                    {
                        return Err(
                            ".sframe: references discarded COMDAT code; COMDAT filtering is unsupported"
                                .into(),
                        );
                    }
                }
                plan.referenced.insert(symbol.0);
                if retained && plan.offset(index, offset).is_some() {
                    plan.live.insert(symbol.0);
                }
                Ok(())
            };
            // One well-formed table is the rule. The generic iterator covers
            // the rest, which parsing rejects if the object is selected.
            if let Ok(table @ [_, ..]) = section.elf_linked_rela() {
                let endian = self.file.endian();
                for r in table {
                    let symbol = r.r_sym(endian, false);
                    if r.r_type(endian, false) != 0 && symbol != 0 {
                        visit(r.r_offset.get(endian), object::SymbolIndex(symbol as usize))?;
                    }
                }
                continue;
            }
            for (offset, relocation) in section.relocations() {
                if !matches!(
                    relocation.flags(),
                    object::RelocationFlags::Elf { r_type: 0 }
                ) && let RelocationTarget::Symbol(symbol) = relocation.target()
                {
                    visit(offset, symbol)?;
                }
            }
        }
        Ok(())
    }
}
impl Plan {
    pub fn offset(&self, section: usize, offset: u64) -> Option<u64> {
        self.frames
            .get(&section)
            .map_or(Some(offset), |f| f.offset(offset))
    }
    pub fn dead_symbol(&self, index: usize, section: SymbolSection) -> bool {
        match section {
            SymbolSection::Undefined => {
                (self.signature_symbols.contains(&index) || self.referenced.contains(&index))
                    && !self.live.contains(&index)
            }
            SymbolSection::Section(i) => {
                self.discarded.contains(&i.0) || self.metadata.contains(&i.0)
            }
            _ => false,
        }
    }
}
