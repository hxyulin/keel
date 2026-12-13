//! Direct ELF64 little-endian relocatable object writer (`ET_REL`).
//!
//! Serializes the ELF64 header, `SHT_GROUP` COMDAT sections, user sections,
//! `SHT_RELA` relocation tables, `.symtab`, optional `.symtab_shndx`,
//! `.strtab`, `.shstrtab`, `.llvm_addrsig`, and the section header table
//! directly in one pass without intermediate object-builder copies or
//! post-serialization binary patching.

use super::{Section, SymId, metadata};
use crate::Error;
use crate::fxhash::{FxHashMap, FxHashSet};
use object::elf;

const ELF64_EHDR_SIZE: usize = 64;
const ELF64_SHDR_SIZE: usize = 64;
const ELF64_SYM_SIZE: usize = 24;
const ELF64_RELA_SIZE: usize = 24;

pub(super) enum SymbolSection {
    Undefined,
    Absolute,
    Common,
    Section(usize),
    Group(usize),
}

pub(super) type CollectedSymbols<'a> = (Vec<OutputSymbol<'a>>, Vec<(SymId, usize)>);

pub(super) struct OutputSymbol<'a> {
    pub sym_id: SymId,
    pub name: &'a str,
    pub value: u64,
    pub size: u64,
    pub st_info: u8,
    pub st_other: u8,
    pub section: SymbolSection,
}

pub(super) enum RelocSymbol {
    Symbol(SymId),
    Section(usize),
}

pub(super) struct OutputReloc {
    pub offset: u64,
    pub target: RelocSymbol,
    pub r_type: u32,
    pub addend: i64,
}

pub(super) struct OutputGroup {
    pub signature: SymId,
    pub members: Vec<usize>,
}

struct ElfStringTable {
    bytes: Vec<u8>,
    index: FxHashMap<Vec<u8>, u32>,
}

impl ElfStringTable {
    fn new() -> Self {
        Self {
            bytes: vec![0],
            index: FxHashMap::default(),
        }
    }

    fn add(&mut self, name: &[u8]) -> Result<u32, Error> {
        if name.is_empty() {
            return Ok(0);
        }
        if let Some(&offset) = self.index.get(name) {
            return Ok(offset);
        }
        let offset = u32::try_from(self.bytes.len())
            .map_err(|_| Error::new(0, "ELF string table exceeds 32-bit offset limit"))?;
        self.bytes.extend_from_slice(name);
        self.bytes.push(0);
        self.index.insert(name.to_vec(), offset);
        Ok(offset)
    }
}

#[derive(Default)]
struct Shdr {
    sh_name: u32,
    sh_type: u32,
    sh_flags: u64,
    sh_addr: u64,
    sh_offset: u64,
    sh_size: u64,
    sh_link: u32,
    sh_info: u32,
    sh_addralign: u64,
    sh_entsize: u64,
}

impl Shdr {
    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.sh_name.to_le_bytes());
        out.extend_from_slice(&self.sh_type.to_le_bytes());
        out.extend_from_slice(&self.sh_flags.to_le_bytes());
        out.extend_from_slice(&self.sh_addr.to_le_bytes());
        out.extend_from_slice(&self.sh_offset.to_le_bytes());
        out.extend_from_slice(&self.sh_size.to_le_bytes());
        out.extend_from_slice(&self.sh_link.to_le_bytes());
        out.extend_from_slice(&self.sh_info.to_le_bytes());
        out.extend_from_slice(&self.sh_addralign.to_le_bytes());
        out.extend_from_slice(&self.sh_entsize.to_le_bytes());
    }
}

fn pad_to(out: &mut Vec<u8>, align: u64) -> Result<(), Error> {
    let align = usize::try_from(align.max(1))
        .map_err(|_| Error::new(0, "ELF section alignment overflow"))?;
    debug_assert!(align.is_power_of_two());
    let rem = out.len() & (align - 1);
    if rem != 0 {
        out.resize(out.len() + (align - rem), 0);
    }
    Ok(())
}

fn encode_shndx(shndx: u32) -> (u16, u32) {
    if shndx >= u32::from(elf::SHN_LORESERVE) {
        (elf::SHN_XINDEX, shndx)
    } else {
        (shndx as u16, 0)
    }
}

struct RawSym {
    st_name: u32,
    st_info: u8,
    st_other: u8,
    st_shndx: u16,
    shndx_ext: u32,
    st_value: u64,
    st_size: u64,
}

impl RawSym {
    fn write(self, out: &mut Vec<u8>, xindex: Option<&mut Vec<u32>>) {
        out.extend_from_slice(&self.st_name.to_le_bytes());
        out.push(self.st_info);
        out.push(self.st_other);
        out.extend_from_slice(&self.st_shndx.to_le_bytes());
        out.extend_from_slice(&self.st_value.to_le_bytes());
        out.extend_from_slice(&self.st_size.to_le_bytes());
        if let Some(table) = xindex {
            table.push(self.shndx_ext);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn write(
    is_aarch64: bool,
    source_files: &[Vec<u8>],
    sections: &[Section],
    groups: &[OutputGroup],
    symbols: &[OutputSymbol<'_>],
    section_symbol_aliases: &[(SymId, usize)],
    relocs: &[Vec<OutputReloc>],
    sym_table_len: usize,
    addrsig_syms: Option<&[SymId]>,
) -> Result<Vec<u8>, Error> {
    // 1. Identify which user sections require an STT_SECTION symbol.
    let mut need_section_sym = vec![false; sections.len()];
    for &(_, sec) in section_symbol_aliases {
        need_section_sym[sec] = true;
    }
    for sec_relocs in relocs {
        for r in sec_relocs {
            if let RelocSymbol::Section(sec) = r.target {
                need_section_sym[sec] = true;
            }
        }
    }

    // 2. Assign final ELF section header indices:
    //    0: null, 1..=G: SHT_GROUP, user sections (+ .rela.*), .symtab,
    //    [.symtab_shndx], .strtab, .shstrtab.
    let mut next_shndx = 1u32;
    let mut group_shndx = Vec::with_capacity(groups.len());
    for _ in groups {
        group_shndx.push(next_shndx);
        next_shndx = next_shndx
            .checked_add(1)
            .ok_or_else(|| Error::new(0, "ELF section count overflow"))?;
    }
    let mut user_shndx = Vec::with_capacity(sections.len());
    let mut rela_shndx = Vec::with_capacity(sections.len());
    for sec_relocs in relocs {
        user_shndx.push(next_shndx);
        next_shndx = next_shndx
            .checked_add(1)
            .ok_or_else(|| Error::new(0, "ELF section count overflow"))?;
        if sec_relocs.is_empty() {
            rela_shndx.push(None);
        } else {
            rela_shndx.push(Some(next_shndx));
            next_shndx = next_shndx
                .checked_add(1)
                .ok_or_else(|| Error::new(0, "ELF section count overflow"))?;
        }
    }
    let symtab_shndx = next_shndx;
    next_shndx = next_shndx
        .checked_add(1)
        .ok_or_else(|| Error::new(0, "ELF section count overflow"))?;

    let needs_symtab_shndx = need_section_sym
        .iter()
        .enumerate()
        .any(|(i, &needed)| needed && user_shndx[i] >= u32::from(elf::SHN_LORESERVE))
        || symbols.iter().any(|s| match s.section {
            SymbolSection::Section(i) => user_shndx[i] >= u32::from(elf::SHN_LORESERVE),
            SymbolSection::Group(g) => group_shndx[g] >= u32::from(elf::SHN_LORESERVE),
            SymbolSection::Undefined | SymbolSection::Absolute | SymbolSection::Common => false,
        });
    let symtab_shndx_sec = if needs_symtab_shndx {
        let idx = next_shndx;
        next_shndx = next_shndx
            .checked_add(1)
            .ok_or_else(|| Error::new(0, "ELF section count overflow"))?;
        Some(idx)
    } else {
        None
    };
    let strtab_shndx = next_shndx;
    next_shndx = next_shndx
        .checked_add(1)
        .ok_or_else(|| Error::new(0, "ELF section count overflow"))?;
    let shstrtab_shndx = next_shndx;
    let total_sections = next_shndx
        .checked_add(1)
        .ok_or_else(|| Error::new(0, "ELF section count overflow"))?;

    // 3. Build .symtab (all STB_LOCAL first, then global/weak) and .strtab.
    let section_sym_count = need_section_sym.iter().filter(|&&b| b).count();
    let total_syms = 1 + source_files.len() + section_sym_count + symbols.len();
    let mut symtab = Vec::with_capacity(total_syms * ELF64_SYM_SIZE);
    let mut symtab_xindex = needs_symtab_shndx.then(|| Vec::with_capacity(total_syms));
    let mut strtab = ElfStringTable::new();
    let mut sym_to_elf = vec![None; sym_table_len];
    let mut sec_to_elf_sym = vec![0u32; sections.len()];
    let mut cur_sym_idx = 0u32;

    // Index 0: null symbol.
    RawSym {
        st_name: 0,
        st_info: 0,
        st_other: 0,
        st_shndx: 0,
        shndx_ext: 0,
        st_value: 0,
        st_size: 0,
    }
    .write(&mut symtab, symtab_xindex.as_mut());
    cur_sym_idx += 1;

    // File symbols (local).
    for file in source_files {
        let st_name = strtab.add(file)?;
        RawSym {
            st_name,
            st_info: (elf::STB_LOCAL << 4) | elf::STT_FILE,
            st_other: elf::STV_DEFAULT,
            st_shndx: elf::SHN_ABS,
            shndx_ext: 0,
            st_value: 0,
            st_size: 0,
        }
        .write(&mut symtab, symtab_xindex.as_mut());
        cur_sym_idx += 1;
    }

    // Section symbols (local).
    for (i, &needed) in need_section_sym.iter().enumerate() {
        if !needed {
            continue;
        }
        let (shndx, ext) = encode_shndx(user_shndx[i]);
        RawSym {
            st_name: 0,
            st_info: (elf::STB_LOCAL << 4) | elf::STT_SECTION,
            st_other: elf::STV_DEFAULT,
            st_shndx: shndx,
            shndx_ext: ext,
            st_value: 0,
            st_size: 0,
        }
        .write(&mut symtab, symtab_xindex.as_mut());
        sec_to_elf_sym[i] = cur_sym_idx;
        cur_sym_idx += 1;
    }

    let emit_user_sym = |sym: &OutputSymbol<'_>,
                         symtab: &mut Vec<u8>,
                         symtab_xindex: &mut Option<Vec<u32>>,
                         strtab: &mut ElfStringTable,
                         sym_to_elf: &mut [Option<u32>],
                         cur_sym_idx: &mut u32|
     -> Result<(), Error> {
        let st_name = strtab.add(sym.name.as_bytes())?;
        let (shndx, ext) = match sym.section {
            SymbolSection::Undefined => (elf::SHN_UNDEF, 0),
            SymbolSection::Absolute => (elf::SHN_ABS, 0),
            SymbolSection::Common => (elf::SHN_COMMON, 0),
            SymbolSection::Section(i) => encode_shndx(user_shndx[i]),
            SymbolSection::Group(g) => encode_shndx(group_shndx[g]),
        };
        RawSym {
            st_name,
            st_info: sym.st_info,
            st_other: sym.st_other,
            st_shndx: shndx,
            shndx_ext: ext,
            st_value: sym.value,
            st_size: sym.size,
        }
        .write(symtab, symtab_xindex.as_mut());
        sym_to_elf[sym.sym_id as usize] = Some(*cur_sym_idx);
        *cur_sym_idx = cur_sym_idx
            .checked_add(1)
            .ok_or_else(|| Error::new(0, "ELF symbol count overflow"))?;
        Ok(())
    };

    // User STB_LOCAL symbols first.
    for sym in symbols {
        if (sym.st_info >> 4) == elf::STB_LOCAL {
            emit_user_sym(
                sym,
                &mut symtab,
                &mut symtab_xindex,
                &mut strtab,
                &mut sym_to_elf,
                &mut cur_sym_idx,
            )?;
        }
    }
    let first_non_local = cur_sym_idx;

    // User STB_GLOBAL / STB_WEAK symbols second.
    for sym in symbols {
        if (sym.st_info >> 4) != elf::STB_LOCAL {
            emit_user_sym(
                sym,
                &mut symtab,
                &mut symtab_xindex,
                &mut strtab,
                &mut sym_to_elf,
                &mut cur_sym_idx,
            )?;
        }
    }

    // Section-symbol aliases map directly to their STT_SECTION symbol.
    for &(sym_id, sec_i) in section_symbol_aliases {
        sym_to_elf[sym_id as usize] = Some(sec_to_elf_sym[sec_i]);
    }

    // 4. Populate .llvm_addrsig directly using final .symtab indices.
    let addrsig_section = if let Some(ids) = addrsig_syms {
        let index = sections
            .iter()
            .position(|s| s.name == ".llvm_addrsig")
            .ok_or_else(|| Error::new(0, "missing address signature section"))?;
        let mut payload = Vec::new();
        let mut seen = FxHashSet::default();
        for &id in ids {
            if let Some(elf_idx) = sym_to_elf[id as usize]
                && seen.insert(elf_idx)
            {
                metadata::leb(&mut payload, i128::from(elf_idx), false)
                    .map_err(|e| Error::new(0, e))?;
            }
        }
        Some((index, payload))
    } else {
        None
    };

    // 5. Serialize payloads and build section headers.
    let data_bytes: usize = sections
        .iter()
        .filter(|s| !s.nobits)
        .map(|s| s.data.len())
        .sum();
    let rela_bytes: usize = relocs.iter().map(|r| r.len() * ELF64_RELA_SIZE).sum();
    let approx_size = ELF64_EHDR_SIZE
        + data_bytes
        + rela_bytes
        + symtab.len()
        + strtab.bytes.len()
        + (total_sections as usize) * (ELF64_SHDR_SIZE + 24);
    let mut out = Vec::with_capacity(approx_size);
    out.resize(ELF64_EHDR_SIZE, 0);

    let mut shstrtab = ElfStringTable::new();
    let mut shdrs = Vec::with_capacity(total_sections as usize);

    // Section header 0 (null; holds extended shnum / shstrndx when >= SHN_LORESERVE).
    let mut null_shdr = Shdr::default();
    if total_sections >= u32::from(elf::SHN_LORESERVE) {
        null_shdr.sh_size = u64::from(total_sections);
    }
    if shstrtab_shndx >= u32::from(elf::SHN_LORESERVE) {
        null_shdr.sh_link = shstrtab_shndx;
    }
    shdrs.push(null_shdr);

    // SHT_GROUP sections (precede their member sections per ELF gABI).
    for group in groups {
        pad_to(&mut out, 4)?;
        let offset = out.len() as u64;
        out.extend_from_slice(&elf::GRP_COMDAT.to_le_bytes());
        for &member in &group.members {
            out.extend_from_slice(&user_shndx[member].to_le_bytes());
            if let Some(r_shndx) = rela_shndx[member] {
                out.extend_from_slice(&r_shndx.to_le_bytes());
            }
        }
        let size = out.len() as u64 - offset;
        let sig_sym = sym_to_elf[group.signature as usize]
            .ok_or_else(|| Error::new(0, "missing COMDAT group signature symbol"))?;
        shdrs.push(Shdr {
            sh_name: shstrtab.add(b".group")?,
            sh_type: elf::SHT_GROUP,
            sh_flags: 0,
            sh_addr: 0,
            sh_offset: offset,
            sh_size: size,
            sh_link: symtab_shndx,
            sh_info: sig_sym,
            sh_addralign: 4,
            sh_entsize: 4,
        });
    }

    // User sections and their associated SHT_RELA sections.
    let mut rela_name_buf = Vec::new();
    for (i, s) in sections.iter().enumerate() {
        let align = s.align.max(1);
        let addrsig_data = addrsig_section
            .as_ref()
            .filter(|(idx, _)| *idx == i)
            .map(|(_, data)| data.as_slice());
        let data = addrsig_data.unwrap_or(&s.data);
        let (sh_offset, sh_size) = if s.nobits {
            (out.len() as u64, s.size)
        } else {
            pad_to(&mut out, align)?;
            let offset = out.len() as u64;
            out.extend_from_slice(data);
            (offset, data.len() as u64)
        };
        let sh_link = if addrsig_data.is_some() {
            symtab_shndx
        } else {
            0
        };
        shdrs.push(Shdr {
            sh_name: shstrtab.add(s.name.as_bytes())?,
            sh_type: s.section_type,
            sh_flags: s.flags,
            sh_addr: 0,
            sh_offset,
            sh_size,
            sh_link,
            sh_info: 0,
            sh_addralign: align,
            sh_entsize: s.entry_size,
        });

        let sec_relocs = &relocs[i];
        if !sec_relocs.is_empty() {
            pad_to(&mut out, 8)?;
            let r_offset = out.len() as u64;
            for r in sec_relocs {
                let sym_idx = match r.target {
                    RelocSymbol::Symbol(id) => sym_to_elf[id as usize]
                        .ok_or_else(|| Error::new(0, "missing relocation target symbol"))?,
                    RelocSymbol::Section(sec) => sec_to_elf_sym[sec],
                };
                let r_info = (u64::from(sym_idx) << 32) | u64::from(r.r_type);
                out.extend_from_slice(&r.offset.to_le_bytes());
                out.extend_from_slice(&r_info.to_le_bytes());
                out.extend_from_slice(&r.addend.to_le_bytes());
            }
            let r_size = out.len() as u64 - r_offset;
            rela_name_buf.clear();
            rela_name_buf.extend_from_slice(b".rela");
            rela_name_buf.extend_from_slice(s.name.as_bytes());
            let r_flags = u64::from(elf::SHF_INFO_LINK)
                | if s.group.is_some() {
                    u64::from(elf::SHF_GROUP)
                } else {
                    0
                };
            shdrs.push(Shdr {
                sh_name: shstrtab.add(&rela_name_buf)?,
                sh_type: elf::SHT_RELA,
                sh_flags: r_flags,
                sh_addr: 0,
                sh_offset: r_offset,
                sh_size: r_size,
                sh_link: symtab_shndx,
                sh_info: user_shndx[i],
                sh_addralign: 8,
                sh_entsize: ELF64_RELA_SIZE as u64,
            });
        }
    }

    // .symtab
    pad_to(&mut out, 8)?;
    let symtab_offset = out.len() as u64;
    out.extend_from_slice(&symtab);
    shdrs.push(Shdr {
        sh_name: shstrtab.add(b".symtab")?,
        sh_type: elf::SHT_SYMTAB,
        sh_flags: 0,
        sh_addr: 0,
        sh_offset: symtab_offset,
        sh_size: symtab.len() as u64,
        sh_link: strtab_shndx,
        sh_info: first_non_local,
        sh_addralign: 8,
        sh_entsize: ELF64_SYM_SIZE as u64,
    });

    // Optional .symtab_shndx
    if let (Some(_), Some(table)) = (symtab_shndx_sec, symtab_xindex) {
        pad_to(&mut out, 4)?;
        let xindex_offset = out.len() as u64;
        for entry in &table {
            out.extend_from_slice(&entry.to_le_bytes());
        }
        shdrs.push(Shdr {
            sh_name: shstrtab.add(b".symtab_shndx")?,
            sh_type: elf::SHT_SYMTAB_SHNDX,
            sh_flags: 0,
            sh_addr: 0,
            sh_offset: xindex_offset,
            sh_size: (table.len() * 4) as u64,
            sh_link: symtab_shndx,
            sh_info: 0,
            sh_addralign: 4,
            sh_entsize: 4,
        });
    }

    // .strtab
    let strtab_offset = out.len() as u64;
    out.extend_from_slice(&strtab.bytes);
    shdrs.push(Shdr {
        sh_name: shstrtab.add(b".strtab")?,
        sh_type: elf::SHT_STRTAB,
        sh_flags: 0,
        sh_addr: 0,
        sh_offset: strtab_offset,
        sh_size: strtab.bytes.len() as u64,
        sh_link: 0,
        sh_info: 0,
        sh_addralign: 1,
        sh_entsize: 0,
    });

    // .shstrtab
    let shstrtab_name = shstrtab.add(b".shstrtab")?;
    let shstrtab_offset = out.len() as u64;
    out.extend_from_slice(&shstrtab.bytes);
    shdrs.push(Shdr {
        sh_name: shstrtab_name,
        sh_type: elf::SHT_STRTAB,
        sh_flags: 0,
        sh_addr: 0,
        sh_offset: shstrtab_offset,
        sh_size: shstrtab.bytes.len() as u64,
        sh_link: 0,
        sh_info: 0,
        sh_addralign: 1,
        sh_entsize: 0,
    });

    debug_assert_eq!(shdrs.len(), total_sections as usize);

    // 6. Write section header table.
    pad_to(&mut out, 8)?;
    let e_shoff = out.len() as u64;
    for shdr in &shdrs {
        shdr.write(&mut out);
    }

    // 7. Fill ELF64 file header at bytes 0..64.
    // GNU retain is OS-specific; GNU ld recognizes it with ELFOSABI_GNU.
    let osabi = if sections.iter().any(|s| s.flags & 0x20_0000 != 0) {
        elf::ELFOSABI_GNU
    } else {
        elf::ELFOSABI_NONE
    };
    let e_machine = if is_aarch64 {
        elf::EM_AARCH64
    } else {
        elf::EM_X86_64
    };
    let e_shnum = if total_sections >= u32::from(elf::SHN_LORESERVE) {
        0u16
    } else {
        total_sections as u16
    };
    let e_shstrndx = if shstrtab_shndx >= u32::from(elf::SHN_LORESERVE) {
        elf::SHN_XINDEX
    } else {
        shstrtab_shndx as u16
    };

    let mut ehdr = [0u8; ELF64_EHDR_SIZE];
    ehdr[0..4].copy_from_slice(&elf::ELFMAG);
    ehdr[4] = elf::ELFCLASS64;
    ehdr[5] = elf::ELFDATA2LSB;
    ehdr[6] = elf::EV_CURRENT;
    ehdr[7] = osabi;
    ehdr[16..18].copy_from_slice(&elf::ET_REL.to_le_bytes());
    ehdr[18..20].copy_from_slice(&e_machine.to_le_bytes());
    ehdr[20..24].copy_from_slice(&u32::from(elf::EV_CURRENT).to_le_bytes());
    // e_entry (24..32) = 0, e_phoff (32..40) = 0
    ehdr[40..48].copy_from_slice(&e_shoff.to_le_bytes());
    // e_flags (48..52) = 0
    ehdr[52..54].copy_from_slice(&(ELF64_EHDR_SIZE as u16).to_le_bytes());
    // e_phentsize (54..56) = 0, e_phnum (56..58) = 0
    ehdr[58..60].copy_from_slice(&(ELF64_SHDR_SIZE as u16).to_le_bytes());
    ehdr[60..62].copy_from_slice(&e_shnum.to_le_bytes());
    ehdr[62..64].copy_from_slice(&e_shstrndx.to_le_bytes());
    out[..ELF64_EHDR_SIZE].copy_from_slice(&ehdr);

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_shndx_uses_xindex_at_shn_loreserve_boundary() {
        assert_eq!(encode_shndx(0), (0, 0));
        assert_eq!(encode_shndx(0xfeff), (0xfeff, 0));
        assert_eq!(encode_shndx(0xff00), (elf::SHN_XINDEX, 0xff00));
        assert_eq!(encode_shndx(0x1_0005), (elf::SHN_XINDEX, 0x1_0005));
    }
}
