//! Fixed-point Mach-O archive extraction over indexed (lazy) and unindexed members.
use super::read::{Archive, ArchiveMember, Object, Symbol};
use crate::Result;
use crate::fx::{Map, Set};
use std::borrow::Cow;
use std::collections::BTreeSet;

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

/// Candidate archive member indices for one symbol name, kept in ascending
/// archive-member order without heap allocation for the common single-provider
/// case.
enum ProviderList {
    One(usize),
    Many(Vec<usize>),
}

impl ProviderList {
    fn push(&mut self, index: usize) {
        match self {
            Self::One(first) => {
                if *first != index {
                    *self = Self::Many(vec![*first, index]);
                }
            }
            Self::Many(list) => list.push(index),
        }
    }

    fn normalize(&mut self) {
        if let Self::Many(list) = self {
            list.sort_unstable();
            list.dedup();
            if list.len() == 1 {
                *self = Self::One(list[0]);
            }
        }
    }

    fn first_after(&self, min_exclusive: Option<usize>, included: &[bool]) -> Option<usize> {
        match self {
            Self::One(idx) => {
                (min_exclusive.is_none_or(|m| *idx > m) && !included[*idx]).then_some(*idx)
            }
            Self::Many(list) => {
                let start = match min_exclusive {
                    Some(m) => list.partition_point(|&i| i <= m),
                    None => 0,
                };
                list[start..].iter().copied().find(|&i| !included[i])
            }
        }
    }
}

fn add_provider<'a>(map: &mut Map<&'a str, ProviderList>, name: &'a str, index: usize) {
    map.entry(name)
        .and_modify(|list| list.push(index))
        .or_insert(ProviderList::One(index));
}

/// Selection state. Only names some member defines (or indexes) can pull a
/// member, so the sets track just those names: a link with large objects and
/// small archives does not index every object's symbols.
struct Resolution<'a, 'o> {
    /// Names defined outside the link, which members never provide.
    outside: &'o mut dyn FnMut(&str) -> bool,
    defined: Set<&'a str>,
    needed: Set<&'a str>,
    /// Names that only commons define so far.
    tentative: Set<&'a str>,
    providers: Map<&'a str, ProviderList>,
    provider_lengths: u64,
    ready: BTreeSet<usize>,
    waiting_needed: Map<usize, Vec<&'a str>>,
    data_providers: Map<&'a str, ProviderList>,
    ready_data: BTreeSet<usize>,
    waiting_data: Map<usize, Vec<&'a str>>,
}

impl<'a, 'o> Resolution<'a, 'o> {
    fn new(outside: &'o mut dyn FnMut(&str) -> bool) -> Self {
        Self {
            outside,
            defined: Set::default(),
            needed: Set::default(),
            tentative: Set::default(),
            providers: Map::default(),
            provider_lengths: 0,
            ready: BTreeSet::new(),
            waiting_needed: Map::default(),
            data_providers: Map::default(),
            ready_data: BTreeSet::new(),
            waiting_data: Map::default(),
        }
    }

    fn normalize_providers(&mut self) {
        for list in self.providers.values_mut() {
            list.normalize();
        }
        for list in self.data_providers.values_mut() {
            list.normalize();
        }
    }

    /// Index an archive's definitions. Indexed archives contribute their
    /// `__.SYMDEF*` entries without parsing members; unindexed archives
    /// contribute their eagerly parsed definitions and data definitions.
    fn index_archive(&mut self, base: usize, archive: &Archive<'a>) {
        if let Some(entries) = &archive.index {
            for &(name, local) in entries {
                let index = base + local;
                self.provider_lengths |= name_length_bit(name);
                add_provider(&mut self.providers, name, index);
                add_provider(&mut self.data_providers, name, index);
            }
        } else {
            for (local, member) in archive.members.iter().enumerate() {
                let ArchiveMember::Parsed(member) = member else {
                    unreachable!("unindexed archive member was eagerly parsed");
                };
                let index = base + local;
                for s in member.symbols.iter().filter(|s| definition(s)) {
                    let Cow::Borrowed(name) = s.name else {
                        unreachable!("parsed archive symbol borrows from archive bytes");
                    };
                    self.provider_lengths |= name_length_bit(name);
                    add_provider(&mut self.providers, name, index);
                    if data_definition(member, s) {
                        add_provider(&mut self.data_providers, name, index);
                    }
                }
            }
        }
    }

    #[cfg(test)]
    fn index_objects(&mut self, members: &'a [Object<'_>]) {
        for (index, member) in members.iter().enumerate() {
            for s in member.symbols.iter().filter(|s| definition(s)) {
                let name = s.name.as_ref();
                self.provider_lengths |= name_length_bit(name);
                add_provider(&mut self.providers, name, index);
                if data_definition(member, s) {
                    add_provider(&mut self.data_providers, name, index);
                }
            }
        }
        self.normalize_providers();
    }

    fn queue_needed(&mut self, name: &'a str, min_exclusive: Option<usize>, included: &[bool]) {
        if let Some(index) = self
            .providers
            .get(name)
            .and_then(|list| list.first_after(min_exclusive, included))
        {
            self.ready.insert(index);
            self.waiting_needed.entry(index).or_default().push(name);
        }
    }

    fn queue_data(&mut self, name: &'a str, min_exclusive: Option<usize>, included: &[bool]) {
        if let Some(index) = self
            .data_providers
            .get(name)
            .and_then(|list| list.first_after(min_exclusive, included))
        {
            self.ready_data.insert(index);
            self.waiting_data.entry(index).or_default().push(name);
        }
    }

    fn need(&mut self, name: &str, included: &[bool]) {
        let Some((&key, _)) = self.providers.get_key_value(name) else {
            return;
        };
        if !self.defined.contains(key)
            && !self.needed.contains(key)
            && !(self.outside)(key)
            && self.needed.insert(key)
        {
            self.queue_needed(key, None, included);
        }
    }

    fn include(&mut self, object: &Object<'_>, included: &[bool]) {
        // Definitions only accumulate, so previously satisfied references never
        // become unresolved again. Commons and weak definitions satisfy names
        // here; their precedence and duplicate diagnostics belong to prepare.
        for s in object.symbols.iter() {
            // A small native archive may only provide short C names. Avoid
            // hashing every name in the objects that do most of the linking.
            if self.provider_lengths & name_length_bit(&s.name) == 0 {
                continue;
            }
            if s.kind & 1 != 0 && (s.kind & 0xe != 0 || s.value != 0) {
                // Data providers are providers too.
                let Some((&key, _)) = self.providers.get_key_value(s.name.as_ref()) else {
                    continue;
                };
                let new = self.defined.insert(key);
                self.needed.remove(key);
                if s.kind & 0xe != 0 {
                    self.tentative.remove(key);
                } else if new {
                    self.tentative.insert(key);
                    self.queue_data(key, None, included);
                }
            } else if s.kind & 0xe == 0 && s.value == 0 {
                self.need(&s.name, included);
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

    fn advance_waiters(
        &mut self,
        names: Vec<&'a str>,
        index: usize,
        data: bool,
        included: &[bool],
    ) {
        for name in names {
            if data {
                if self.tentative.contains(name) {
                    self.queue_data(name, Some(index), included);
                }
            } else if self.needed.contains(name) {
                self.queue_needed(name, Some(index), included);
            }
        }
    }

    fn solve(
        mut self,
        objects: &[Object<'_>],
        member_count: usize,
        executable: bool,
        mut try_select: impl FnMut(&mut Self, usize, bool, &mut [bool]) -> Result<bool>,
    ) -> Result<Vec<usize>> {
        let mut included = vec![false; member_count];
        if executable {
            self.need("_main", &included);
        }
        for object in objects {
            self.include(object, &included);
        }
        if self.needed.is_empty() && self.tentative.is_empty() {
            return Ok(Vec::new());
        }
        let mut selected = Vec::new();
        loop {
            // Undefined names come first. A common may then find its definition
            // in a member that was needed anyway.
            let (index, data) = if let Some(index) = self.ready.pop_first() {
                (index, false)
            } else if let Some(index) = self.ready_data.pop_first() {
                (index, true)
            } else {
                break;
            };
            let waiters = if data {
                self.waiting_data.remove(&index)
            } else {
                self.waiting_needed.remove(&index)
            };
            if included[index] {
                if let Some(names) = waiters {
                    self.advance_waiters(names, index, data, &included);
                }
                continue;
            }
            let still_demanded = waiters.as_ref().is_some_and(|names| {
                names.iter().any(|name| {
                    if data {
                        self.tentative.contains(name)
                    } else {
                        self.needed.contains(name)
                    }
                })
            });
            if !still_demanded {
                continue;
            }
            // A newly included object can satisfy other pending candidates.
            // Recheck them and always choose the earliest still-needed
            // unselected member, including when a later member introduces a
            // dependency on an earlier archive.
            if try_select(&mut self, index, data, &mut included)? {
                selected.push(index);
            }
            if let Some(names) = waiters {
                self.advance_waiters(names, index, data, &included);
            }
        }
        Ok(selected)
    }

    fn try_include(
        &mut self,
        index: usize,
        member: &Object<'_>,
        data: bool,
        included: &mut [bool],
    ) -> bool {
        let wanted = if data {
            self.wants_data(member)
        } else {
            self.wants(member)
        };
        if wanted {
            included[index] = true;
            self.include(member, included);
        }
        wanted
    }
}

/// Members selected to a fixed point. An executable also needs `_main`.
#[cfg(test)]
fn selection(objects: &[Object], members: &[Object], executable: bool) -> Vec<usize> {
    let mut outside = |_: &str| false;
    let mut resolution = Resolution::new(&mut outside);
    resolution.index_objects(members);
    resolution
        .solve(
            objects,
            members.len(),
            executable,
            |res, index, data, included| {
                Ok(res.try_include(index, &members[index], data, included))
            },
        )
        .unwrap()
}

pub(crate) fn archives<'a>(
    objects: &mut Vec<Object<'a>>,
    archives: Vec<Archive<'a>>,
    packed_relocations: bool,
    executable: bool,
    outside: &mut dyn FnMut(&str) -> bool,
) -> Result<()> {
    let total: usize = archives.iter().map(|a| a.members.len()).sum();
    if total == 0 {
        return Ok(());
    }
    let mut resolution = Resolution::new(outside);
    let mut base = 0;
    for archive in &archives {
        resolution.index_archive(base, archive);
        base += archive.members.len();
    }
    resolution.normalize_providers();
    let mut members: Vec<ArchiveMember<'a>> = Vec::with_capacity(total);
    for archive in archives {
        members.extend(archive.members);
    }
    let selected = resolution.solve(
        objects,
        members.len(),
        executable,
        |res, index, data, included| {
            let member = members[index].parse()?;
            Ok(res.try_include(index, member, data, included))
        },
    )?;
    // Materialize only selected members, in fixed-point order. The JIT can
    // keep using the validated packed relocations in the archive directly.
    let mut members: Vec<_> = members.into_iter().map(Some).collect();
    for index in selected {
        let mut member = members[index].take().unwrap().into_object();
        if !packed_relocations {
            member.decode_relocations();
        }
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
                .collect::<Vec<_>>()
                .into(),
            minimum: 11 << 16,
            debug_bytes: None,
            subsections: false,
        }
    }

    // Keep the old full-set algorithm as an independent ordering oracle. The
    // generated graphs exercise interactions beyond the named image fixtures.
    fn original<'a>(objects: &[Object<'a>], members: &[Object<'a>]) -> Vec<usize> {
        let mut objects: Vec<_> = objects.iter().collect();
        let mut remaining: Vec<_> = members.iter().enumerate().collect();
        let mut selected = Vec::new();
        loop {
            let defined: BTreeSet<_> = objects
                .iter()
                .flat_map(|o| o.symbols.iter())
                .filter(|s| s.kind & 1 != 0 && (s.kind & 0xe != 0 || s.value != 0))
                .map(|s| s.name.as_ref())
                .collect();
            let needed: BTreeSet<_> = objects
                .iter()
                .flat_map(|o| o.symbols.iter())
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
                        .collect::<Vec<_>>()
                        .into(),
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

    fn append_bsd_member(out: &mut Vec<u8>, name: &str, body: &[u8]) -> usize {
        let header_offset = out.len();
        let name_size = name.len() + (8 - (out.len() + 60 + name.len()) % 8) % 8;
        let label = format!("#1/{name_size}");
        let size = name_size + body.len();
        out.extend_from_slice(
            format!(
                "{label:<16}{:<12}{:<6}{:<6}{:<8}{size:<10}`\n",
                0, 0, 0, "644"
            )
            .as_bytes(),
        );
        out.extend_from_slice(name.as_bytes());
        out.resize(out.len() + name_size - name.len(), 0);
        out.extend_from_slice(body);
        if !out.len().is_multiple_of(2) {
            out.push(b'\n');
        }
        header_offset
    }

    fn build_macho_archive(
        symdef_name: Option<&str>,
        members: &[(&str, &[u8])],
        symbols: &[(&str, usize)],
    ) -> Vec<u8> {
        let mut out = b"!<arch>\n".to_vec();
        let Some(symdef_name) = symdef_name else {
            for &(name, body) in members {
                append_bsd_member(&mut out, name, body);
            }
            return out;
        };
        let is_64 = symdef_name.starts_with("__.SYMDEF_64");
        let sorted = symdef_name.ends_with("SORTED");
        let mut symbols: Vec<(&str, usize)> = symbols.to_vec();
        if sorted {
            symbols.sort_by(|a, b| a.0.cmp(b.0));
        }
        let strtab_size: usize = symbols.iter().map(|(s, _)| s.len() + 1).sum();
        let index_size = if is_64 {
            8 + symbols.len() * 16 + 8 + strtab_size
        } else {
            4 + symbols.len() * 8 + 4 + strtab_size
        };
        let placeholder = vec![0u8; index_size];
        let symdef_header = append_bsd_member(&mut out, symdef_name, &placeholder);
        let symdef_name_len =
            symdef_name.len() + (8 - (symdef_header + 60 + symdef_name.len()) % 8) % 8;
        let symdef_data_start = symdef_header + 60 + symdef_name_len;

        let mut offsets = Vec::with_capacity(members.len());
        for &(name, body) in members {
            offsets.push(append_bsd_member(&mut out, name, body));
        }

        let mut index = Vec::with_capacity(index_size);
        if is_64 {
            index.extend_from_slice(&((symbols.len() * 16) as u64).to_le_bytes());
            let mut strx = 0u64;
            for (sym, member) in &symbols {
                index.extend_from_slice(&strx.to_le_bytes());
                index.extend_from_slice(&(offsets[*member] as u64).to_le_bytes());
                strx += (sym.len() + 1) as u64;
            }
            index.extend_from_slice(&(strtab_size as u64).to_le_bytes());
        } else {
            index.extend_from_slice(&((symbols.len() * 8) as u32).to_le_bytes());
            let mut strx = 0u32;
            for (sym, member) in &symbols {
                index.extend_from_slice(&strx.to_le_bytes());
                index.extend_from_slice(&(offsets[*member] as u32).to_le_bytes());
                strx += (sym.len() + 1) as u32;
            }
            index.extend_from_slice(&(strtab_size as u32).to_le_bytes());
        }
        for (sym, _) in &symbols {
            index.extend_from_slice(sym.as_bytes());
            index.push(0);
        }
        out[symdef_data_start..symdef_data_start + index_size].copy_from_slice(&index);
        out
    }

    #[test]
    fn symdef_lazy_extraction_skips_unreferenced_invalid_members_across_all_variants() {
        let asm = |src: &str| keel_asm::assemble_object(src).unwrap();
        let main = asm(".globl _main\n_main:\nbl _first\nret\n");
        let first = asm(".globl _first\n_first:\nb _back\n");
        let back = asm(".globl _back\n_back:\nmov w0, #7\nret\n");
        let invalid = b"not a valid mach-o object payload at all!!";

        let members: &[(&str, &[u8])] = &[
            ("back.o", &back),
            ("unused_bad.o", invalid),
            ("first.o", &first),
        ];
        let symbols = &[("_back", 0), ("_unused", 1), ("_first", 2)];

        // Full-scan oracle using only valid members.
        let unindexed = build_macho_archive(None, &[("back.o", &back), ("first.o", &first)], &[]);
        let run = |ar: &[u8]| -> Result<Vec<String>> {
            let mut objects = vec![Object::parse("main.o", &main, false)?];
            let parsed = crate::macho::read::archive("libtest.a", ar, false)?;
            archives(&mut objects, vec![parsed], false, true, &mut |_| false)?;
            Ok(objects.into_iter().map(|o| o.name).collect())
        };
        let expected = run(&unindexed).unwrap();
        assert_eq!(
            expected,
            vec!["main.o", "libtest.a(first.o)", "libtest.a(back.o)"]
        );

        for variant in [
            "__.SYMDEF",
            "__.SYMDEF SORTED",
            "__.SYMDEF_64",
            "__.SYMDEF_64 SORTED",
        ] {
            let ar = build_macho_archive(Some(variant), members, symbols);
            let parsed = crate::macho::read::archive("libtest.a", &ar, false).unwrap();
            assert!(parsed.index.is_some(), "{variant} should parse as indexed");
            assert_eq!(run(&ar).unwrap(), expected, "{variant}");

            // Demanding the invalid member still parses it and reports its error.
            let demand_bad = asm(".globl _main\n_main:\nb _unused\n");
            let mut objects = vec![Object::parse("main.o", &demand_bad, false).unwrap()];
            let parsed = crate::macho::read::archive("libtest.a", &ar, false).unwrap();
            let err =
                archives(&mut objects, vec![parsed], false, true, &mut |_| false).unwrap_err();
            assert!(err.contains("libtest.a(unused_bad.o)"), "{variant}: {err}");
        }
    }

    #[test]
    fn symdef_lazy_extraction_preserves_common_and_data_override_semantics() {
        let asm = |src: &str| keel_asm::assemble_object(src).unwrap();
        let main = asm(".globl _main\n_main:\nb _fn\n.comm _val, 8, 3\n");
        let common_fn = asm(".comm _fn, 8, 3\n");
        let real_fn = asm(".globl _fn\n_fn:\nret\n");
        let text_val = asm(".globl _val\n_val:\nret\n");
        let data_val = asm(".data\n.globl _val\n_val:\n.quad 99\n");
        let unused_bad = b"corrupt unreferenced bytes";

        let valid_members: &[(&str, &[u8])] = &[
            ("common_fn.o", &common_fn),
            ("real_fn.o", &real_fn),
            ("text_val.o", &text_val),
            ("data_val.o", &data_val),
        ];
        let indexed_members: &[(&str, &[u8])] = &[
            ("common_fn.o", &common_fn),
            ("unused_bad.o", unused_bad),
            ("real_fn.o", &real_fn),
            ("text_val.o", &text_val),
            ("data_val.o", &data_val),
        ];
        let indexed = build_macho_archive(
            Some("__.SYMDEF SORTED"),
            indexed_members,
            &[
                ("_fn", 0),
                ("_never", 1),
                ("_fn", 2),
                ("_val", 3),
                ("_val", 4),
            ],
        );
        let unindexed = build_macho_archive(None, valid_members, &[]);

        let extract_names = |ar: &[u8]| {
            let mut objects = vec![Object::parse("main.o", &main, false).unwrap()];
            let parsed = crate::macho::read::archive("lib.a", ar, false).unwrap();
            archives(&mut objects, vec![parsed], false, true, &mut |_| false).unwrap();
            objects.into_iter().map(|o| o.name).collect::<Vec<_>>()
        };
        assert_eq!(extract_names(&indexed), extract_names(&unindexed));
        assert_eq!(
            extract_names(&indexed),
            vec!["main.o", "lib.a(real_fn.o)", "lib.a(data_val.o)"]
        );
    }

    #[test]
    fn malformed_symdef_falls_back_to_full_member_scan() {
        let asm = |src: &str| keel_asm::assemble_object(src).unwrap();
        let main = asm(".globl _main\n_main:\nb _ok\n");
        let ok = asm(".globl _ok\n_ok:\nret\n");

        // Build an archive with a corrupt __.SYMDEF pointing to an invalid member offset.
        let mut corrupt_bad_off = b"!<arch>\n".to_vec();
        let mut bad_body = Vec::new();
        bad_body.extend_from_slice(&8u32.to_le_bytes()); // 1 entry
        bad_body.extend_from_slice(&0u32.to_le_bytes()); // strx = 0
        bad_body.extend_from_slice(&99999u32.to_le_bytes()); // bogus offset
        bad_body.extend_from_slice(&4u32.to_le_bytes());
        bad_body.extend_from_slice(b"_ok\0");
        append_bsd_member(&mut corrupt_bad_off, "__.SYMDEF", &bad_body);
        append_bsd_member(&mut corrupt_bad_off, "ok.o", &ok);

        let parsed = crate::macho::read::archive("lib.a", &corrupt_bad_off, false).unwrap();
        assert!(parsed.index.is_none(), "malformed symdef must fall back");
        let mut objects = vec![Object::parse("main.o", &main, false).unwrap()];
        archives(&mut objects, vec![parsed], false, true, &mut |_| false).unwrap();
        assert_eq!(
            objects.into_iter().map(|o| o.name).collect::<Vec<_>>(),
            vec!["main.o", "lib.a(ok.o)"]
        );

        // Truncated __.SYMDEF_64 also falls back and validates members eagerly.
        let mut corrupt_trunc = b"!<arch>\n".to_vec();
        append_bsd_member(&mut corrupt_trunc, "__.SYMDEF_64", &[1, 2, 3]);
        append_bsd_member(&mut corrupt_trunc, "bad.o", b"not mach-o");
        let err = crate::macho::read::archive("lib.a", &corrupt_trunc, false)
            .err()
            .unwrap();
        assert!(err.contains("lib.a(bad.o)"), "{err}");
    }
}
