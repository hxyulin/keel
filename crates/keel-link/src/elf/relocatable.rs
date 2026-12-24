//! ELF64 partial linking. Contributions keep their identities until final layout.
//!
//! Unlike executable linking, undefined symbols, common storage and relocations
//! remain in the output. No instruction or address relocation is applied here.
use super::{
    Executable, LIMIT, Machine, SymbolPart, definition_rank, input, merge_visibility, os_abi, shdr,
    symbol_and_section_tables, symbol_record, write_file_header,
};
use crate::{Input, Result};
use object::read::elf::{FileHeader, SectionHeader};
use object::{Object, ObjectSection, ObjectSymbol, SymbolFlags, SymbolSection};
use std::collections::{BTreeMap, BTreeSet};

/// Clang's list of address-significant symbols. Its symbol indexes do not
/// survive a merge.
const SHT_LLVM_ADDRSIG: u32 = 0x6fff4c03;

struct Section {
    name: Vec<u8>,
    kind: u32,
    flags: u64,
    alignment: u64,
    size: u64,
    data: Vec<u8>,
    link: u32,
    info: u32,
    entsize: u64,
}
struct Symbol {
    name: Vec<u8>,
    info: u8,
    other: u8,
    section: u16,
    value: u64,
    size: u64,
}
impl Symbol {
    fn rank(&self) -> u8 {
        if self.section == 0 {
            0
        } else {
            definition_rank(self.info >> 4 == 2, self.section == object::elf::SHN_COMMON)
        }
    }
}
fn aligned(value: u64, alignment: u64) -> Result<u64> {
    if !alignment.is_power_of_two() {
        return Err(format!("invalid ELF section alignment {alignment}").into());
    }
    value
        .checked_next_multiple_of(alignment)
        .filter(|v| *v <= LIMIT)
        .ok_or_else(|| "relocatable ELF exceeds 512 MiB limit".into())
}
fn string(table: &mut Vec<u8>, value: &[u8]) -> Result<u32> {
    let index = u32::try_from(table.len()).map_err(|_| "ELF string table is too large")?;
    table.extend_from_slice(value);
    table.push(0);
    Ok(index)
}

/// Combine selected ELF64 objects without assigning final addresses.
///
/// Archives use the ordinary lazy selection rules, without an executable entry
/// root. Shared libraries are not accepted. Separate input contributions remain
/// separate output sections, including equal names; final scripts aggregate them.
///
/// # Errors
/// Returns an error for malformed input, conflicting strong definitions,
/// unsupported ELF metadata, REL relocations, or output exceeding 512 MiB.
pub fn link(inputs: &[Input<'_>], machine: Machine) -> Result<Executable> {
    let prepared = input::prepare(inputs, "", &[])?;
    link_prepared(&prepared, machine)
}

/// Merge JIT inputs, rescanning archives as a group. Names supplied by the
/// running process through `available` do not pull archive members. Leave
/// those references unresolved for relocation at the final load address.
///
/// # Errors
/// Returns the same errors as [`link`].
pub fn link_jit(
    inputs: &[Input<'_>],
    machine: Machine,
    entry: &str,
    available: &dyn Fn(&str) -> bool,
) -> Result<Executable> {
    use crate::elf_selection::Request;
    let mut requests = vec![Request::StartGroup];
    requests.extend(inputs.iter().map(|input| Request::File {
        name: input.name,
        bytes: input.bytes,
    }));
    requests.push(Request::EndGroup);
    let (prepared, _) = input::prepare_requests(&requests, entry, Some(available))?;
    link_prepared(&prepared, machine)
}

/// Partially link an ordered selection prepared without an executable entry.
/// The same immutable selection can be reused without repeating preparation.
///
/// # Errors
/// Returns ordinary partial-link errors, or an error when the selection was
/// prepared with an executable entry root.
pub fn link_selected(
    selection: &crate::elf_selection::Selection<'_>,
    machine: Machine,
) -> Result<Executable> {
    if !selection.entry.is_empty() {
        return Err("partial linking requires an ELF selection prepared without an entry".into());
    }
    link_prepared(&selection.prepared, machine)
}

fn link_prepared(prepared: &super::Prepared<'_>, machine: Machine) -> Result<Executable> {
    let inputs = &prepared.inputs;
    if !prepared.libraries.is_empty() {
        return Err("shared libraries cannot be partially linked".into());
    }
    let mut sections = Vec::<Section>::new();
    let mut section_maps = Vec::new();
    let mut files = Vec::new();
    let mut total_data = 0u64;
    for input in inputs {
        let file = input::read_object(input, machine, true)?;
        let header = file.elf_header();
        let symbol_table = file.elf_symbol_table().section().0;
        let symbol_strings = if symbol_table == 0 {
            0
        } else {
            file.section_by_index(object::SectionIndex(symbol_table))
                .map_err(|e| e.to_string())?
                .elf_section_header()
                .sh_link(file.endian()) as usize
        };
        let section_strings = usize::from(header.e_shstrndx(file.endian()));
        if section_strings == usize::from(object::elf::SHN_XINDEX) {
            return Err(
                "extended input section-name indices are unsupported in partial links".into(),
            );
        }
        let discarded_groups: BTreeSet<_> = input
            .groups
            .membership
            .iter()
            .filter(|(member, _)| input.groups.discarded.contains(member))
            .map(|(_, &group)| group)
            .collect();
        let mut map = BTreeMap::new();
        for section in file.sections() {
            let index = section.index().0;
            if input.groups.discarded.contains(&index) {
                continue;
            }
            let raw = section.elf_section_header();
            let kind = raw.sh_type(file.endian());
            if kind == object::elf::SHT_GROUP && discarded_groups.contains(&index) {
                continue;
            }
            if kind == object::elf::SHT_REL {
                return Err("REL relocations are unsupported; use RELA".into());
            }
            if kind == object::elf::SHT_SYMTAB
                || kind == SHT_LLVM_ADDRSIG
                || index == symbol_strings
                || index == section_strings
            {
                continue;
            }
            if !matches!(
                kind,
                object::elf::SHT_PROGBITS
                    | object::elf::SHT_STRTAB
                    | object::elf::SHT_NOBITS
                    | object::elf::SHT_NOTE
                    | object::elf::SHT_RELA
                    | object::elf::SHT_GROUP
                    | object::elf::SHT_INIT_ARRAY
                    | object::elf::SHT_FINI_ARRAY
                    | object::elf::SHT_PREINIT_ARRAY
                    | object::elf::SHT_X86_64_UNWIND
            ) {
                return Err(format!("unsupported partial-link section type {kind:#x}").into());
            }
            if kind == object::elf::SHT_RELA
                && (raw.sh_link(file.endian()) as usize != file.elf_symbol_table().section().0
                    || raw.sh_info(file.endian()) == 0
                    || raw.sh_entsize(file.endian()) != 24)
            {
                return Err("malformed RELA section association".into());
            }
            let alignment = section.align().max(1);
            aligned(0, alignment)?;
            let original = section.data().map_err(|e| e.to_string())?;
            let (data, size) = input.section_contents(index, original, section.size());
            if size > LIMIT || (kind != object::elf::SHT_NOBITS && size != data.len() as u64) {
                return Err("invalid partial-link section size".into());
            }
            total_data = total_data
                .checked_add(data.len() as u64)
                .filter(|v| *v <= LIMIT)
                .ok_or("relocatable ELF exceeds 512 MiB limit")?;
            map.insert(index, sections.len() + 1);
            sections.push(Section {
                name: section.name_bytes().map_err(|e| e.to_string())?.to_vec(),
                kind,
                flags: raw.sh_flags(file.endian()),
                alignment,
                size,
                data: data.to_vec(),
                link: raw.sh_link(file.endian()),
                info: raw.sh_info(file.endian()),
                entsize: raw.sh_entsize(file.endian()),
            });
        }
        section_maps.push(map);
        files.push(file);
    }
    // ELF reserves the upper section-index range for special indices. Extended
    // indices need SHT_SYMTAB_SHNDX, which this writer deliberately diagnoses.
    if sections.len() + 4 >= usize::from(object::elf::SHN_LORESERVE) {
        return Err("too many partial-link sections".into());
    }
    let symtab = sections.len() as u32 + 1;
    let mut symbols = Vec::<Symbol>::new();
    let mut symbol_maps = Vec::new();
    let mut globals = BTreeMap::<Vec<u8>, usize>::new();
    for (ui, file) in files.iter().enumerate() {
        let mut map = BTreeMap::new();
        for s in file.symbols() {
            let raw_section = s.section();
            let discarded = matches!(raw_section, SymbolSection::Section(i) if inputs[ui].groups.discarded.contains(&i.0));
            if discarded || inputs[ui].groups.dead_symbol(s.index().0, raw_section) {
                // Surviving group signatures can be defined in SHT_GROUP itself.
                if !matches!(raw_section, SymbolSection::Section(i) if section_maps[ui].contains_key(&i.0) && file.section_by_index(i).is_ok_and(|g| g.elf_section_header().sh_type(file.endian()) == object::elf::SHT_GROUP))
                {
                    continue;
                }
            }
            let section = match raw_section {
                SymbolSection::Undefined | SymbolSection::None => 0,
                SymbolSection::Absolute => object::elf::SHN_ABS,
                SymbolSection::Common => object::elf::SHN_COMMON,
                SymbolSection::Section(i) => *section_maps[ui]
                    .get(&i.0)
                    .ok_or("symbol refers to unsupported section")?
                    as u16,
                _ => return Err("unsupported partial-link symbol section".into()),
            };
            let SymbolFlags::Elf {
                st_info: info,
                st_other: other,
            } = s.flags()
            else {
                return Err("invalid ELF symbol flags".into());
            };
            if !matches!(info >> 4, 0..=2) {
                return Err("unsupported partial-link symbol binding".into());
            }
            let candidate = Symbol {
                name: s.name_bytes().map_err(|e| e.to_string())?.to_vec(),
                info,
                other,
                section,
                value: s.address(),
                size: s.size(),
            };
            let index = if info >> 4 != 0 {
                if let Some(&index) = globals.get(&candidate.name) {
                    let existing = &mut symbols[index];
                    if existing.rank() == 3 && candidate.rank() == 3 {
                        return Err(format!(
                            "duplicate strong symbol `{}`",
                            String::from_utf8_lossy(&candidate.name)
                        )
                        .into());
                    }
                    let visibility = merge_visibility(existing.other, candidate.other);
                    if candidate.rank() > existing.rank() {
                        *existing = candidate;
                    } else if candidate.section == object::elf::SHN_COMMON
                        && existing.section == object::elf::SHN_COMMON
                    {
                        existing.size = existing.size.max(candidate.size);
                        existing.value = existing.value.max(candidate.value);
                    } else if candidate.rank() == 0
                        && existing.rank() == 0
                        && candidate.info >> 4 == 1
                    {
                        existing.info = candidate.info;
                    }
                    existing.other = (existing.other & !3) | visibility;
                    index
                } else {
                    let index = symbols.len();
                    globals.insert(candidate.name.clone(), index);
                    symbols.push(candidate);
                    index
                }
            } else {
                let index = symbols.len();
                symbols.push(candidate);
                index
            };
            map.insert(s.index().0, index);
        }
        symbol_maps.push(map);
    }
    let mut order = (0..symbols.len()).collect::<Vec<_>>();
    order.sort_by_key(|i| symbols[*i].info >> 4 != 0);
    let first_global = 1 + order
        .iter()
        .take_while(|i| symbols[**i].info >> 4 == 0)
        .count();
    let mut symbol_indices = vec![0u32; symbols.len()];
    for (i, original) in order.iter().enumerate() {
        symbol_indices[*original] = i as u32 + 1;
    }
    for (ui, file) in files.iter().enumerate() {
        let map = &section_maps[ui];
        for section in file.sections() {
            let Some(&index) = map.get(&section.index().0) else {
                continue;
            };
            let out = &mut sections[index - 1];
            if out.kind == object::elf::SHT_RELA {
                let target = out.info as usize;
                out.info = *map
                    .get(&target)
                    .ok_or("RELA target section was discarded")? as u32;
                out.link = symtab;
                let original = std::mem::take(&mut out.data);
                if !original.len().is_multiple_of(24) {
                    return Err("malformed ELF RELA size".into());
                }
                for row in original.as_chunks::<24>().0 {
                    let offset =
                        u64::from_le_bytes(row[..8].try_into().expect("fixed relocation offset"));
                    let Some(offset) = inputs[ui].groups.offset(target, offset) else {
                        continue;
                    };
                    let info =
                        u64::from_le_bytes(row[8..16].try_into().expect("fixed relocation info"));
                    let old_symbol = (info >> 32) as usize;
                    let symbol = if old_symbol == 0 {
                        0
                    } else if let Some(i) = symbol_maps[ui].get(&old_symbol) {
                        symbol_indices[*i]
                    } else {
                        let s = file
                            .symbol_by_index(object::SymbolIndex(old_symbol))
                            .map_err(|e| e.to_string())?;
                        if s.is_global() || s.is_weak() {
                            *globals
                                .get(s.name_bytes().map_err(|e| e.to_string())?)
                                .map(|i| &symbol_indices[*i])
                                .ok_or("relocation refers to discarded definition")?
                        } else {
                            return Err("relocation refers to discarded local definition".into());
                        }
                    };
                    out.data.extend_from_slice(&offset.to_le_bytes());
                    out.data.extend_from_slice(
                        &((u64::from(symbol) << 32) | (info & 0xffff_ffff)).to_le_bytes(),
                    );
                    out.data.extend_from_slice(&row[16..24]);
                }
                out.size = out.data.len() as u64;
            } else if out.kind == object::elf::SHT_GROUP {
                out.link = symtab;
                let signature = *symbol_maps[ui]
                    .get(&(out.info as usize))
                    .ok_or("missing COMDAT signature")?;
                out.info = symbol_indices[signature];
                let mut data = Vec::new();
                for (i, row) in out.data.as_chunks::<4>().0.iter().enumerate() {
                    let value = u32::from_le_bytes(*row);
                    let value = if i == 0 {
                        value
                    } else {
                        *map.get(&(value as usize)).ok_or("missing COMDAT member")? as u32
                    };
                    data.extend_from_slice(&value.to_le_bytes());
                }
                out.data = data;
            } else {
                if out.link != 0 {
                    out.link =
                        *map.get(&(out.link as usize))
                            .ok_or("unsupported ELF section link")? as u32;
                }
                if out.flags & u64::from(object::elf::SHF_INFO_LINK) != 0 && out.info != 0 {
                    out.info = *map
                        .get(&(out.info as usize))
                        .ok_or("unsupported ELF section info link")?
                        as u32;
                }
            }
        }
    }
    let mut strings = vec![0];
    let mut symbol_data = Vec::with_capacity((symbols.len() + 1) * 24);
    symbol_data.extend_from_slice(&[0; 24]);
    for original in order {
        let s = &symbols[original];
        let name = string(&mut strings, &s.name)?;
        symbol_data.extend_from_slice(&symbol_record(
            name, s.info, s.other, s.section, s.value, s.size,
        ));
    }
    let mut names = vec![0];
    let names_indices = sections
        .iter()
        .map(|section| string(&mut names, &section.name))
        .collect::<Result<Vec<_>>>()?;
    let last_name = names
        .len()
        .checked_add(b".symtab\0.strtab\0".len())
        .and_then(|len| u32::try_from(len).ok())
        .ok_or("ELF string table is too large")?;
    let mut cursor = 64u64;
    let mut offsets = Vec::new();
    for section in &sections {
        cursor = aligned(cursor, section.alignment)?;
        offsets.push(cursor);
        if section.kind != object::elf::SHT_NOBITS {
            cursor = cursor
                .checked_add(section.size)
                .filter(|v| *v <= LIMIT)
                .ok_or("relocatable ELF exceeds 512 MiB limit")?;
        }
    }
    let too_large = "relocatable ELF exceeds 512 MiB limit";
    let names_end = aligned(cursor, 8)?
        .checked_add(
            symbol_data.len() as u64
                + strings.len() as u64
                + u64::from(last_name)
                + b".shstrtab\0".len() as u64,
        )
        .ok_or(too_large)?;
    let total = aligned(names_end, 8)?
        .checked_add((sections.len() as u64 + 4) * 64)
        .filter(|v| *v <= LIMIT)
        .ok_or(too_large)?;
    let mut bytes = Vec::with_capacity(total as usize);
    bytes.resize(cursor as usize, 0);
    let mut headers = vec![[0; 64]];
    for (i, (section, offset)) in sections.iter().zip(offsets).enumerate() {
        headers.push(shdr(
            names_indices[i],
            section.kind,
            section.flags,
            0,
            offset,
            section.size,
            section.link,
            section.info,
            section.alignment,
            section.entsize,
        ));
        if section.kind != object::elf::SHT_NOBITS {
            bytes[offset as usize..offset as usize + section.data.len()]
                .copy_from_slice(&section.data);
        }
    }
    let shoff = symbol_and_section_tables(
        &mut bytes,
        &mut headers,
        names,
        &[SymbolPart {
            symbols: symbol_data,
            strings,
            extended: Vec::new(),
        }],
        first_global as u32,
    )?;
    debug_assert_eq!(bytes.len(), total as usize);
    let abi = os_abi(sections.iter().map(|section| section.flags));
    write_file_header(&mut bytes, machine, abi, None, (shoff, headers.len()));
    Ok(Executable {
        bytes,
        warnings: Vec::new(),
        map: None,
        pending_build_id: None,
    })
}
