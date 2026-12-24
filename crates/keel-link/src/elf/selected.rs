//! Immutable post-GC symbol selection. This never evaluates symbol addresses:
//! omitted sections and unresolved locals must still fail at their original use.
use super::{Reloc, Symbol, Unit, aarch64, dynamic, tls};
use crate::Result;
use object::SymbolSection;
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
pub(super) struct Selection<'a> {
    pub key: (usize, usize),
    pub definition: &'a Symbol<'a>,
    // Import eligibility belongs to the original symbol, not its selected
    // definition. In particular, same-named locals must never become imports.
    pub import: Option<&'a str>,
}

/// Whether a relocation is only a PC-relative reference to its target.
fn ordinary(kind: u32, arm: bool) -> bool {
    use object::elf;
    if arm {
        matches!(
            kind,
            elf::R_AARCH64_CALL26
                | elf::R_AARCH64_JUMP26
                | elf::R_AARCH64_ADR_PREL_PG_HI21
                | elf::R_AARCH64_PREL32
        )
    } else {
        matches!(kind, elf::R_X86_64_PC32 | elf::R_X86_64_PLT32)
    }
}

/// Whether a relocation loads through a GOT slot that holds an address, not a
/// TLS offset.
pub(super) fn uses_got(kind: u32, arm: bool) -> bool {
    if arm {
        aarch64::got(kind)
    } else {
        matches!(
            kind,
            object::elf::R_X86_64_GOTPCREL
                | object::elf::R_X86_64_GOTPCRELX
                | object::elf::R_X86_64_REX_GOTPCRELX
        )
    }
}

pub(super) struct Index<'a> {
    units: &'a [Unit<'a>],
    globals: &'a super::Globals<'a>,
    imports: &'a BTreeMap<&'a str, dynamic::Import<'a>>,
    /// Whether another module can replace a definition, so that a defined name
    /// can be an import.
    replaceable: bool,
    dense: Vec<Vec<Option<Selection<'a>>>>,
    special: Vec<Special>,
}

/// The relocations of a unit that the GOT, TLS, import and PIE plans look at.
/// The others are PC-relative references to code or data in the output, which
/// are most of an input.
#[derive(Clone, Default)]
struct Special {
    all: Vec<u32>,
    /// Those that refer to an import.
    imported: Vec<u32>,
    /// Those that may need a GOT slot.
    slots: Vec<u32>,
    /// Whether one refers to a missing symbol or a consumed section.
    invalid: bool,
}

impl<'a> Index<'a> {
    pub fn new(
        units: &'a [Unit<'a>],
        globals: &'a super::Globals<'a>,
        imports: &'a BTreeMap<&'a str, dynamic::Import<'a>>,
        arm: bool,
    ) -> Self {
        let mut index = Self {
            units,
            globals,
            imports,
            replaceable: imports.values().any(|import| import.defined),
            dense: Vec::new(),
            special: Vec::new(),
        };
        const RELOCATIONS_PER_WORKER: usize = 1 << 15;
        let parts = super::parallel_map(
            units.iter().enumerate().collect(),
            |(_, unit)| unit.relocs.len(),
            RELOCATIONS_PER_WORKER,
            |(ui, unit)| index.unit(ui, unit, arm),
        );
        (index.dense, index.special) = parts.into_iter().unzip();
        index
    }

    /// An index that selects each symbol when asked, for few lookups. It knows
    /// no special relocations.
    pub fn on_demand(
        units: &'a [Unit<'a>],
        globals: &'a super::Globals<'a>,
        imports: &'a BTreeMap<&'a str, dynamic::Import<'a>>,
    ) -> Self {
        Self {
            units,
            globals,
            imports,
            replaceable: imports.values().any(|import| import.defined),
            dense: vec![Vec::new(); units.len()],
            special: vec![Special::default(); units.len()],
        }
    }

    /// The selections of a unit's symbols and its special relocations.
    fn unit(
        &self,
        ui: usize,
        unit: &'a Unit<'a>,
        arm: bool,
    ) -> (Vec<Option<Selection<'a>>>, Special) {
        // Symbol indices are dense, so the cache is bounded by the input
        // symbol table. Units without relocations select on demand.
        if unit.relocs.is_empty() {
            return Default::default();
        }
        let mut dense = vec![None; unit.symbols.bound()];
        let mut plain = vec![false; dense.len()];
        for (si, symbol) in unit.symbols.iter() {
            let selection = self.select(ui, si, symbol);
            plain[si] = self.plain(&selection);
            dense[si] = Some(selection);
        }
        let mut special = Special::default();
        for (ri, r) in unit.relocs.iter().enumerate() {
            let plain = plain.get(r.symbol).copied().unwrap_or(false);
            if plain && ordinary(r.kind, arm) {
                continue;
            }
            special.all.push(ri as u32);
            if tls::model(r.kind, arm).is_some() || uses_got(r.kind, arm) {
                special.slots.push(ri as u32);
            }
            if plain {
                continue;
            }
            match dense.get(r.symbol).and_then(Option::as_ref) {
                Some(selection) => {
                    if selection.import.is_some() {
                        special.imported.push(ri as u32);
                    }
                    special.invalid |= self.consumed(selection);
                }
                None => special.invalid = true,
            }
        }
        (dense, special)
    }

    fn select(&self, ui: usize, si: usize, symbol: &'a Symbol<'a>) -> Selection<'a> {
        let key = symbol.global_definition(self.globals).unwrap_or((ui, si));
        Selection {
            key,
            definition: if key == (ui, si) {
                symbol
            } else {
                &self.units[key.0].symbols[&key.1]
            },
            import: (symbol.global()
                && (key == (ui, si) || self.replaceable)
                && self.imports.contains_key(symbol.name))
            .then_some(symbol.name),
        }
    }

    /// Whether a direct reference to `selection` needs no planning: it is a
    /// definition in a section that note parsing did not consume.
    fn plain(&self, selection: &Selection<'_>) -> bool {
        selection.import.is_none()
            && matches!(selection.definition.section, SymbolSection::Section(_))
            && !self.consumed(selection)
    }

    fn consumed(&self, selection: &Selection<'_>) -> bool {
        matches!(selection.definition.section, SymbolSection::Section(i)
            if self.units[selection.key.0].consumed_properties.contains(&i.0))
    }

    /// The special relocations of a unit, with their indices. See [`Special`].
    pub fn special<'b>(
        &'b self,
        ui: usize,
        unit: &'b Unit<'_>,
    ) -> impl Iterator<Item = (usize, &'b Reloc)> {
        let special = self.special[ui].all.iter();
        special.map(|&ri| (ri as usize, &unit.relocs[ri as usize]))
    }

    /// The special relocations that refer to an import.
    pub fn imported<'b>(
        &'b self,
        ui: usize,
        unit: &'b Unit<'_>,
    ) -> impl Iterator<Item = &'b Reloc> {
        let imported = self.special[ui].imported.iter();
        imported.map(|&ri| &unit.relocs[ri as usize])
    }

    /// The special relocations that may need a GOT slot.
    pub fn slots<'b>(&'b self, ui: usize, unit: &'b Unit<'_>) -> impl Iterator<Item = &'b Reloc> {
        let slots = self.special[ui].slots.iter();
        slots.map(|&ri| &unit.relocs[ri as usize])
    }

    /// Whether a special relocation of a unit refers to a missing symbol or a
    /// section that note parsing consumed.
    pub fn has_invalid(&self, ui: usize) -> bool {
        self.special[ui].invalid
    }

    pub fn get(&self, ui: usize, si: usize) -> Result<Selection<'a>> {
        let dense = &self.dense[ui];
        if !dense.is_empty() {
            return dense
                .get(si)
                .copied()
                .flatten()
                .ok_or_else(|| "relocation references an invalid symbol index".into());
        }
        let symbol = self.units[ui]
            .symbols
            .get(&si)
            .ok_or("relocation references an invalid symbol index")?;
        Ok(self.select(ui, si, symbol))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::elf::slots::Slots;
    use std::collections::BTreeSet;

    fn symbol(name: &'static str, info: u8, section: SymbolSection) -> Symbol<'static> {
        Symbol {
            name,
            section,
            value: 0,
            size: 0,
            info,
            other: 0,
            id: crate::elf::UNBOUND,
        }
    }

    fn unit(symbols: Slots<Symbol<'static>>) -> Unit<'static> {
        Unit {
            name: "fixture.o".into(),
            sections: Slots::default(),
            symbols,
            // Construction uses only the presence of relocations, never their
            // raw symbol indices or validity.
            relocs: vec![super::super::Reloc {
                section: 0,
                offset: 0,
                symbol: usize::MAX,
                kind: 1,
                addend: 0,
            }],
            consumed_properties: BTreeSet::new(),
            groups: BTreeMap::new(),
            debug: Vec::new(),
            linked: Vec::new(),
        }
    }

    #[test]
    fn holes_and_out_of_range_indices_are_invalid_and_stay_lazy() {
        let units = [
            unit(Slots::from_iter([
                (
                    1,
                    symbol(
                        "omitted",
                        0,
                        SymbolSection::Section(object::SectionIndex(99)),
                    ),
                ),
                (3, symbol("unresolved", 0, SymbolSection::Undefined)),
            ])),
            unit(Slots::from_iter([(
                1,
                symbol("small", 0, SymbolSection::Absolute),
            )])),
        ];
        let globals = crate::elf::Globals::default();
        let imports = BTreeMap::new();
        let index = Index::new(&units, &globals, &imports, false);
        assert_eq!(index.dense[0].len(), 4);
        for (ui, si) in [(0, 0), (0, 2), (0, 4), (0, usize::MAX), (1, 0), (1, 2)] {
            assert_eq!(
                index.get(ui, si).err().unwrap(),
                "relocation references an invalid symbol index"
            );
        }
        for (ui, si) in [(0, 1), (0, 3), (1, 1)] {
            let selection = index.get(ui, si).unwrap();
            assert_eq!(selection.key, (ui, si));
            assert!(std::ptr::eq(selection.definition, &units[ui].symbols[&si]));
        }
    }

    #[test]
    fn selected_definitions_and_imports_preserve_original_local_identity() {
        for relocations in [true, false] {
            let mut units = [
                unit(Slots::from_iter([
                    (0, symbol("same", 0x20, SymbolSection::Undefined)),
                    (1, symbol("same", 0, SymbolSection::Absolute)),
                    (2, symbol("external", 0x20, SymbolSection::Undefined)),
                    (3, symbol("external", 0, SymbolSection::Absolute)),
                ])),
                unit(Slots::from_iter([(
                    0,
                    symbol("same", 0x10, SymbolSection::Common),
                )])),
            ];
            let globals = crate::elf::Globals::from_iter([("same", (1, 0))]);
            let imports = BTreeMap::from([(
                "external",
                dynamic::Import {
                    index: 1,
                    kind: 0,
                    weak: true,
                    library: None,
                    version: None,
                    defined: false,
                    slot: true,
                    stub: true,
                    slot_offset: None,
                    canonical: false,
                    stub_offset: None,
                    copy: None,
                },
            )]);
            if !relocations {
                // Units without relocations select on demand.
                units[0].relocs.clear();
            }
            let index = Index::new(&units, &globals, &imports, false);
            assert_eq!(index.dense[0].is_empty(), !relocations);
            assert_eq!(index.get(0, 0).unwrap().key, (1, 0));
            assert!(std::ptr::eq(
                index.get(0, 0).unwrap().definition,
                &units[1].symbols[&0]
            ));
            assert_eq!(index.get(0, 1).unwrap().key, (0, 1));
            assert_eq!(index.get(0, 2).unwrap().import, Some("external"));
            assert_eq!(index.get(0, 3).unwrap().import, None);
        }
    }
}
