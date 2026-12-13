//! Bounded, exact ELF merge-record pooling after selection and GC.
use super::{Globals, Reloc, Section, Symbol, Unit};
use std::collections::BTreeMap;

// Bound auxiliary maps independently of the executable's 512 MiB size limit.
const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_ENTRIES: usize = 131_072;

struct Entry {
    old: u64,
    len: u64,
    new: u64,
}
struct Map {
    entries: Vec<Entry>,
    output: usize,
}
impl Map {
    fn entry(&self, offset: u64) -> Option<&Entry> {
        let index = self.entries.partition_point(|e| e.old <= offset);
        let entry = self.entries.get(index.checked_sub(1)?)?;
        (offset <= entry.old + entry.len).then_some(entry)
    }
    fn offset(&self, offset: u64) -> Option<u64> {
        self.entry(offset).map(|e| e.new + offset - e.old)
    }
}

fn records(section: &Section, budget: &mut usize) -> Option<Map> {
    let (width, strings) = section.merge?;
    let width = usize::try_from(width).ok().filter(|&w| w != 0)?;
    if section.kind != object::elf::SHT_PROGBITS
        || section.flags & 7 != 2
        || !section.name.starts_with(".rodata")
        || !(width as u64).is_multiple_of(section.align)
        || section.data.is_empty()
        || !section.data.len().is_multiple_of(width)
    {
        return None;
    }
    let mut entries = Vec::new();
    let mut start = 0;
    for (i, unit) in section.data.chunks_exact(width).enumerate() {
        if !strings || unit.iter().all(|&b| b == 0) {
            if *budget == 0 {
                return None;
            }
            *budget -= 1;
            let end = (i + 1) * width;
            entries.push(Entry {
                old: start as u64,
                len: (end - start) as u64,
                new: 0,
            });
            start = end;
        }
    }
    if start != section.data.len() {
        return None; // Unterminated wide strings stay byte-for-byte intact.
    }
    Some(Map { entries, output: 0 })
}

fn selected<'a>(
    units: &'a [Unit<'a>],
    globals: &Globals,
    ui: usize,
    si: usize,
) -> Option<(usize, &'a Symbol<'a>)> {
    let symbol = units[ui].symbols.get(&si)?;
    let (ui, si) = symbol.global_definition(globals).unwrap_or((ui, si));
    Some((ui, &units[ui].symbols[&si]))
}

/// PC-relative displacement bias for x86-64 RIP-relative addressing (`disp32`
/// is 4 bytes before the next instruction's RIP).
fn pc_relative_bias(kind: u32) -> i64 {
    match kind {
        object::elf::R_X86_64_PC32 => -4,
        _ => 0,
    }
}

/// A non-section symbol's addend is arithmetic on its address, not an input
/// section offset. Keep it within its record (including a sized one-past).
/// Absolute relocations and `R_X86_64_PC32` (after separating the `-4`
/// PC-relative bias) interpret S+A as a section offset. LLD makes the same
/// distinction in ELF/Symbols.cpp, getSymVA().
fn target(map: &Map, symbol: &Symbol, addend: i64, kind: u32) -> Option<u64> {
    let delta = addend.checked_sub(pc_relative_bias(kind))?;
    if delta == 0 {
        return map.offset(symbol.value);
    }
    let supported = matches!(
        kind,
        object::elf::R_X86_64_64
            | object::elf::R_X86_64_32
            | object::elf::R_X86_64_32S
            | object::elf::R_X86_64_PC32
    );
    if !supported {
        return None;
    }
    let offset = symbol.value.checked_add_signed(delta)?;
    if symbol.info & 15 == object::elf::STT_SECTION {
        return map.offset(offset);
    }
    let entry = map.entry(symbol.value)?;
    if offset < entry.old || offset > entry.old + entry.len {
        return None;
    }
    Some(entry.new + offset - entry.old)
}

pub(super) fn constants(sections: &mut [Section], units: &mut [Unit], globals: &Globals) {
    let bytes: usize = sections
        .iter()
        .filter(|s| s.merge.is_some())
        .map(|s| s.data.len())
        .sum();
    if bytes > MAX_BYTES {
        return;
    }
    let mut budget = MAX_ENTRIES;
    let mut maps: Vec<_> = sections.iter().map(|s| records(s, &mut budget)).collect();
    // If the cap was reached, leave the entire pass unchanged, rather than
    // making admission depend on where a malformed or large section appeared.
    if budget == 0 {
        return;
    }
    for unit in units.iter() {
        for reloc in &unit.relocs {
            maps[reloc.section] = None; // Equality would need relocation semantics.
        }
        for symbol in unit.symbols.values() {
            let Some(index) = symbol.mapped_section(&unit.sections) else {
                continue;
            };
            let Some(map) = &maps[index] else {
                continue;
            };
            let valid = map.entry(symbol.value).is_some_and(|entry| {
                symbol
                    .value
                    .checked_add(symbol.size)
                    .is_some_and(|end| end <= entry.old + entry.len)
            });
            if !valid {
                maps[index] = None;
            }
        }
    }
    for (ui, unit) in units.iter().enumerate() {
        // Debug fields name merged records too and are rewritten the same way.
        let debug = unit.debug.iter().flat_map(|d| &d.relocs);
        for reloc in unit.relocs.iter().chain(debug) {
            let Some((owner, symbol)) = selected(units, globals, ui, reloc.symbol) else {
                continue;
            };
            let Some(index) = symbol.mapped_section(&units[owner].sections) else {
                continue;
            };
            if let Some(map) = &maps[index]
                && target(map, symbol, reloc.addend, reloc.kind).is_none()
            {
                maps[index] = None;
            }
        }
    }
    // Compatibility includes alignment and GNU_RETAIN, so pooling cannot weaken
    // either contract. Every record length is a multiple of the pool alignment.
    let mut pools = BTreeMap::new();
    let mut unique = BTreeMap::new();
    let mut data: BTreeMap<usize, Vec<u8>> = BTreeMap::new();
    for (index, map) in maps.iter_mut().enumerate() {
        let Some(map) = map else {
            continue;
        };
        let section = &sections[index];
        let key = (section.flags, section.align, section.merge);
        let output = *pools.entry(key).or_insert(index);
        map.output = output;
        let bytes = data.entry(output).or_default();
        for entry in &mut map.entries {
            let record = &section.data[entry.old as usize..(entry.old + entry.len) as usize];
            let key = (output, record.to_vec());
            entry.new = *unique.entry(key).or_insert_with(|| {
                let offset = bytes.len() as u64;
                bytes.extend_from_slice(record);
                offset
            });
        }
    }
    // Symbols retain original values until every relocation has been adjusted.
    let addend = |units: &[Unit], ui: usize, reloc: &Reloc| -> Option<i64> {
        let (owner, symbol) = selected(units, globals, ui, reloc.symbol)?;
        let map = maps[symbol.mapped_section(&units[owner].sections)?].as_ref()?;
        let value = map.offset(symbol.value).expect("admitted symbol offset");
        let target = target(map, symbol, reloc.addend, reloc.kind).expect("admitted relocation");
        Some(target as i64 - value as i64 + pc_relative_bias(reloc.kind))
    };
    for ui in 0..units.len() {
        for ri in 0..units[ui].relocs.len() {
            if let Some(addend) = addend(units, ui, &units[ui].relocs[ri]) {
                units[ui].relocs[ri].addend = addend;
            }
        }
        for di in 0..units[ui].debug.len() {
            for ri in 0..units[ui].debug[di].relocs.len() {
                if let Some(addend) = addend(units, ui, &units[ui].debug[di].relocs[ri]) {
                    units[ui].debug[di].relocs[ri].addend = addend;
                }
            }
        }
    }
    for unit in units {
        for symbol in unit.symbols.values_mut() {
            if let Some(index) = symbol.mapped_section(&unit.sections)
                && let Some(map) = &maps[index]
            {
                symbol.value = map.offset(symbol.value).expect("admitted symbol offset");
            }
        }
        for index in unit.sections.values_mut() {
            if let Some(map) = &maps[*index] {
                *index = map.output;
            }
        }
    }
    for (index, map) in maps.iter().enumerate() {
        if map.is_some() {
            sections[index].data = data.remove(&index).unwrap_or_default().into();
            sections[index].size = sections[index].data.len() as u64;
        }
    }
}
