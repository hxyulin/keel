//! Opt-in, size-preserving x86-64 GOT-load relaxation before GOT planning.
use super::{Globals, Section, Unit, dynamic, reloc::x86_64, selected};
use crate::Result;
use object::{SymbolSection, elf};
use std::collections::{BTreeMap, BTreeSet};

/// Replace canonical RIP-relative 64-bit MOV loads with LEA for definitions
/// inside this executable. Its default layout fits in 512 MiB, so any two
/// section/common addresses are within PC32 reach. Absolute, undefined and
/// imported symbols keep GOT addressing, including undefined weak symbols.
pub(super) fn got_loads(
    sections: &mut [Section],
    units: &mut [Unit],
    globals: &Globals,
    imports: &BTreeMap<String, dynamic::Import>,
) -> Result<()> {
    let selected = selected::Index::new(units, globals, imports);
    let mut edits = Vec::new();
    for (ui, unit) in units.iter().enumerate() {
        let mut fields = BTreeMap::<usize, Vec<(u64, u64, usize)>>::new();
        for (ri, r) in unit.relocs.iter().enumerate() {
            fields.entry(r.section).or_default().push((
                r.offset,
                r.offset + x86_64::width(r.kind)?,
                ri,
            ));
        }
        for ranges in fields.values_mut() {
            ranges.sort_unstable();
        }
        for (ri, r) in unit.relocs.iter().enumerate() {
            // Keel's assembler and older ones emit plain GOTPCREL. The checks
            // of the instruction below hold for it as well.
            if !matches!(r.kind, elf::R_X86_64_GOTPCREL | elf::R_X86_64_REX_GOTPCRELX)
                || r.addend != -4
            {
                continue;
            }
            let selection = selected.get(ui, r.symbol)?;
            if selection.import.is_some() {
                continue;
            }
            let defined = match selection.definition.section {
                SymbolSection::Common => true,
                SymbolSection::Section(index) => units[selection.key.0]
                    .sections
                    .get(&index.0)
                    .is_some_and(|&index| selection.definition.value <= sections[index].size),
                _ => false,
            };
            let section = &sections[r.section];
            if !defined || section.flags & u64::from(elf::SHF_EXECINSTR) == 0 {
                continue;
            }
            let Some(start) = r.offset.checked_sub(3) else {
                continue;
            };
            let start = start as usize;
            let data = &section.data;
            // REX.W, MOV r64,[RIP+disp32]. REX.R may select r8..r15;
            // REX.X/B and extra legacy prefixes are deliberately excluded.
            if !matches!(data[start], 0x48 | 0x4c)
                || data[start + 1] != 0x8b
                || data[start + 2] & 0xc7 != 0x05
                || start.checked_sub(1).is_some_and(|i| prefix(data[i]))
            {
                continue;
            }
            let ranges = &fields[&r.section];
            let first =
                ranges.partition_point(|&(begin, _, _)| begin < (start as u64).saturating_sub(7));
            if ranges[first..]
                .iter()
                .take_while(|&&(begin, _, _)| begin < r.offset + 4)
                .any(|&(_, end, index)| index != ri && end > start as u64)
            {
                continue;
            }
            edits.push((ui, ri, r.section, start + 1));
        }
    }
    for (ui, ri, section, opcode) in edits {
        sections[section].data.to_mut()[opcode] = 0x8d;
        units[ui].relocs[ri].kind = elf::R_X86_64_PC32;
    }
    Ok(())
}

fn prefix(byte: u8) -> bool {
    matches!(byte, 0x26 | 0x2e | 0x36 | 0x3e | 0x40..=0x4f | 0x64..=0x67 | 0xf0 | 0xf2 | 0xf3)
}

#[derive(Clone, Copy)]
enum TlsModel {
    GeneralDynamic,
    LocalDynamic,
}

struct TlsPair {
    start: usize,
    call: usize,
    resolver: usize,
}

fn tls_pair(unit: &Unit, sections: &[Section], index: usize, model: TlsModel) -> Option<TlsPair> {
    let r = &unit.relocs[index];
    let (setup, invoke): (&[u8], &[u8]) = match model {
        TlsModel::GeneralDynamic => (&[0x66, 0x48, 0x8d, 0x3d], &[0x66, 0x66, 0x48, 0xe8]),
        TlsModel::LocalDynamic => (&[0x48, 0x8d, 0x3d], &[0xe8]),
    };
    let section = &sections[r.section];
    if r.addend != -4 || section.flags & u64::from(elf::SHF_EXECINSTR) == 0 {
        return None;
    }
    let start = r.offset.checked_sub(setup.len() as u64)?;
    let call_offset = r.offset + 4 + invoke.len() as u64;
    let end = call_offset + 4;
    let code = section.data.get(start as usize..end as usize)?;
    if !code.starts_with(setup) || !code[setup.len() + 4..].starts_with(invoke) {
        return None;
    }
    let (call, resolver) = unit.relocs.iter().enumerate().find(|(_, candidate)| {
        candidate.section == r.section
            && candidate.offset == call_offset
            && candidate.addend == -4
            && matches!(candidate.kind, elf::R_X86_64_PLT32 | elf::R_X86_64_PC32)
            && unit.symbols.get(&candidate.symbol).is_some_and(|s| {
                s.global() && s.name == "__tls_get_addr" && s.section == SymbolSection::Undefined
            })
    })?;
    // No third relocation may touch either instruction.
    if unit.relocs.iter().enumerate().any(|(i, other)| {
        i != index
            && i != call
            && other.section == r.section
            && other.offset < end
            && other
                .offset
                .saturating_add(x86_64::width(other.kind).unwrap_or(8))
                > start
    }) {
        return None;
    }
    Some(TlsPair {
        start: start as usize,
        call,
        resolver: resolver.symbol,
    })
}

#[derive(Clone, Default)]
struct Consumed {
    relocations: BTreeSet<usize>,
    resolvers: BTreeSet<usize>,
}

impl Consumed {
    fn call(&mut self, pair: &TlsPair) {
        self.relocations.insert(pair.call);
        self.resolvers.insert(pair.resolver);
    }

    fn remove(mut self, unit: &mut Unit) {
        if self.relocations.is_empty() {
            return;
        }
        let mut index = 0;
        unit.relocs.retain(|_| {
            let keep = !self.relocations.contains(&index);
            index += 1;
            keep
        });
        for r in &unit.relocs {
            self.resolvers.remove(&r.symbol);
        }
        for resolver in self.resolvers {
            unit.symbols.remove(&resolver);
        }
    }
}

// mov %fs:0,%rax
const LOAD_THREAD_POINTER: [u8; 9] = [0x64, 0x48, 0x8b, 0x04, 0x25, 0, 0, 0, 0];

/// Relax the ABI's padded GD sequence without changing section sizes. Other
/// instruction forms keep their resolver call and ordinary dynamic TLS records.
pub(super) fn tls_general(
    sections: &mut [Section],
    units: &mut [Unit],
    globals: &Globals,
) -> Result<()> {
    let imports = BTreeMap::new();
    let selected = selected::Index::new(units, globals, &imports);
    let mut edits = Vec::new();
    for (ui, unit) in units.iter().enumerate() {
        for (ri, r) in unit.relocs.iter().enumerate() {
            if r.kind != elf::R_X86_64_TLSGD {
                continue;
            }
            let Some(pair) = tls_pair(unit, sections, ri, TlsModel::GeneralDynamic) else {
                continue;
            };
            let definition = selected.get(ui, r.symbol)?.definition;
            if definition.info & 15 != elf::STT_TLS {
                continue;
            }
            let local = matches!(definition.section, SymbolSection::Section(_));
            if !local && definition.section != SymbolSection::Undefined {
                continue;
            }
            edits.push((ui, ri, pair, local));
        }
    }
    let mut consumed = vec![Consumed::default(); units.len()];
    for (ui, ri, pair, local) in edits {
        // mov %fs:0,%rax; lea tpoff(%rax),%rax (or add a TP-offset GOT load).
        let start = pair.start;
        let r = &mut units[ui].relocs[ri];
        let code = &mut sections[r.section].data.to_mut()[start..start + 12];
        code[..9].copy_from_slice(&LOAD_THREAD_POINTER);
        code[9..].copy_from_slice(if local {
            &[0x48, 0x8d, 0x80]
        } else {
            &[0x48, 0x03, 0x05]
        });
        r.offset = start as u64 + 12;
        r.kind = if local {
            elf::R_X86_64_TPOFF32
        } else {
            elf::R_X86_64_GOTTPOFF
        };
        r.addend = if local { 0 } else { -4 };
        consumed[ui].call(&pair);
    }
    for (unit, consumed) in units.iter_mut().zip(consumed) {
        consumed.remove(unit);
    }
    Ok(())
}

/// Relax complete local-dynamic units so DTPOFF users keep a consistent base.
pub(super) fn tls_local(sections: &mut [Section], units: &mut [Unit]) {
    for unit in units {
        let edits = unit
            .relocs
            .iter()
            .enumerate()
            .filter(|(_, r)| r.kind == elf::R_X86_64_TLSLD)
            .map(|(index, _)| {
                tls_pair(unit, sections, index, TlsModel::LocalDynamic).map(|pair| (index, pair))
            })
            .collect::<Option<Vec<_>>>();
        let Some(edits) = edits.filter(|edits| !edits.is_empty()) else {
            continue;
        };
        let mut consumed = Consumed::default();
        for (index, pair) in edits {
            // Padding followed by mov %fs:0,%rax leaves the thread pointer as
            // the base for the converted TPOFF relocations.
            let start = pair.start;
            let code = &mut sections[unit.relocs[index].section].data.to_mut()[start..start + 12];
            code[..3].copy_from_slice(&[0x66, 0x66, 0x90]);
            code[3..].copy_from_slice(&LOAD_THREAD_POINTER);
            consumed.relocations.insert(index);
            consumed.call(&pair);
        }
        consumed.remove(unit);
        for r in &mut unit.relocs {
            r.kind = match r.kind {
                elf::R_X86_64_DTPOFF32 => elf::R_X86_64_TPOFF32,
                elf::R_X86_64_DTPOFF64 => elf::R_X86_64_TPOFF64,
                other => other,
            };
        }
    }
}
