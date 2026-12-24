//! Registration-table boundaries and the grouping of sections by output name.
use super::{Result, Section, Unit};
use crate::fx::Map;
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
    // Number the names in the order they appear. Neighbours mostly share one.
    let mut numbers = Map::<&str, u32>::default();
    let mut last = ("", None);
    let mut numbered: Vec<_> = indices
        .into_iter()
        .map(|i| {
            let name = super::output_name(&sections[i].name);
            let number = match last {
                (previous, Some(number)) if previous == name => number,
                _ => {
                    let next = numbers.len() as u32;
                    *numbers.entry(name).or_insert(next)
                }
            };
            last = (name, Some(number));
            (number, i)
        })
        .collect();
    // The sort is stable.
    numbered.sort_by_key(|&(number, _)| number);
    numbered.into_iter().map(|(_, i)| i).collect()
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
    /// The file header.
    Header,
    /// The end of the code.
    CodeEnd,
    /// The end of the initialized data.
    DataEnd,
    /// The start of the zero-filled data, or the end of the initialized data.
    ZeroStart,
    /// The end of the image.
    ImageEnd,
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
        let last = |accept: &dyn Fn(&Section) -> bool| {
            order
                .iter()
                .copied()
                .filter(|&i| !(super::is_tls(&sections[i]) && sections[i].bss))
                .filter(|&i| sections[i].size != 0 && accept(&sections[i]))
                .max_by_key(|&i| sections[i].offset + sections[i].size)
        };
        let (index, stop) = match *self {
            Self::Header => return (None, base),
            Self::CodeEnd => (last(&|s| s.permissions() == 5).unwrap_or(empty), true),
            Self::DataEnd => (last(&|s| !s.bss).unwrap_or(empty), true),
            Self::ZeroStart => order
                .iter()
                .copied()
                .find(|&i| sections[i].bss && !super::is_tls(&sections[i]))
                .map(|i| (i, false))
                .or_else(|| last(&|s| !s.bss).map(|i| (i, true)))
                .unwrap_or((empty, false)),
            Self::ImageEnd => (last(&|_| true).unwrap_or(empty), true),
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
    undefined: &[Vec<usize>],
    dynamic: bool,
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
        .zip(undefined)
        .flat_map(|(unit, undefined)| undefined.iter().map(|si| unit.symbols[si].name))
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
    for (name, bound) in [
        ("__ehdr_start", Bound::Header),
        ("__executable_start", Bound::Header),
        ("etext", Bound::CodeEnd),
        ("_etext", Bound::CodeEnd),
        ("__etext", Bound::CodeEnd),
        ("edata", Bound::DataEnd),
        ("_edata", Bound::DataEnd),
        ("__bss_start", Bound::ZeroStart),
        ("end", Bound::ImageEnd),
        ("_end", Bound::ImageEnd),
    ] {
        if undefined.contains(name) {
            result.insert(name.into(), bound);
        }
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
        // Dynamic output leaves IFUNCs to whoever applies `.rela.dyn`, so
        // startup code finds an empty table.
        (
            super::ifunc::START,
            super::ifunc::END,
            if dynamic {
                object::elf::SHT_NULL
            } else {
                object::elf::SHT_RELA
            },
        ),
    ] {
        for (name, stop) in [(start, false), (end, true)] {
            if undefined.contains(name) {
                result.insert(name.into(), Bound::Array(kind, stop));
            }
        }
    }
    Ok(result)
}
