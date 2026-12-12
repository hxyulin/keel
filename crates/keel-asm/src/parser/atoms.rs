//! Linker atoms and temporary-label ownership. A label at a function's end
//! belongs to that function even when the next function starts at the same
//! offset; retain source order rather than inferring all ownership by address.
use super::data::Location;
use crate::fxhash::FxHashMap;
use crate::{Assembly, Error, RelocationKind};
use bumpalo::Bump;
use std::cell::Cell;

/// Atoms are identified by an index into `names`, so ownership checks
/// compare integers rather than (often long, shared-prefix) names.
pub(super) struct Atoms<'a> {
    arena: &'a Bump,
    names: Vec<&'a str>,
    sections: Vec<Boundaries>,
    /// Labels owned by an atom other than the one at their address. Labels
    /// keep source-order ownership, so only one at a later atom's start (a
    /// function's end label, say) can differ; the rest need no lookup.
    exceptions: FxHashMap<&'a str, u32>,
}

#[derive(Default)]
struct Boundaries {
    /// Layout visits each section's labels in offset order.
    starts: Vec<(u64, u32)>,
    default: Option<u32>,
    /// Recent queries usually refer to the same or an adjacent atom.
    hint: Cell<usize>,
}

impl Boundaries {
    /// The number of atoms starting at or before `offset`.
    fn search(&self, offset: u64) -> usize {
        let starts = &self.starts;
        let hint = self.hint.get();
        let end = if hint > 0 && offset < starts[hint - 1].0 {
            if hint == 1 || starts[hint - 2].0 <= offset {
                hint - 1
            } else {
                starts.partition_point(|&(start, _)| start <= offset)
            }
        } else if hint < starts.len() && starts[hint].0 <= offset {
            if hint + 1 == starts.len() || offset < starts[hint + 1].0 {
                hint + 1
            } else {
                starts.partition_point(|&(start, _)| start <= offset)
            }
        } else {
            return hint;
        };
        self.hint.set(end);
        end
    }

    fn preceding(&self, end: usize) -> Option<u32> {
        if end == 0 {
            self.default
        } else {
            Some(self.starts[end - 1].1)
        }
    }
}

#[derive(Default)]
struct SectionAtoms<'a> {
    offset: u64,
    owner: Option<u32>,
    at_boundary: bool,
    /// Temporary labels at this offset before the next atom starts here.
    leading: Vec<&'a str>,
}

impl<'a> Atoms<'a> {
    pub(super) fn new(
        arena: &'a Bump,
        order: &[(&'a str, Location)],
        bindings: &super::Bindings<'a>,
        labels: &mut super::Labels<'a>,
        prefix: &str,
        enabled: bool,
    ) -> Self {
        let mut result = Self {
            arena,
            names: Vec::new(),
            sections: Vec::new(),
            exceptions: FxHashMap::default(),
        };
        if !enabled {
            return result;
        }
        // Layout only grows each section, including when it interleaves
        // with another section. Assignments insert aliases beside their target.
        // Only labels immediately before an atom at the same offset can have
        // a different source-order owner from the owner at their address.
        let mut sections = Vec::<SectionAtoms<'_>>::new();
        for &(name, location) in order {
            let section = location.section;
            if section >= sections.len() {
                sections.resize_with(section + 1, SectionAtoms::default);
                result
                    .sections
                    .resize_with(section + 1, Boundaries::default);
            }
            let state = &mut sections[section];
            debug_assert!(state.offset <= location.offset);
            if state.offset != location.offset {
                state.offset = location.offset;
                state.at_boundary = false;
                state.leading.clear();
            }
            if bindings.is_temporary(name) {
                if state.owner.is_none() {
                    state.owner = Some(result.default(section, prefix));
                }
                if !state.at_boundary {
                    state.leading.push(name);
                }
            } else if !state.at_boundary {
                if let Some(previous) = state.owner {
                    if location.offset == 0 {
                        // The offset-zero labels already belong to this atom.
                        result.sections[section].default = None;
                    } else {
                        result
                            .exceptions
                            .extend(state.leading.drain(..).map(|name| (name, previous)));
                    }
                }
                let owner = result.names.len() as u32;
                result.names.push(name);
                result.sections[section]
                    .starts
                    .push((location.offset, owner));
                state.owner = Some(owner);
                state.at_boundary = true;
            }
        }
        for (section, boundaries) in result.sections.iter().enumerate() {
            if let Some(atom) = boundaries.default {
                labels.insert(result.names[atom as usize], Location { section, offset: 0 });
            }
        }
        result
    }
    fn default(&mut self, section: usize, prefix: &str) -> u32 {
        if section >= self.sections.len() {
            self.sections.resize_with(section + 1, Boundaries::default);
        }
        *self.sections[section].default.get_or_insert_with(|| {
            self.names.push(
                bumpalo::format!(in self.arena, "ltmp_{}section{}", prefix, section)
                    .into_bump_str(),
            );
            self.names.len() as u32 - 1
        })
    }
    fn owner(&self, name: &str, location: Location) -> Option<u32> {
        let boundaries = self.sections.get(location.section)?;
        let end = boundaries.search(location.offset);
        if end > 0
            && boundaries.starts[end - 1].0 == location.offset
            && let Some(&owner) = self.exceptions.get(name)
        {
            return Some(owner);
        }
        boundaries.preceding(end)
    }
    pub(super) fn same(&self, a: (&str, Location), b: (&str, Location)) -> bool {
        a.1.section == b.1.section && self.owner(a.0, a.1) == self.owner(b.0, b.1)
    }
    pub(super) fn contains(&self, point: Location, target: (&str, Location)) -> bool {
        if point.section != target.1.section {
            return false;
        }
        let Some(boundaries) = self.sections.get(point.section) else {
            return true;
        };
        let end = boundaries.search(point.offset);
        // A target strictly inside the point's atom, as most are, has its
        // owner without another search: no other atom starts there.
        let offset = target.1.offset;
        if end > 0
            && boundaries.starts[end - 1].0 < offset
            && boundaries
                .starts
                .get(end)
                .is_none_or(|&(start, _)| offset < start)
        {
            return true;
        }
        boundaries.preceding(end) == self.owner(target.0, target.1)
    }
    /// Rebase temporary references onto real atom symbols. This preserves
    /// end-label ownership and keeps temporary labels out of ld's atom table.
    pub(super) fn rebase(
        &mut self,
        a: &mut Assembly,
        labels: &mut super::Labels<'a>,
        bindings: &super::Bindings<'a>,
        prefix: &str,
    ) -> Result<(), Error> {
        // Resolve each relocation in place. Debug and unwind references
        // often use unique labels, so a second table of targets costs both
        // lookups and memory without sharing their resolutions.
        let mut target = |name: &str| {
            if !bindings.is_temporary(name) {
                return None;
            }
            let &location = labels.get(name)?;
            let owner = self
                .owner(name, location)
                .unwrap_or_else(|| self.default(location.section, prefix));
            let owner = self.names[owner as usize];
            let base = labels.entry(owner).or_insert(Location {
                section: location.section,
                offset: 0,
            });
            Some((owner, i128::from(location.offset) - i128::from(base.offset)))
        };
        for r in &mut a.relocations {
            // Every defined temporary target can introduce a section's
            // default atom, even when the relocation itself cannot rebase.
            let add = target(&r.symbol);
            let subtract = r.subtract_symbol.as_deref().and_then(&mut target);
            if !matches!(
                r.kind,
                RelocationKind::Unsigned
                    | RelocationKind::Branch26
                    | RelocationKind::Page21
                    | RelocationKind::PageOff12
            ) {
                continue;
            }
            let mut addend = i128::from(r.addend);
            if let Some((name, delta)) = add {
                name.clone_into(&mut r.symbol);
                addend += delta;
            }
            if let Some((name, delta)) = subtract {
                name.clone_into(r.subtract_symbol.as_mut().expect("subtraction symbol"));
                addend -= delta;
            }
            r.addend = i64::try_from(addend)
                .map_err(|_| Error::new(0, "atom relocation addend exceeds 64 bits"))?;
        }
        Ok(())
    }
}
