//! Size-preserving x86-64 GOT and TLS relaxation before GOT planning.
use super::{Globals, Reloc, Section, TLS_MODULE_BASE, Unit, dynamic, reloc::x86_64, selected};
use crate::Result;
use object::{SymbolSection, elf};
use std::collections::{BTreeMap, BTreeSet};

/// The relocated fields of one unit or section, by section and offset.
struct Fields<'u> {
    relocs: &'u [Reloc],
    /// The relocations in order, unless they already are.
    order: Option<Vec<usize>>,
}

impl<'u> Fields<'u> {
    fn new(relocs: &'u [Reloc]) -> Self {
        let place = |r: &Reloc| (r.section, r.offset);
        let order = (!relocs.is_sorted_by_key(place)).then(|| {
            let mut order: Vec<_> = (0..relocs.len()).collect();
            order.sort_by_key(|&index| place(&relocs[index]));
            order
        });
        Self { relocs, order }
    }

    /// The relocations that touch bytes `start..end` around relocation `near`
    /// of the same section.
    fn overlapping(&self, near: usize, start: u64, end: u64) -> impl Iterator<Item = usize> {
        let Reloc {
            section, offset, ..
        } = self.relocs[near];
        let order = self.order.as_deref();
        let at = move |position: usize| order.map_or(position, |order| order[position]);
        let mut first = order.map_or(near, |order| {
            order.partition_point(|&index| {
                let r = &self.relocs[index];
                (r.section, r.offset) < (section, offset)
            })
        });
        // A field has at most eight bytes.
        while first > 0
            && let r = &self.relocs[at(first - 1)]
            && r.section == section
            && r.offset + 7 >= start
        {
            first -= 1;
        }
        (first..self.relocs.len())
            .map(at)
            .take_while(move |&index| {
                let r = &self.relocs[index];
                r.section == section && r.offset < end
            })
            .filter(move |&index| {
                let r = &self.relocs[index];
                r.offset + x86_64::width(r.kind).unwrap_or(8) > start
            })
    }
}

/// The direct forms of the GOT instructions of each unit, by relocation.
#[derive(Default)]
pub(super) struct Direct(Vec<Vec<Patch>>);

/// The new first bytes of the instruction that holds a relocated field.
struct Patch {
    relocation: usize,
    start: usize,
    bytes: [u8; 2],
}

impl Direct {
    /// Rewrite the instructions of these relocations of a unit in `section`,
    /// the bytes of their section.
    pub fn apply(&self, unit: usize, relocations: &std::ops::Range<usize>, section: &mut [u8]) {
        let Some(patches) = self.0.get(unit) else {
            return;
        };
        let first = patches.partition_point(|patch| patch.relocation < relocations.start);
        for patch in &patches[first..] {
            if patch.relocation >= relocations.end {
                break;
            }
            section[patch.start..patch.start + 2].copy_from_slice(&patch.bytes);
        }
    }
}

/// Replace canonical RIP-relative 64-bit MOV loads from the GOT with LEA, and
/// indirect calls and jumps through it with direct ones, for definitions inside
/// this output. Its default layout fits in 512 MiB, so any two section/common
/// addresses are within PC32 reach. Absolute, undefined and imported symbols
/// keep GOT addressing, including undefined weak symbols. The sections keep
/// their bytes: whoever writes them applies the result.
pub(super) fn got<'a>(
    sections: &[Section<'_>],
    units: &mut [Unit<'a>],
    globals: &Globals<'a>,
    imports: &BTreeMap<&'a str, dynamic::Import<'a>>,
) -> Result<Direct> {
    let edits = {
        let selected = selected::Index::on_demand(units, globals, imports);
        super::parallel_map(
            units.iter().enumerate().collect(),
            |(_, unit)| unit.relocs.len(),
            super::gc::RELOCATIONS_PER_WORKER,
            |(ui, unit)| got_edits(sections, units, &selected, ui, unit),
        )
    };
    let edits = edits.into_iter().collect::<Result<Vec<_>>>()?;
    super::parallel_map(
        units.iter_mut().zip(&edits).collect(),
        |(_, edits)| edits.len(),
        super::gc::RELOCATIONS_PER_WORKER,
        |(unit, edits)| {
            for patch in edits {
                unit.relocs[patch.relocation].kind = elf::R_X86_64_PC32;
            }
        },
    );
    Ok(Direct(edits))
}

/// The GOT references of unit `ui` that can be direct, in relocation order.
fn got_edits(
    sections: &[Section<'_>],
    units: &[Unit<'_>],
    selected: &selected::Index<'_>,
    ui: usize,
    unit: &Unit<'_>,
) -> Result<Vec<Patch>> {
    let mut edits = Vec::new();
    let mut next = 0;
    // Only relocations of the same section can overlap.
    for relocs in unit.relocs.chunk_by(|a, b| a.section == b.section) {
        let first = next;
        next += relocs.len();
        let mut fields = None;
        for (at, r) in relocs.iter().enumerate() {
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
                .get_or_insert_with(|| Fields::new(relocs))
                .overlapping(at, start as u64, r.offset + 4)
                .any(|index| index != at)
            {
                continue;
            }
            edits.push(Patch {
                relocation: first + at,
                start,
                bytes,
            });
        }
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
    end: usize,
    call: usize,
    resolver: usize,
}

fn tls_pair(
    unit: &Unit,
    fields: &Fields<'_>,
    sections: &[Section],
    index: usize,
    model: TlsModel,
) -> Option<TlsPair> {
    let r = &unit.relocs[index];
    // The call goes to `__tls_get_addr` or, with -fno-plt, through its GOT slot.
    type Bytes = &'static [u8];
    let (setup, direct, indirect): (Bytes, Bytes, Bytes) = match model {
        TlsModel::GeneralDynamic => (
            &[0x66, 0x48, 0x8d, 0x3d],
            &[0x66, 0x66, 0x48, 0xe8],
            &[0x66, 0x48, 0xff, 0x15],
        ),
        TlsModel::LocalDynamic => (&[0x48, 0x8d, 0x3d], &[0xe8], &[0xff, 0x15]),
    };
    let section = &sections[r.section];
    if r.addend != -4 || section.flags & u64::from(elf::SHF_EXECINSTR) == 0 {
        return None;
    }
    let start = r.offset.checked_sub(setup.len() as u64)?;
    let code = section.data.get(start as usize..)?;
    let rest = code.strip_prefix(setup)?.get(4..)?;
    let through_got = rest.starts_with(indirect);
    let invoke = if through_got { indirect } else { direct };
    let call_offset = r.offset + 4 + invoke.len() as u64;
    let end = call_offset + 4;
    if !rest.starts_with(invoke) || end > section.data.len() as u64 {
        return None;
    }
    // Only the setup and the call may have relocations.
    let mut others = fields
        .overlapping(index, start, end)
        .filter(|&other| other != index);
    let call = others.next().filter(|_| others.next().is_none())?;
    let resolver = &unit.relocs[call];
    let valid = resolver.offset == call_offset
        && resolver.addend == -4
        && match resolver.kind {
            elf::R_X86_64_PLT32 | elf::R_X86_64_PC32 => !through_got,
            elf::R_X86_64_GOTPCREL | elf::R_X86_64_GOTPCRELX | elf::R_X86_64_REX_GOTPCRELX => {
                through_got
            }
            _ => false,
        }
        && unit.symbols.get(&resolver.symbol).is_some_and(|s| {
            s.global() && s.name == "__tls_get_addr" && s.section == SymbolSection::Undefined
        });
    valid.then_some(TlsPair {
        start: start as usize,
        end: end as usize,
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
        let mut consumed = self.relocations.iter().peekable();
        unit.relocs.retain(|_| {
            let keep = consumed.next_if_eq(&&index).is_none();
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
        tls_general(sections, units, &uses, globals)?;
    }
    tls_local(sections, units, &uses);
    Ok(())
}

/// Relax the ABI's padded GD sequence without changing section sizes. Other
/// instruction forms keep their resolver call and ordinary dynamic TLS records.
fn tls_general(
    sections: &mut [Section],
    units: &mut [Unit],
    uses: &[TlsUse],
    globals: &Globals,
) -> Result<()> {
    let imports = BTreeMap::new();
    let selected = selected::Index::on_demand(units, globals, &imports);
    let mut edits = Vec::new();
    for (ui, unit) in units.iter().enumerate().filter(|&(ui, _)| uses[ui].general) {
        let fields = std::cell::OnceCell::new();
        for (ri, r) in unit.relocs.iter().enumerate() {
            if r.kind != elf::R_X86_64_TLSGD {
                continue;
            }
            let fields = fields.get_or_init(|| Fields::new(&unit.relocs));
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
    let pairs = |unit: &Unit| {
        // Descriptor code adds DTPOFF values to the template start instead.
        if unit.symbols.values().any(|s| s.name == TLS_MODULE_BASE) {
            return None;
        }
        let fields = Fields::new(&unit.relocs);
        let relocs = unit.relocs.iter().enumerate();
        let accesses = relocs.filter(|(_, r)| r.kind == elf::R_X86_64_TLSLD);
        let pairs = accesses.map(|(index, _)| {
            tls_pair(unit, &fields, sections, index, TlsModel::LocalDynamic)
                .map(|pair| (index, pair))
        });
        pairs.collect::<Option<Vec<_>>>()
    };
    let users = units.iter_mut().zip(uses).filter(|(_, uses)| uses.local);
    let mut users: Vec<&mut Unit> = users.map(|(unit, _)| unit).collect();
    let pairs = super::parallel_map(
        users.iter().map(|unit| &**unit).collect(),
        |unit| unit.relocs.len(),
        super::SYMBOLS_PER_WORKER,
        pairs,
    );
    let mut relaxed = Vec::new();
    for (unit, pairs) in users.drain(..).zip(pairs) {
        let Some(pairs) = pairs else {
            continue;
        };
        let mut consumed = Consumed::default();
        for (index, pair) in pairs {
            // Padding followed by mov %fs:0,%rax leaves the thread pointer as
            // the base for the converted TPOFF relocations.
            let section = &mut sections[unit.relocs[index].section];
            let code = &mut section.data.to_mut()[pair.start..pair.end];
            let (padding, load) = code.split_at_mut(code.len() - LOAD_THREAD_POINTER.len());
            padding.copy_from_slice(match padding.len() {
                3 => &[0x66, 0x66, 0x90],
                _ => &[0x0f, 0x1f, 0x40, 0x00],
            });
            load.copy_from_slice(&LOAD_THREAD_POINTER);
            consumed.relocations.insert(index);
            consumed.call(&pair);
        }
        relaxed.push((unit, consumed));
    }
    super::parallel_map(
        relaxed,
        |(unit, _)| unit.relocs.len(),
        super::SYMBOLS_PER_WORKER,
        |(unit, consumed)| {
            consumed.remove(unit);
            for r in &mut unit.relocs {
                r.kind = match r.kind {
                    elf::R_X86_64_DTPOFF32 => elf::R_X86_64_TPOFF32,
                    elf::R_X86_64_DTPOFF64 => elf::R_X86_64_TPOFF64,
                    other => other,
                };
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_fields_do_not_depend_on_the_relocation_order() {
        let places = [
            (0, 20, elf::R_X86_64_PC32),
            (1, 0, elf::R_X86_64_64),
            (1, 9, elf::R_X86_64_PC32),
            (1, 13, elf::R_X86_64_PC32),
            (1, 17, elf::R_X86_64_PC32),
            (2, 14, elf::R_X86_64_PC32),
        ];
        for order in [[0, 1, 2, 3, 4, 5], [5, 3, 4, 1, 0, 2]] {
            let relocs = order.map(|i| {
                let (section, offset, kind) = places[i];
                Reloc {
                    section,
                    offset,
                    symbol: 0,
                    kind,
                    addend: 0,
                }
            });
            let fields = Fields::new(&relocs);
            let near = order.iter().position(|&i| i == 3).unwrap();
            let found = |start, end| {
                let found = fields.overlapping(near, start, end);
                found.map(|index| order[index]).collect::<Vec<_>>()
            };
            assert_eq!(found(13, 17), [3]);
            assert_eq!(found(12, 18), [2, 3, 4]);
            assert_eq!(found(8, 17), [2, 3]);
            assert_eq!(found(7, 17), [1, 2, 3]);
        }
    }
}
