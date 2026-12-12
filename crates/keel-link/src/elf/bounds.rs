//! Registration-table boundaries and the grouping of sections by output name.
use super::{Result, Section, Unit};
use object::SymbolSection;
use std::collections::{BTreeMap, BTreeSet};

fn identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}
pub(super) fn ordinary(s: &Section) -> bool {
    identifier(&s.name) && matches!(s.kind, 1 | 8)
}

/// Gather sections that share an output section name (see
/// [`super::output_name`]) at the first one's position, preserving input
/// order within a name. All indices, symbols and relocations still refer to
/// their original section.
pub(super) fn order(sections: &[Section], indices: Vec<usize>) -> Vec<usize> {
    let mut groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for &i in &indices {
        groups
            .entry(super::output_name(&sections[i].name))
            .or_default()
            .push(i);
    }
    let mut result = Vec::with_capacity(indices.len());
    for i in indices {
        if let Some(members) = groups.remove(super::output_name(&sections[i].name)) {
            result.extend(members);
        }
    }
    result
}

/// An output group's start observes the strongest contribution alignment.
/// Do not round its end, or alter individual input section headers.
pub(super) fn alignments(sections: &[Section]) -> BTreeMap<usize, u64> {
    let mut groups: BTreeMap<&str, (usize, u64)> = BTreeMap::new();
    for (i, s) in sections.iter().enumerate().filter(|(_, s)| ordinary(s)) {
        let entry = groups.entry(&s.name).or_insert((i, 1));
        entry.1 = entry.1.max(s.align);
    }
    groups.into_values().collect()
}

pub(super) enum Bound {
    Section(usize, bool),
    /// The first and last array contributions depend on layout priority.
    Array(u32, bool),
    Header,
}

pub(super) type Symbols = BTreeMap<String, Bound>;

impl Bound {
    /// Return the output section and address. An empty range uses one
    /// aligned address for both ends, even if the section is absent.
    pub fn place(
        &self,
        sections: &[Section],
        order: &[usize],
        empty: usize,
        base: u64,
    ) -> (Option<usize>, u64) {
        let (index, stop) = match *self {
            Self::Header => return (None, base),
            Self::Section(index, stop) => (index, stop),
            Self::Array(kind, stop) => {
                let mut members = order
                    .iter()
                    .copied()
                    .filter(|&i| sections[i].kind == kind && sections[i].size != 0);
                match if stop {
                    members.next_back()
                } else {
                    members.next()
                } {
                    Some(index) => (index, stop),
                    None => (empty, false),
                }
            }
        };
        let section = &sections[index];
        (
            Some(index),
            base + section.offset + if stop { section.size } else { 0 },
        )
    }
}

pub(super) fn symbols(
    sections: &[Section],
    units: &[Unit],
    globals: &super::Globals,
    static_x86: bool,
) -> Result<Symbols> {
    let mut groups: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for (i, s) in sections.iter().enumerate().filter(|(_, s)| ordinary(s)) {
        let span = groups.entry(&s.name).or_insert((i, i));
        let first = &sections[span.0];
        let retain = u64::from(object::elf::SHF_GNU_RETAIN);
        if (first.flags ^ s.flags) & !retain != 0 || first.kind != s.kind {
            return Err(format!(
                "incompatible registration section contributions for {}",
                s.name
            )
            .into());
        }
        span.1 = i;
    }
    let undefined: BTreeSet<_> = units
        .iter()
        .flat_map(|u| u.symbols.values())
        .filter(|s| {
            s.global() && s.section == SymbolSection::Undefined && !globals.contains_key(&s.name)
        })
        .map(|s| s.name)
        .collect();
    let mut result = BTreeMap::new();
    for (name, (first, last)) in groups {
        for (prefix, index, stop) in [("__start_", first, false), ("__stop_", last, true)] {
            let symbol = format!("{prefix}{name}");
            if undefined.contains(symbol.as_str()) {
                result.insert(symbol, Bound::Section(index, stop));
            }
        }
    }
    if static_x86 {
        if undefined.contains("__ehdr_start") {
            result.insert("__ehdr_start".into(), Bound::Header);
        }
        for (start, end, kind) in [
            (
                "__preinit_array_start",
                "__preinit_array_end",
                object::elf::SHT_PREINIT_ARRAY,
            ),
            (
                "__init_array_start",
                "__init_array_end",
                object::elf::SHT_INIT_ARRAY,
            ),
            (
                "__fini_array_start",
                "__fini_array_end",
                object::elf::SHT_FINI_ARRAY,
            ),
            (
                super::ifunc::START,
                super::ifunc::END,
                object::elf::SHT_RELA,
            ),
        ] {
            for (name, stop) in [(start, false), (end, true)] {
                if undefined.contains(name) {
                    result.insert(name.into(), Bound::Array(kind, stop));
                }
            }
        }
    }
    Ok(result)
}
