//! Position-independent executables. The image keeps its link-time addresses;
//! the loader adds the difference between its load address and the first
//! `PT_LOAD` address to every `R_*_RELATIVE` field this plan lists.

use super::{Got, Result, Section, Symbol, SymbolSection, TLS_MODULE_BASE, Unit, selected};
use std::collections::BTreeSet;

/// The words that hold link-time addresses of the image itself.
#[derive(Default)]
pub(super) struct Plan {
    /// The input relocations of each unit, in ascending order.
    relocations: Vec<Vec<usize>>,
    /// GOT slots of definitions in the image, as their `Got::slots` keys.
    pub slots: BTreeSet<(usize, usize)>,
}

impl Plan {
    pub fn count(&self) -> usize {
        self.relocations.iter().map(Vec::len).sum::<usize>() + self.slots.len()
    }

    /// Whether relocation `ri` of unit `ui` needs `R_*_RELATIVE`.
    pub fn contains(&self, ui: usize, ri: usize) -> bool {
        let unit = self.relocations.get(ui);
        unit.is_some_and(|relocations| relocations.binary_search(&ri).is_ok())
    }
}

pub(super) fn relative_type(arm: bool) -> u32 {
    if arm {
        object::elf::R_AARCH64_RELATIVE
    } else {
        object::elf::R_X86_64_RELATIVE
    }
}

/// Whether the address of `s` moves with the image. Absolute symbols, TLS
/// offsets and undefined weak references (zero) do not.
fn moves(s: &Symbol, linker_symbol: &dyn Fn(&str) -> bool) -> bool {
    match s.section {
        SymbolSection::Absolute => false,
        SymbolSection::Undefined => {
            s.global() && linker_symbol(s.name) && s.name != TLS_MODULE_BASE
        }
        SymbolSection::Common => true,
        SymbolSection::Section(_) => s.info & 15 != object::elf::STT_TLS,
        _ => false,
    }
}

/// Lists the relocations and GOT slots that need `R_*_RELATIVE`, and rejects
/// absolute references that the loader cannot relocate: 32-bit and shorter
/// absolute fields, and 64-bit ones in read-only sections.
pub(super) fn plan(
    units: &[Unit],
    sections: &[Section],
    selected: &selected::Index<'_>,
    got: &Got,
    copied: &BTreeSet<&str>,
    linker_symbol: &(dyn Fn(&str) -> bool + Sync),
    arm: bool,
) -> Result<Plan> {
    let words = |(ui, u): (usize, &Unit)| -> Result<Vec<usize>> {
        let mut words = Vec::new();
        for (ri, r) in selected.special(ui, u) {
            let selection = selected.get(ui, r.symbol)?;
            // Copied imported data lives in the image's `.dynbss`.
            let moving = match selection.import {
                Some(name) => copied.contains(name),
                None => moves(selection.definition, linker_symbol),
            };
            if !moving {
                continue;
            }
            let (word, narrow) = if arm {
                (r.kind == 257, matches!(r.kind, 258 | 259 | 263..=270))
            } else {
                (r.kind == 1, matches!(r.kind, 10 | 11 | 12 | 14))
            };
            let section = &sections[r.section];
            if narrow || (word && section.flags & 1 == 0) {
                // Section symbols, such as those of string literals, have no name.
                let target = match selection.definition.section {
                    SymbolSection::Section(index) if selection.definition.name.is_empty() => units
                        [selection.key.0]
                        .sections
                        .get(&index.0)
                        .map_or("", |&out| &*sections[out].name),
                    _ => selection.definition.name,
                };
                return Err(format!(
                    "{}: relocation {} against `{target}` in `{}` cannot be used in a position-independent executable; compile with -fPIE or link with -no-pie",
                    u.name, r.kind, section.name
                )
                .into());
            }
            if word {
                words.push(ri);
            }
        }
        Ok(words)
    };
    let mut plan = Plan {
        relocations: super::parallel_map(
            units.iter().enumerate().collect(),
            |(_, unit)| unit.relocs.len(),
            super::gc::RELOCATIONS_PER_WORKER,
            words,
        )
        .into_iter()
        .collect::<Result<_>>()?,
        slots: BTreeSet::new(),
    };
    for &key in got.slots.keys() {
        let definition = selected.get(key.0, key.1)?.definition;
        if moves(definition, linker_symbol) {
            plan.slots.insert(key);
        }
    }
    Ok(plan)
}
