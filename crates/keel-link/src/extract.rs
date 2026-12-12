//! Fixed-point Mach-O archive extraction over eagerly validated members.
use crate::read::{Object, Symbol};
use std::collections::{BTreeSet, HashMap, HashSet};

fn definition(s: &Symbol) -> bool {
    s.kind & 1 != 0 && s.kind & 0xe != 0
}

/// A definition in a section without instructions. Like ld64, only these
/// replace a tentative (common) definition from an archive.
fn data_definition(o: &Object, s: &Symbol) -> bool {
    definition(s)
        && s.kind & 0xe == 0xe
        && o.sections
            .get(s.section.wrapping_sub(1))
            .is_some_and(|section| section.flags & 0x8000_0400 == 0)
}

fn name_length_bit(name: &str) -> u64 {
    // Keep a single bucket for longer spellings.
    1 << name.len().min(63)
}

/// Selection state. Only names some member defines can pull a member, so
/// the sets track just those names: a link with large objects and small
/// archives does not index every object's symbols.
struct Resolution<'a, 'o> {
    /// Names defined outside the link, which members never provide.
    outside: &'o mut dyn FnMut(&str) -> bool,
    defined: HashSet<&'a str>,
    needed: HashSet<&'a str>,
    /// Names that only commons define so far.
    tentative: HashSet<&'a str>,
    providers: HashMap<&'a str, usize>,
    provider_lengths: u64,
    ready: BTreeSet<usize>,
    data_providers: HashMap<&'a str, usize>,
    ready_data: BTreeSet<usize>,
}

impl<'a, 'o> Resolution<'a, 'o> {
    fn new(outside: &'o mut dyn FnMut(&str) -> bool) -> Self {
        Self {
            outside,
            defined: HashSet::new(),
            needed: HashSet::new(),
            tentative: HashSet::new(),
            providers: HashMap::new(),
            provider_lengths: 0,
            ready: BTreeSet::new(),
            data_providers: HashMap::new(),
            ready_data: BTreeSet::new(),
        }
    }

    /// Index the members' definitions. Only the earliest defining member is
    /// needed: whenever its name is needed, it is eligible. If already
    /// included, its definition would have satisfied that name permanently.
    /// A later provider can still be pulled by another name; weak/strong
    /// precedence and duplicates remain prepare's responsibility. Commons
    /// cannot pull a member, even though included commons satisfy names.
    fn index(&mut self, members: &'a [Object<'_>]) {
        for (index, member) in members.iter().enumerate() {
            for s in member.symbols.iter().filter(|s| definition(s)) {
                self.provider_lengths |= name_length_bit(&s.name);
                self.providers.entry(&s.name).or_insert(index);
                if data_definition(member, s) {
                    self.data_providers.entry(&s.name).or_insert(index);
                }
            }
        }
    }

    fn need(&mut self, name: &'a str) {
        let Some(&index) = self.providers.get(name) else {
            return;
        };
        if !self.defined.contains(name)
            && !self.needed.contains(name)
            && !(self.outside)(name)
            && self.needed.insert(name)
        {
            self.ready.insert(index);
        }
    }

    fn include(&mut self, object: &'a Object<'_>) {
        // Definitions only accumulate, so previously satisfied references never
        // become unresolved again. Commons and weak definitions satisfy names
        // here; their precedence and duplicate diagnostics belong to prepare.
        for s in &object.symbols {
            // A small native archive may only provide short C names. Avoid
            // hashing every name in the objects that do most of the linking.
            if self.provider_lengths & name_length_bit(&s.name) == 0 {
                continue;
            }
            if s.kind & 1 != 0 && (s.kind & 0xe != 0 || s.value != 0) {
                // Data providers are providers too.
                if !self.providers.contains_key(s.name.as_ref()) {
                    continue;
                }
                let new = self.defined.insert(&s.name);
                self.needed.remove(s.name.as_ref());
                if s.kind & 0xe != 0 {
                    self.tentative.remove(s.name.as_ref());
                } else if new {
                    self.tentative.insert(&s.name);
                    if let Some(&index) = self.data_providers.get(s.name.as_ref()) {
                        self.ready_data.insert(index);
                    }
                }
            } else if s.kind & 0xe == 0 && s.value == 0 {
                self.need(&s.name);
            }
        }
    }

    fn wants(&self, member: &Object) -> bool {
        member
            .symbols
            .iter()
            .any(|s| definition(s) && self.needed.contains(s.name.as_ref()))
    }

    fn wants_data(&self, member: &Object) -> bool {
        !self.tentative.is_empty()
            && member
                .symbols
                .iter()
                .any(|s| self.tentative.contains(s.name.as_ref()) && data_definition(member, s))
    }
}

/// Members selected to a fixed point. An executable also needs `_main`.
#[cfg(test)]
fn selection(objects: &[Object], members: &[Object], executable: bool) -> Vec<usize> {
    selection_outside(objects, members, executable, &mut |_| false)
}

/// [`selection`], where `outside` names are already defined.
fn selection_outside(
    objects: &[Object],
    members: &[Object],
    executable: bool,
    outside: &mut dyn FnMut(&str) -> bool,
) -> Vec<usize> {
    let mut resolution = Resolution::new(outside);
    resolution.index(members);
    if executable {
        resolution.need("_main");
    }
    for object in objects {
        resolution.include(object);
    }
    if resolution.needed.is_empty() && resolution.tentative.is_empty() {
        return Vec::new();
    }
    if members.len() == 1 {
        // With no remaining members, newly introduced needs cannot pull anything
        // else. The selected object still reaches prepare, including its errors.
        return if resolution.wants(&members[0]) || resolution.wants_data(&members[0]) {
            vec![0]
        } else {
            Vec::new()
        };
    }
    // The index comes from parsed symbols, never from the archive's index.
    let mut selected = Vec::new();
    let mut included = vec![false; members.len()];
    loop {
        // Undefined names come first. A common may then find its definition in
        // a member that was needed anyway.
        let (index, data) = if let Some(index) = resolution.ready.pop_first() {
            (index, false)
        } else if let Some(index) = resolution.ready_data.pop_first() {
            (index, true)
        } else {
            break;
        };
        let member = &members[index];
        // A newly included object can satisfy other pending candidates. Recheck
        // them and always choose the earliest still-needed unselected member,
        // including when a later member introduces a dependency on an earlier
        // archive. This is the original ordered fixed point, not a FIFO queue.
        let wanted = if data {
            resolution.wants_data(member)
        } else {
            resolution.wants(member)
        };
        if included[index] || !wanted {
            continue;
        }
        included[index] = true;
        selected.push(index);
        resolution.include(member);
    }
    selected
}

pub(crate) fn archives<'a>(
    objects: &mut Vec<Object<'a>>,
    members: Vec<Object<'a>>,
    bodies: Vec<&[u8]>,
    retain_debug: bool,
    executable: bool,
    outside: &mut dyn FnMut(&str) -> bool,
) -> crate::Result<()> {
    if members.is_empty() {
        return Ok(());
    }
    let selected = selection_outside(objects, &members, executable, outside);
    // Selection uses validated summaries only. Materialize selected members in
    // the same fixed-point order; unused section bytes, relocation arrays and
    // debug snapshots never need owned copies. Caller keeps input bytes stable.
    let mut members: Vec<_> = members.into_iter().map(Some).collect();
    for index in selected {
        let mut member = members[index].take().unwrap();
        member
            .materialize(bodies[index], retain_debug)
            .map_err(|e| format!("{}: {e}", member.name))?;
        objects.push(member);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(name: &str, symbols: &[(&str, u8, u16, u64)]) -> Object<'static> {
        Object {
            name: name.into(),
            sections: Vec::new(),
            unwind: Vec::new(),
            symbols: symbols
                .iter()
                .map(|&(name, kind, desc, value)| Symbol {
                    name: name.to_owned().into(),
                    kind,
                    section: 0,
                    desc,
                    value,
                })
                .collect(),
            minimum: 11 << 16,
            debug_bytes: None,
            subsections: false,
        }
    }

    // Keep the old full-set algorithm as an independent ordering oracle. The
    // generated graphs exercise interactions beyond the named image fixtures.
    fn original(objects: &[Object], members: &[Object]) -> Vec<usize> {
        let mut objects: Vec<_> = objects.iter().collect();
        let mut remaining: Vec<_> = members.iter().enumerate().collect();
        let mut selected = Vec::new();
        loop {
            let defined: BTreeSet<_> = objects
                .iter()
                .flat_map(|o| &o.symbols)
                .filter(|s| s.kind & 1 != 0 && (s.kind & 0xe != 0 || s.value != 0))
                .map(|s| s.name.as_ref())
                .collect();
            let needed: BTreeSet<_> = objects
                .iter()
                .flat_map(|o| &o.symbols)
                .filter(|s| s.kind & 0xe == 0 && s.value == 0 && !defined.contains(s.name.as_ref()))
                .map(|s| s.name.as_ref())
                .chain((!defined.contains("_main")).then_some("_main"))
                .collect();
            let Some(index) = remaining.iter().position(|(_, o)| {
                o.symbols.iter().any(|s| {
                    s.kind & 1 != 0 && s.kind & 0xe != 0 && needed.contains(s.name.as_ref())
                })
            }) else {
                return selected;
            };
            let (index, member) = remaining.remove(index);
            selected.push(index);
            objects.push(member);
        }
    }

    #[test]
    fn archive_selection_checks_full_names_with_the_same_length_bucket() {
        let first = "_first".repeat(15);
        let wanted = "_wanted".repeat(15);
        let caller = object("caller", &[(&wanted, 1, 0, 0)]);
        let members = [
            object("unrelated", &[(&first, 15, 0, 0)]),
            object("selected", &[(&wanted, 15, 0, 0)]),
        ];
        assert_eq!(selection(&[caller], &members, false), [1]);
    }

    #[test]
    fn no_demand_and_single_member_preserve_roots_and_current_predicate() {
        let main = object("main", &[("_main", 15, 0, 0)]);
        let entry = object("entry", &[("_main", 15, 0, 0), ("_missing", 1, 0, 0)]);
        assert_eq!(selection(&[], &[entry], true), vec![0]);
        let unused = object("unused", &[("_main", 15, 0, 0)]);
        assert!(selection(&[main], &[unused], true).is_empty());

        for direct_kind in 0..=255 {
            for provider_kind in 0..=255 {
                for direct_value in [0, 8] {
                    for provider_value in [0, 8] {
                        let objects = [object(
                            "ordinary",
                            &[("_main", 15, 0, 0), ("_f", direct_kind, 0x40, direct_value)],
                        )];
                        let members = [object(
                            "member",
                            &[("_f", provider_kind, 0x80, provider_value), ("_g", 1, 0, 0)],
                        )];
                        assert_eq!(
                            selection(&objects, &members, true),
                            original(&objects, &members),
                            "kinds={direct_kind}/{provider_kind}, values={direct_value}/{provider_value}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn earliest_provider_retains_forced_later_definitions_and_backward_needs() {
        let objects = [object(
            "main",
            &[("_main", 15, 0, 0), ("_f", 1, 0x40, 0), ("_g", 1, 0, 0)],
        )];
        let members = [
            object("backward", &[("_back", 15, 0, 0)]),
            object("common", &[("_f", 1, 0, 8)]),
            object("local", &[("_f", 14, 0, 0)]),
            object("weak-private", &[("_f", 31, 0x80, 0), ("_f", 31, 0x80, 0)]),
            object(
                "forced-strong",
                &[("_f", 15, 0, 0), ("_g", 15, 0, 0), ("_back", 1, 0, 0)],
            ),
        ];
        assert_eq!(selection(&objects, &members, true), vec![3, 4, 0]);
        assert_eq!(
            selection(&objects, &members, true),
            original(&objects, &members)
        );
    }

    #[test]
    fn generated_symbol_graphs_preserve_original_extraction_sequence() {
        let mut seed = 0x6b65656cu64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 32) as usize
        };
        for case in 0..10_000 {
            let direct = next() % 4;
            let count = direct + next() % 12;
            let objects: Vec<_> = (0..count)
                .map(|index| Object {
                    name: index.to_string(),
                    sections: Vec::new(),
                    unwind: Vec::new(),
                    symbols: (0..next() % 10)
                        .map(|_| {
                            let name = match next() % 9 {
                                0 => "_main".into(),
                                n => format!("_s{n}"),
                            };
                            // Undefined, weak undefined, common, private common,
                            // strong/weak/private section, absolute, local.
                            let (kind, desc, value) = match next() % 9 {
                                0 => (1, 0, 0),
                                1 => (1, 0x40, 0),
                                2 => (1, 0, 8),
                                3 => (0x11, 0, 16),
                                4 => (0xf, 0, 0),
                                5 => (0xf, 0x80, 0),
                                6 => (0x1f, 0, 0),
                                7 => (3, 0, 7),
                                _ => (0xe, 0, 0),
                            };
                            Symbol {
                                name: name.into(),
                                kind,
                                section: 0,
                                desc,
                                value,
                            }
                        })
                        .collect(),
                    minimum: 11 << 16,
                    debug_bytes: None,
                    subsections: false,
                })
                .collect();
            let (objects, members) = objects.split_at(direct);
            assert_eq!(
                selection(objects, members, true),
                original(objects, members),
                "case {case}"
            );
        }
    }
}
