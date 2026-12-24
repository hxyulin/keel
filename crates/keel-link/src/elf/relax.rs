//! Size-preserving x86-64 GOT and TLS relaxation before GOT planning.
use super::{Globals, Section, TLS_MODULE_BASE, Unit, dynamic, reloc::x86_64, selected};
use crate::Result;
use object::{SymbolSection, elf};
use std::collections::{BTreeMap, BTreeSet};

/// The relocated fields of one unit, by section and offset.
struct Fields(BTreeMap<usize, Vec<(u64, u64, usize)>>);

impl Fields {
    fn new(unit: &Unit) -> Self {
        let mut fields = BTreeMap::<_, Vec<_>>::new();
        for (index, r) in unit.relocs.iter().enumerate() {
            let end = r.offset + x86_64::width(r.kind).unwrap_or(8);
            fields
                .entry(r.section)
                .or_default()
                .push((r.offset, end, index));
        }
        for ranges in fields.values_mut() {
            ranges.sort_unstable();
        }
        Self(fields)
    }

    /// The relocations that touch bytes `start..end` of `section`.
    fn overlapping(&self, section: usize, start: u64, end: u64) -> impl Iterator<Item = usize> {
        let ranges = &self.0[&section];
        // A field has at most eight bytes.
        let first = ranges.partition_point(|&(begin, _, _)| begin < start.saturating_sub(7));
        ranges[first..]
            .iter()
            .take_while(move |&&(begin, _, _)| begin < end)
            .filter(move |&&(_, field_end, _)| field_end > start)
            .map(|&(_, _, index)| index)
    }
}

/// Replace canonical RIP-relative 64-bit MOV loads from the GOT with LEA, and
/// indirect calls and jumps through it with direct ones, for definitions inside
/// this output. Its default layout fits in 512 MiB, so any two section/common
/// addresses are within PC32 reach. Absolute, undefined and imported symbols
/// keep GOT addressing, including undefined weak symbols.
pub(super) fn got<'a>(
    sections: &mut [Section<'_>],
    units: &mut [Unit<'a>],
    globals: &Globals<'a>,
    imports: &BTreeMap<&'a str, dynamic::Import<'a>>,
) -> Result<()> {
    let edits = {
        let selected = selected::Index::on_demand(units, globals, imports);
        let sections = &*sections;
        super::parallel_map(
            units.iter().enumerate().collect(),
            |(_, unit)| unit.relocs.len(),
            super::gc::RELOCATIONS_PER_WORKER,
            |(ui, unit)| got_edits(sections, units, &selected, ui, unit),
        )
    };
    for (ui, edits) in edits.into_iter().enumerate() {
        for (ri, start, bytes) in edits? {
            let r = &mut units[ui].relocs[ri];
            r.kind = elf::R_X86_64_PC32;
            sections[r.section].data.to_mut()[start..start + 2].copy_from_slice(&bytes);
        }
    }
    Ok(())
}

/// `(relocation, instruction offset, new first bytes)` of the GOT references
/// of unit `ui` that can be direct.
fn got_edits(
    sections: &[Section<'_>],
    units: &[Unit<'_>],
    selected: &selected::Index<'_>,
    ui: usize,
    unit: &Unit<'_>,
) -> Result<Vec<(usize, usize, [u8; 2])>> {
    let mut edits = Vec::new();
    let mut fields = None;
    for (ri, r) in unit.relocs.iter().enumerate() {
        // Keel's assembler and older ones emit plain GOTPCREL. The checks
        // of the instruction below hold for it as well.
        let load = matches!(r.kind, elf::R_X86_64_GOTPCREL | elf::R_X86_64_REX_GOTPCRELX);
        let branch = matches!(r.kind, elf::R_X86_64_GOTPCREL | elf::R_X86_64_GOTPCRELX);
        if !(load || branch) || r.addend != -4 {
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
        let Some((start, bytes)) = direct_form(&section.data, r.offset as usize, load, branch)
        else {
            continue;
        };
        if fields
            .get_or_insert_with(|| Fields::new(unit))
            .overlapping(r.section, start as u64, r.offset + 4)
            .any(|index| index != ri)
        {
            continue;
        }
        edits.push((ri, start, bytes));
    }
    Ok(edits)
}

/// The start of the GOT instruction whose displacement is at `field`, and the
/// first two bytes of its direct form.
fn direct_form(data: &[u8], field: usize, load: bool, branch: bool) -> Option<(usize, [u8; 2])> {
    let prefixed = |start: usize| start.checked_sub(1).is_some_and(|i| prefix(data[i]));
    // REX.W, MOV r64,[RIP+disp32]. REX.R may select r8..r15;
    // REX.X/B and extra legacy prefixes are deliberately excluded.
    if load
        && let Some(start) = field.checked_sub(3)
        && matches!(data[start], 0x48 | 0x4c)
        && data[start + 1] == 0x8b
        && data[start + 2] & 0xc7 == 0x05
        && !prefixed(start)
    {
        return Some((start, [data[start], 0x8d]));
    }
    // CALL or JMP [RIP+disp32]. An address-size prefix, which has no effect
    // on a direct branch, keeps the length.
    if branch
        && let Some(start) = field.checked_sub(2)
        && data[start] == 0xff
        && !prefixed(start)
    {
        return match data[start + 1] {
            0x15 => Some((start, [0x67, 0xe8])),
            0x25 => Some((start, [0x67, 0xe9])),
            _ => None,
        };
    }
    None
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

fn tls_pair(
    unit: &Unit,
    fields: &Fields,
    sections: &[Section],
    index: usize,
    model: TlsModel,
) -> Option<TlsPair> {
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
    // Only the setup and the call may have relocations.
    let mut others = fields
        .overlapping(r.section, start, end)
        .filter(|&other| other != index);
    let call = others.next().filter(|_| others.next().is_none())?;
    let resolver = &unit.relocs[call];
    let valid = resolver.offset == call_offset
        && resolver.addend == -4
        && matches!(resolver.kind, elf::R_X86_64_PLT32 | elf::R_X86_64_PC32)
        && unit.symbols.get(&resolver.symbol).is_some_and(|s| {
            s.global() && s.name == "__tls_get_addr" && s.section == SymbolSection::Undefined
        });
    valid.then_some(TlsPair {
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

/// The TLS access sequences among the relocations of a unit.
struct TlsUse {
    general: bool,
    local: bool,
}

/// Relax general- and local-dynamic TLS accesses.
pub(super) fn tls(sections: &mut [Section], units: &mut [Unit], globals: &Globals) -> Result<()> {
    let uses = super::parallel_map(
        units.iter().collect(),
        |unit| unit.relocs.len(),
        super::SYMBOLS_PER_WORKER,
        |unit| {
            let mut uses = TlsUse {
                general: false,
                local: false,
            };
            for r in &unit.relocs {
                uses.general |= r.kind == elf::R_X86_64_TLSGD;
                uses.local |= r.kind == elf::R_X86_64_TLSLD;
            }
            uses
        },
    );
    if uses.iter().any(|uses| uses.general) {
        tls_general(sections, units, globals)?;
    }
    tls_local(sections, units, &uses);
    Ok(())
}

/// Relax the ABI's padded GD sequence without changing section sizes. Other
/// instruction forms keep their resolver call and ordinary dynamic TLS records.
fn tls_general(sections: &mut [Section], units: &mut [Unit], globals: &Globals) -> Result<()> {
    let imports = BTreeMap::new();
    let selected = selected::Index::new(units, globals, &imports, false);
    let mut edits = Vec::new();
    for (ui, unit) in units.iter().enumerate() {
        let fields = std::cell::OnceCell::new();
        for (ri, r) in unit.relocs.iter().enumerate() {
            if r.kind != elf::R_X86_64_TLSGD {
                continue;
            }
            let fields = fields.get_or_init(|| Fields::new(unit));
            let Some(pair) = tls_pair(unit, fields, sections, ri, TlsModel::GeneralDynamic) else {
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
fn tls_local(sections: &mut [Section], units: &mut [Unit], uses: &[TlsUse]) {
    for (unit, _) in units.iter_mut().zip(uses).filter(|(_, uses)| uses.local) {
        // Descriptor code adds DTPOFF values to the template start instead.
        if unit.symbols.values().any(|s| s.name == TLS_MODULE_BASE) {
            continue;
        }
        let fields = Fields::new(unit);
        let edits = unit
            .relocs
            .iter()
            .enumerate()
            .filter(|(_, r)| r.kind == elf::R_X86_64_TLSLD)
            .map(|(index, _)| {
                tls_pair(unit, &fields, sections, index, TlsModel::LocalDynamic)
                    .map(|pair| (index, pair))
            })
            .collect::<Option<Vec<_>>>();
        let Some(edits) = edits else {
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
