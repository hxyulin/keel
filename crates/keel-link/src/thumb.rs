//! Bare-metal Thumb-2 static linker for little-endian Arm ELF32 objects.

use std::collections::{BTreeMap, BTreeSet};

use object::read::elf::{ElfFile32, SectionHeader};
use object::write::elf as out;
use object::{Endianness, LittleEndian as Le, elf};

/// Address of the writable Thumb load segment.
pub const RAM_BASE: u32 = 0x2000_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Area {
    Text,
    Data,
    Bss,
}

impl Area {
    fn name(self) -> &'static [u8] {
        match self {
            Self::Text => b".text",
            Self::Data => b".data",
            Self::Bss => b".bss",
        }
    }

    fn flags(self) -> u32 {
        match self {
            Self::Text => elf::SHF_ALLOC | elf::SHF_EXECINSTR,
            Self::Data | Self::Bss => elf::SHF_ALLOC | elf::SHF_WRITE,
        }
    }

    fn ty(self) -> u32 {
        match self {
            Self::Text | Self::Data => elf::SHT_PROGBITS,
            Self::Bss => elf::SHT_NOBITS,
        }
    }
}

// Section-relative until all input files have contributed their data. The BSS
// address depends on the *final* size of .data and the largest BSS alignment.
#[derive(Default)]
struct Output {
    bytes: Vec<u8>,
    size: u32,
    align: u32,
    address: u32,
}

#[derive(Clone, Copy)]
struct Part {
    area: Area,
    offset: u32,
    size: u32,
}

#[derive(Clone, Copy)]
struct Definition {
    area: Area,
    offset: u32,
    kind: u8,
}

struct Symbol<'a> {
    name: &'a str,
    def: Definition,
    size: u32,
    info: u8,
    other: u8,
}

#[derive(Clone, Copy)]
enum Target<'a> {
    Defined(Definition),
    External(&'a str),
}

#[derive(Default)]
struct Image<'a> {
    sections: [Output; 3],
    symbols: Vec<Symbol<'a>>,
    globals: BTreeMap<&'a str, Definition>,
    imports: BTreeSet<(&'a str, u8)>,
    fixups: BTreeMap<(Area, u32), (u32, Target<'a>)>,
}

/// Link little-endian EABI5 objects in input order into an ELF32 executable.
///
/// Thumb code starts at `base`. Initialized data starts at [`RAM_BASE`] and
/// BSS follows it in the same writable segment. The entry names a global Thumb function.
///
/// # Errors
///
/// Returns a diagnostic for unsupported or malformed objects, invalid placement,
/// duplicate or missing definitions, or calls that cannot reach their targets.
pub fn link(objects: &[&[u8]], entry: &str, base: u32) -> Result<Vec<u8>, String> {
    let mut image = Image::default();
    for (i, object) in objects.iter().enumerate() {
        image
            .append(object)
            .map_err(|e| format!("object {}: {e}", i + 1))?;
    }
    let start = image
        .globals
        .get(entry)
        .filter(|def| def.kind == elf::STT_FUNC)
        .ok_or_else(|| format!("undefined Thumb entry function `{entry}`"))?;
    for &(name, kind) in &image.imports {
        let def = image
            .globals
            .get(name)
            .ok_or_else(|| format!("undefined Thumb symbol `{name}`"))?;
        if kind != elf::STT_NOTYPE && kind != def.kind {
            return Err(format!("incompatible type for Thumb symbol `{name}`"));
        }
    }
    let [text, data, bss] = &mut image.sections;
    if !base.is_multiple_of(text.align) {
        return Err(format!("unaligned Thumb text base {base:#x}"));
    }
    text.address = base;
    data.address = RAM_BASE;
    let text_end = base
        .checked_add(text.size)
        .ok_or("text end exceeds ELF32")?;
    let data_end = RAM_BASE
        .checked_add(data.size)
        .ok_or("data end exceeds ELF32")?;
    bss.address = data_end
        .checked_next_multiple_of(bss.align.max(1))
        .ok_or("BSS address exceeds ELF32")?;
    let ram_end = if bss.size == 0 {
        data_end
    } else {
        bss.address
            .checked_add(bss.size)
            .ok_or("BSS end exceeds ELF32")?
    };
    if ram_end > RAM_BASE && text_end > RAM_BASE && base < ram_end {
        return Err("Thumb code and writable data overlap".into());
    }
    let entry = base + start.offset;
    image.relocate()?;
    write_image(image.sections, ram_end - RAM_BASE, entry, image.symbols)
}

impl<'a> Image<'a> {
    fn append(&mut self, bytes: &'a [u8]) -> Result<(), String> {
        let file = ElfFile32::<Le>::parse(bytes).map_err(|e| e.to_string())?;
        let header = file.elf_header();
        if header.e_type.get(Le) != elf::ET_REL
            || header.e_machine.get(Le) != elf::EM_ARM
            || header.e_flags.get(Le) != elf::EF_ARM_EABI_VER5
        {
            return Err("expected a little-endian Arm EABI5 relocatable object".into());
        }
        let sections = file.elf_section_table();
        let mut parts = BTreeMap::new();
        let mut starts = Vec::new();
        for (index, section) in sections.enumerate() {
            if section.sh_flags(Le) & elf::SHF_ALLOC == 0 {
                continue;
            }
            let name = sections
                .section_name(Le, section)
                .map_err(|e| e.to_string())?;
            let area = match name {
                b".text" => Area::Text,
                b".data" => Area::Data,
                b".bss" => Area::Bss,
                _ => {
                    return Err(format!(
                        "unsupported allocated section `{}`",
                        String::from_utf8_lossy(name)
                    ));
                }
            };
            if parts.values().any(|part: &Part| part.area == area)
                || section.sh_type(Le) != area.ty()
                || section.sh_flags(Le) != area.flags()
            {
                return Err(format!("duplicate or invalid {area:?} section"));
            }
            let align = section.sh_addralign(Le);
            if !align.is_power_of_two() || align > 65536 {
                return Err(format!("invalid {area:?} alignment {align}"));
            }
            let output = &mut self.sections[area as usize];
            let align = if area == Area::Text {
                align.max(2)
            } else {
                align
            };
            output.align = output.align.max(align);
            let offset = output
                .size
                .checked_next_multiple_of(align)
                .ok_or("section padding exceeds ELF32")?;
            let size = section.sh_size(Le);
            output.size = offset
                .checked_add(size)
                .ok_or("section size exceeds ELF32")?;
            if area != Area::Bss {
                let data = section.data(Le, bytes).map_err(|e| e.to_string())?;
                if area == Area::Text {
                    starts = instruction_starts(data)?;
                    while output.bytes.len() < offset as usize {
                        output.bytes.extend_from_slice(&[0x00, 0xbf]); // Thumb NOP.
                    }
                } else {
                    output.bytes.resize(offset as usize, 0);
                }
                output.bytes.extend_from_slice(data);
            }
            parts.insert(index.0, Part { area, offset, size });
        }
        let targets = self.read_symbols(&file, &parts, &starts)?;
        self.read_fixups(&file, &parts, &starts, &targets)
    }

    fn read_symbols(
        &mut self,
        file: &ElfFile32<'a, Le>,
        parts: &BTreeMap<usize, Part>,
        starts: &[bool],
    ) -> Result<Vec<Option<Target<'a>>>, String> {
        let symbols = file.elf_symbol_table();
        let mut targets = vec![None; symbols.len()];
        let mut thumb = starts.is_empty();
        for (symbol, target) in symbols.iter().zip(&mut targets).skip(1) {
            let bind = symbol.st_bind();
            let kind = symbol.st_type();
            let section = symbol.st_shndx.get(Le);
            let value = symbol.st_value.get(Le);
            if bind == elf::STB_LOCAL && kind == elf::STT_FILE {
                continue;
            }
            let part = parts.get(&usize::from(section));
            if bind == elf::STB_LOCAL && kind == elf::STT_SECTION {
                // Clang can reference a local datum as its section plus a byte addend.
                if let Some(part) = part {
                    if value != 0 {
                        return Err("invalid section symbol offset".into());
                    }
                    *target = Some(Target::Defined(Definition {
                        area: part.area,
                        offset: part.offset,
                        kind,
                    }));
                }
                continue;
            }
            let bytes = symbols.symbol_name(Le, symbol).map_err(|e| e.to_string())?;
            let name = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
            if name.is_empty()
                || !matches!(bind, elf::STB_LOCAL | elf::STB_GLOBAL)
                || !matches!(kind, elf::STT_NOTYPE | elf::STT_FUNC | elf::STT_OBJECT)
            {
                return Err(format!("unsupported symbol `{name}`"));
            }
            if section == elf::SHN_UNDEF && bind == elf::STB_GLOBAL {
                if value != 0 {
                    return Err(format!("invalid undefined symbol `{name}`"));
                }
                self.imports.insert((name, kind));
                *target = Some(Target::External(name));
                continue;
            }
            let part = part.ok_or_else(|| format!("unsupported section for `{name}`"))?;
            let size = symbol.st_size.get(Le);
            let start = if kind == elf::STT_FUNC {
                value & !1
            } else {
                value
            };
            if start > part.size || size > part.size - start {
                return Err(format!("symbol `{name}` outside its section"));
            }
            let mut mapping = false;
            if kind == elf::STT_FUNC {
                if part.area != Area::Text || value & 1 == 0 || !is_start(starts, start) {
                    return Err(format!("invalid Thumb function `{name}`"));
                }
            } else if part.area == Area::Text {
                if bind == elf::STB_GLOBAL || kind == elf::STT_OBJECT {
                    return Err(format!("expected a Thumb function for `{name}`"));
                }
                match name.split('.').next() {
                    Some("$a" | "$d") => return Err("only Thumb code is supported".into()),
                    Some("$t") if is_start(starts, start) => {
                        thumb |= start == 0;
                        mapping = true;
                    }
                    Some("$t") => return Err("invalid Thumb mapping".into()),
                    _ => {}
                }
            }
            let def = Definition {
                area: part.area,
                offset: part.offset + value,
                kind,
            };
            if !mapping {
                *target = Some(Target::Defined(def));
            }
            if bind == elf::STB_GLOBAL && self.globals.insert(name, def).is_some() {
                return Err(format!("duplicate Thumb symbol `{name}`"));
            }
            self.symbols.push(Symbol {
                name,
                def,
                size,
                info: symbol.st_info,
                other: symbol.st_other,
            });
        }
        if !thumb {
            return Err("missing initial $t Thumb mapping".into());
        }
        Ok(targets)
    }

    fn read_fixups(
        &mut self,
        file: &ElfFile32<'a, Le>,
        parts: &BTreeMap<usize, Part>,
        starts: &[bool],
        targets: &[Option<Target<'a>>],
    ) -> Result<(), String> {
        const SHT_LLVM_ADDRSIG: u32 = 0x6fff_4c03;
        let sections = file.elf_section_table();
        let symtab = file.elf_symbol_table().section();
        for (i, section) in sections.enumerate() {
            // SectionHeader::rel silently skips other encodings such as Clang's
            // experimental CREL. A skipped call relocation leaves BL pointing at itself.
            match section.sh_type(Le) {
                elf::SHT_REL => {}
                elf::SHT_SYMTAB => {
                    if i != symtab || section.sh_entsize(Le) != size_of::<elf::Sym32<Le>>() as u32 {
                        return Err("invalid symbol table".into());
                    }
                    continue;
                }
                elf::SHT_NULL
                | elf::SHT_PROGBITS
                | elf::SHT_NOBITS
                | elf::SHT_STRTAB
                | elf::SHT_SYMTAB_SHNDX
                | elf::SHT_NOTE
                | elf::SHT_ARM_ATTRIBUTES
                | SHT_LLVM_ADDRSIG => continue,
                kind => {
                    return Err(format!(
                        "unsupported ELF section type {kind:#x}, expected ungrouped REL objects"
                    ));
                }
            }
            let (relocs, link) = section
                .rel(Le, file.data())
                .map_err(|e| e.to_string())?
                .ok_or("invalid relocation section")?;
            if link != symtab || section.sh_entsize(Le) != size_of::<elf::Rel32<Le>>() as u32 {
                return Err("invalid relocation section".into());
            }
            let part = parts
                .get(&section.info_link(Le).0)
                .ok_or("unsupported relocation section")?;
            for rel in relocs {
                let off = rel.r_offset.get(Le);
                let kind = rel.r_type(Le);
                let valid = match (part.area, kind) {
                    (Area::Data, elf::R_ARM_ABS32) => off <= part.size && part.size - off >= 4,
                    (
                        Area::Text,
                        elf::R_ARM_THM_PC22 | elf::R_ARM_THM_MOVW_ABS_NC | elf::R_ARM_THM_MOVT_ABS,
                    ) => {
                        is_start(starts, off) && starts.get((off / 2) as usize + 1) == Some(&false)
                    }
                    _ => false,
                };
                if !valid {
                    return Err(format!(
                        "invalid relocation {kind} at {:?}+{off:#x}",
                        part.area
                    ));
                }
                let target = targets
                    .get(rel.r_sym(Le) as usize)
                    .copied()
                    .flatten()
                    .ok_or("unsupported relocation target")?;
                let key = (part.area, part.offset + off);
                if self.fixups.insert(key, (kind, target)).is_some() {
                    return Err(format!("duplicate relocation at {:?}+{off:#x}", part.area));
                }
            }
        }
        Ok(())
    }

    fn relocate(&mut self) -> Result<(), String> {
        let mut previous = None;
        for (&(area, offset), &(kind, target)) in &self.fixups {
            if let Some((prior, end)) = previous
                && prior == area
                && offset < end
            {
                return Err("overlapping relocations".into());
            }
            previous = Some((area, offset + 4));
            let def = match target {
                Target::Defined(def) => def,
                Target::External(name) => *self
                    .globals
                    .get(name)
                    .ok_or_else(|| format!("undefined Thumb symbol `{name}`"))?,
            };
            let value = self.sections[def.area as usize].address + def.offset;
            let thumb = u32::from(def.kind == elf::STT_FUNC);
            let site = &mut self.sections[area as usize];
            let field: &mut [u8; 4] = site
                .bytes
                .get_mut(offset as usize..)
                .and_then(|bytes| bytes.first_chunk_mut())
                .ok_or("relocation extends beyond section")?;
            match kind {
                elf::R_ARM_ABS32 => {
                    // AAELF32, relocation codes. S excludes the Thumb state bit.
                    let address = (value & !thumb).wrapping_add(u32::from_le_bytes(*field)) | thumb;
                    *field = address.to_le_bytes();
                }
                elf::R_ARM_THM_PC22 => {
                    if thumb == 0 || *field != [0xff, 0xf7, 0xfe, 0xff] {
                        return Err(format!(
                            "expected BL to Thumb function with addend -4 at .text+{offset:#x}"
                        ));
                    }
                    let distance = i64::from(value & !1) - i64::from(site.address + offset) - 4;
                    *field = keel_util::thumb::encode_bl(distance).ok_or_else(|| {
                        format!("Thumb BL displacement {distance} is out of range or unaligned")
                    })?;
                }
                elf::R_ARM_THM_MOVW_ABS_NC | elf::R_ARM_THM_MOVT_ABS => {
                    relocate_mov(field, kind, value, thumb)?;
                }
                _ => return Err(format!("unsupported relocation {kind}")),
            }
        }
        Ok(())
    }
}

fn relocate_mov(field: &mut [u8; 4], kind: u32, value: u32, thumb: u32) -> Result<(), String> {
    let [a, b, c, d] = *field;
    let hi = u16::from_le_bytes([a, b]);
    let lo = u16::from_le_bytes([c, d]);
    let top = kind == elf::R_ARM_THM_MOVT_ABS;
    let opcode = if top { 0xf2c0 } else { 0xf240 };
    if hi & 0xfbf0 != opcode || lo & 0x8000 != 0 || matches!(lo >> 8 & 15, 13 | 15) {
        return Err("expected matching Thumb MOVW or MOVT relocation site".into());
    }
    // AAELF32, Addends and PC-bias compensation. Both MOVW and MOVT
    // carry a signed 16-bit addend in imm4:i:imm3:imm8.
    let literal = ((hi & 15) << 12) | ((hi & 0x400) << 1) | ((lo & 0x7000) >> 4) | (lo & 255);
    let address = (value & !thumb).wrapping_add_signed(i32::from(literal as i16));
    let imm = if top { address >> 16 } else { address | thumb } as u16;
    let hi = opcode | (imm >> 12) | ((imm & 0x800) >> 1);
    let lo = (lo & 0xf00) | ((imm & 0x700) << 4) | (imm & 255);
    field[..2].copy_from_slice(&hi.to_le_bytes());
    field[2..].copy_from_slice(&lo.to_le_bytes());
    Ok(())
}

fn is_start(starts: &[bool], offset: u32) -> bool {
    offset & 1 == 0 && starts.get((offset / 2) as usize) == Some(&true)
}

fn instruction_starts(data: &[u8]) -> Result<Vec<bool>, String> {
    let mut starts = vec![false; data.len() / 2];
    let mut offset = 0;
    while offset < data.len() {
        let Some(&high) = data.get(offset + 1) else {
            return Err("partial Thumb halfword".into());
        };
        starts[offset / 2] = true;
        offset += if high >= 0xe8 { 4 } else { 2 };
    }
    if offset != data.len() {
        return Err("truncated Thumb-2 instruction".into());
    }
    Ok(starts)
}

fn write_image(
    sections: [Output; 3],
    ram_size: u32,
    entry: u32,
    mut symbols: Vec<Symbol<'_>>,
) -> Result<Vec<u8>, String> {
    let [text, data, bss] = &sections;
    let ram_align = data.align.max(bss.align).max(1);
    let mut bytes = Vec::new();
    let mut writer = out::Writer::new(Endianness::Little, false, &mut bytes);
    writer.reserve_file_header();
    writer.reserve_program_headers(1 + u32::from(ram_size != 0));
    let text_offset = writer.reserve(text.bytes.len(), text.align as usize);
    let data_offset = writer.reserve(data.bytes.len(), ram_align as usize);
    let mut ids = [None; 3];
    let mut headers = Vec::new();
    for (area, offset) in [
        (Area::Text, text_offset),
        (Area::Data, data_offset),
        (Area::Bss, data_offset + (bss.address - RAM_BASE) as usize),
    ] {
        let section = &sections[area as usize];
        if section.align == 0 {
            continue;
        }
        ids[area as usize] = Some(writer.reserve_section_index());
        headers.push(out::SectionHeader {
            name: Some(writer.add_section_name(area.name())),
            sh_type: area.ty(),
            sh_flags: area.flags().into(),
            sh_addr: section.address.into(),
            sh_offset: offset as u64,
            sh_size: section.size.into(),
            sh_link: 0,
            sh_info: 0,
            sh_addralign: section.align.into(),
            sh_entsize: 0,
        });
    }
    writer.reserve_symtab_section_index();
    writer.reserve_strtab_section_index();
    writer.reserve_shstrtab_section_index();

    // ELF requires local symbols (including the null entry) before all globals.
    symbols.sort_by_key(|s| s.info >> 4);
    let locals = 1 + symbols.partition_point(|s| s.info >> 4 == elf::STB_LOCAL);
    let table: Vec<_> = symbols
        .iter()
        .map(|symbol| {
            let index = symbol.def.area as usize;
            writer.reserve_symbol_index(ids[index]);
            out::Sym {
                name: Some(writer.add_string(symbol.name.as_bytes())),
                section: ids[index],
                st_value: (sections[index].address + symbol.def.offset).into(),
                st_size: symbol.size.into(),
                st_info: symbol.info,
                st_other: symbol.other,
                st_shndx: 0,
            }
        })
        .collect();
    writer.reserve_symtab();
    writer.reserve_strtab();
    writer.reserve_shstrtab();
    writer.reserve_section_headers();
    if writer.reserved_len() > u32::MAX as usize {
        return Err("ELF32 file too large".into());
    }
    writer
        .write_file_header(&out::FileHeader {
            os_abi: elf::ELFOSABI_NONE,
            abi_version: 0,
            e_type: elf::ET_EXEC,
            e_machine: elf::EM_ARM,
            e_entry: entry.into(),
            e_flags: elf::EF_ARM_EABI_VER5,
        })
        .map_err(|e| e.to_string())?;
    writer.write_align_program_headers();
    writer.write_program_header(&out::ProgramHeader {
        p_type: elf::PT_LOAD,
        p_flags: elf::PF_R | elf::PF_X,
        p_offset: text_offset as u64,
        p_vaddr: text.address.into(),
        p_paddr: text.address.into(),
        p_filesz: text.size.into(),
        p_memsz: text.size.into(),
        p_align: text.align.into(),
    });
    if ram_size != 0 {
        writer.write_program_header(&out::ProgramHeader {
            p_type: elf::PT_LOAD,
            p_flags: elf::PF_R | elf::PF_W,
            p_offset: data_offset as u64,
            p_vaddr: RAM_BASE.into(),
            p_paddr: RAM_BASE.into(),
            p_filesz: data.size.into(),
            p_memsz: ram_size.into(),
            p_align: ram_align.into(),
        });
    }
    writer.write_align(text.align as usize);
    writer.write(&text.bytes);
    writer.write_align(ram_align as usize);
    writer.write(&data.bytes);
    writer.write_null_symbol();
    for symbol in table {
        writer.write_symbol(&symbol);
    }
    writer.write_strtab();
    writer.write_shstrtab();
    writer.write_null_section_header();
    for header in headers {
        writer.write_section_header(&header);
    }
    writer.write_symtab_section_header(locals as u32);
    writer.write_strtab_section_header();
    writer.write_shstrtab_section_header();
    Ok(bytes)
}
