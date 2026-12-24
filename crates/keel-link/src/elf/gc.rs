//! Reachability uses original contribution indices until one final compaction.
use super::{Result, Section, Symbol, Unit, sframe, unwind};
use object::SymbolSection;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};

type Key = (usize, usize);

/// No symbol, or no section.
const NONE: u32 = u32::MAX;
/// The target of an undefined `__start_` or `__stop_` symbol, which is a whole
/// group of sections.
const BOUNDARY: u32 = u32::MAX - 1;

/// The name of the sections that an undefined symbol bounds.
fn boundary<'a>(symbol: &Symbol<'a>) -> Option<&'a str> {
    if symbol.section != SymbolSection::Undefined {
        return None;
    }
    let name = symbol.name;
    name.strip_prefix("__start_")
        .or_else(|| name.strip_prefix("__stop_"))
}

/// The symbols of all units, numbered in `(unit, raw symbol)` order with a
/// number for every hole in a symbol table. Prebinding existing symbols is
/// infallible: missing relocation symbols are still diagnosed only on demand,
/// and unselected section mappings remain absent rather than being validated.
struct Symbols {
    /// The number of each unit's first symbol, and the count of all.
    starts: Vec<u32>,
    /// The number of the selected definition, or `NONE` at a hole.
    canonical: Vec<u32>,
    /// The section of each symbol, `NONE` or `BOUNDARY`.
    targets: Vec<u32>,
}
impl Symbols {
    fn new(units: &[Unit], globals: &super::Globals) -> Self {
        let mut starts = Vec::with_capacity(units.len() + 1);
        let mut count = 0;
        for unit in units {
            starts.push(count as u32);
            count += unit.symbols.bound();
        }
        starts.push(count as u32);
        let mut canonical = vec![NONE; count];
        let mut targets = vec![NONE; count];
        let (mut selected, mut sections) = (&mut canonical[..], &mut targets[..]);
        let mut parts = Vec::with_capacity(units.len());
        for (unit, start) in units.iter().zip(&starts) {
            let bound = unit.symbols.bound();
            let part = (
                selected.split_off_mut(..bound).expect("room for a unit"),
                sections.split_off_mut(..bound).expect("room for a unit"),
            );
            parts.push((unit, *start, part));
        }
        super::parallel_map(
            parts,
            |(unit, ..)| unit.symbols.bound(),
            super::SYMBOLS_PER_WORKER,
            |(unit, start, (canonical, targets))| {
                for (raw, symbol) in unit.symbols.iter() {
                    canonical[raw] = match symbol.global_definition(globals) {
                        Some((unit, raw)) => starts[unit] + raw as u32,
                        None => start + raw as u32,
                    };
                    targets[raw] = match symbol.mapped_section(&unit.sections) {
                        Some(section) => section as u32,
                        None if boundary(symbol).is_some() => BOUNDARY,
                        None => NONE,
                    };
                }
            },
        );
        Self {
            starts,
            canonical,
            targets,
        }
    }

    /// The number of a symbol.
    fn id(&self, unit: usize, raw: usize) -> Option<usize> {
        let range = self.starts[unit] as usize..self.starts[unit + 1] as usize;
        let id = range.start.checked_add(raw)?;
        (id < range.end && self.canonical[id] != NONE).then_some(id)
    }

    /// The number of the definition that a relocation refers to.
    fn canonical(&self, unit: usize, raw: usize) -> Result<usize> {
        let id = self.id(unit, raw).ok_or("invalid GC relocation symbol")?;
        Ok(self.canonical[id] as usize)
    }

    /// The section that holds a symbol.
    fn target(&self, id: usize) -> Option<usize> {
        let section = self.targets[id];
        (section < BOUNDARY).then_some(section as usize)
    }

    /// The unit and raw index of a symbol.
    fn key(&self, id: usize) -> Key {
        let unit = self.starts.partition_point(|&start| start as usize <= id) - 1;
        (unit, id - self.starts[unit] as usize)
    }
}

/// What the relocations of one unit refer to.
struct References {
    /// The number of the definition each relocation refers to, or `NONE` in
    /// metadata sections, whose references are not edges.
    symbols: Vec<u32>,
    /// The relocations in unwind sections.
    unwind: Vec<((usize, u64), Key)>,
    /// The relocations that refer to a rewritten section or, in an unwind
    /// section, to a missing symbol.
    rewritten: Vec<u32>,
    /// The unwind sections that the unit contributes to.
    frames: Vec<usize>,
}

/// Section indices are the selected contribution indices used by edges and
/// unit mappings. Threads mark together.
struct LiveSections(Vec<AtomicBool>);
impl LiveSections {
    /// Whether this call marked the section.
    fn insert(&self, section: usize) -> bool {
        mark(&self.0[section])
    }

    fn contains(&self, section: &usize) -> bool {
        self.0[*section].load(Ordering::Relaxed)
    }

    fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.0.len()).filter(|section| self.contains(section))
    }
}

/// Set a mark. Returns whether it was clear. Nothing else is read because of a
/// mark, so the order in which threads see marks does not matter.
fn mark(mark: &AtomicBool) -> bool {
    !mark.load(Ordering::Relaxed) && !mark.swap(true, Ordering::Relaxed)
}

fn unmarked(count: usize) -> Vec<AtomicBool> {
    (0..count).map(|_| AtomicBool::new(false)).collect()
}

/// Original (unit, relocation) indices, including every relocation at a field.
/// Do not canonicalize here: owner/range validation must precede edge errors.
/// `(section, offset)` of the field first, so that a binary search finds it.
struct UnwindRelocations(Vec<((usize, u64), Key)>);
impl UnwindRelocations {
    fn new(mut index: Vec<((usize, u64), Key)>) -> Self {
        index.sort_unstable();
        Self(index)
    }

    /// The relocations of one section, by offset.
    fn section(&self, section: usize) -> &[((usize, u64), Key)] {
        let start = self.0.partition_point(|&((s, _), _)| s < section);
        let end = self.0.partition_point(|&((s, _), _)| s <= section);
        &self.0[start..end]
    }

    fn at(&self, section: usize, offset: u64) -> impl Iterator<Item = Key> {
        let start = self.0.partition_point(|&(at, _)| at < (section, offset));
        let same = self.0[start..].iter();
        same.take_while(move |&&(at, _)| at == (section, offset))
            .map(|&(_, key)| key)
    }

    fn first(&self, section: usize, offset: u64) -> Option<Key> {
        self.at(section, offset).next()
    }

    fn edges(&self, section: usize, pc: u64, fields: &[u64]) -> Vec<Key> {
        let mut relocs = Vec::new();
        for &offset in fields {
            if offset != pc {
                relocs.extend(self.at(section, offset));
            }
        }
        // Field order can differ from relocation order. Preserve the original
        // unit/relocation traversal, including which malformed symbol errs first.
        relocs.sort_unstable();
        relocs
    }
}

/// The symbols that the unwind records of each section refer to, by section.
struct Edges {
    starts: Vec<u32>,
    symbols: Vec<u32>,
}
impl Edges {
    /// `pairs` holds `(section, symbol)`.
    fn new(sections: usize, mut pairs: Vec<(u32, u32)>) -> Self {
        pairs.sort_by_key(|&(section, _)| section);
        let mut starts = Vec::with_capacity(sections + 1);
        for (at, &(section, _)) in pairs.iter().enumerate() {
            starts.resize(starts.len().max(section as usize + 1), at as u32);
        }
        starts.resize(sections + 1, pairs.len() as u32);
        Self {
            starts,
            symbols: pairs.into_iter().map(|(_, symbol)| symbol).collect(),
        }
    }

    fn of(&self, section: usize) -> impl Iterator<Item = usize> {
        let range = self.starts[section] as usize..self.starts[section + 1] as usize;
        self.symbols[range].iter().map(|&symbol| symbol as usize)
    }
}

/// Cache the original live-relocation scan up to its first invalid symbol.
/// For each queried target, a preceding reference still wins over that error;
/// targets first referenced after the error must report the error instead.
struct ReferenceTargets {
    sections: BTreeSet<usize>,
    error: Option<crate::Error>,
}
impl ReferenceTargets {
    fn new(targets: impl Iterator<Item = Result<Option<usize>>>) -> Self {
        let mut index = Self {
            sections: BTreeSet::new(),
            error: None,
        };
        for target in targets {
            match target {
                Ok(Some(section)) => {
                    index.sections.insert(section);
                }
                Ok(None) => {}
                Err(error) => {
                    index.error = Some(error);
                    break;
                }
            }
        }
        index
    }

    fn contains(&self, section: usize) -> Result<bool> {
        if self.sections.contains(&section) {
            Ok(true)
        } else if let Some(error) = &self.error {
            Err(error.clone())
        } else {
            Ok(false)
        }
    }
}

/// Resolve against the original symbols using the surviving relocation indices.
/// Earlier FDE removals may have renumbered relocations even in other sections
/// of the same object. A missing filter denotes an originally empty marker.
fn rewrite_frame_references(
    units: &mut [Unit],
    globals: &super::Globals,
    live: &LiveSections,
    frames: &BTreeMap<usize, unwind::Frames>,
    referenced: &BTreeMap<usize, Option<&unwind::Filtered>>,
) -> Result<()> {
    // The new addends of a unit, by relocation.
    let edits = |(ui, unit): (usize, &Unit)| -> Result<Vec<(usize, i64)>> {
        let mut edits = Vec::new();
        for (ri, r) in unit.relocs.iter().enumerate() {
            if !live.contains(&r.section) {
                continue;
            }
            let raw = unit
                .symbols
                .get(&r.symbol)
                .ok_or("invalid GC relocation symbol")?;
            let (du, ds) = raw.global_definition(globals).unwrap_or((ui, r.symbol));
            let symbol = units[du]
                .symbols
                .get(&ds)
                .ok_or("invalid GC relocation symbol")?;
            let Some(mapping) = symbol
                .mapped_section(&units[du].sections)
                .and_then(|i| referenced.get(&i))
            else {
                continue;
            };
            if frames.contains_key(&r.section) {
                return Err(
                    "--gc-sections references between unwind records are unsupported".into(),
                );
            }
            let Some(filtered) = mapping else {
                if r.addend != 0 {
                    return Err("nonzero offset into empty .eh_frame".into());
                }
                continue;
            };
            let address = symbol
                .value
                .checked_add_signed(r.addend)
                .and_then(|offset| filtered.offset(offset))
                .ok_or("reference outside retained .eh_frame records")?;
            let mut mapped = symbol.clone();
            if !mapped.rewrite_metadata_offset(|offset| filtered.offset(offset))? {
                return Err("reference to discarded .eh_frame symbol".into());
            }
            let addend = address as i64 - mapped.value as i64;
            if addend != r.addend {
                edits.push((ri, addend));
            }
        }
        Ok(edits)
    };
    let edits = super::parallel_map(
        units.iter().enumerate().collect(),
        |(_, unit)| unit.relocs.len(),
        RELOCATIONS_PER_WORKER,
        edits,
    );
    let edits = edits.into_iter().collect::<Result<Vec<_>>>()?;
    for (unit, edits) in units.iter_mut().zip(edits) {
        for (ri, addend) in edits {
            unit.relocs[ri].addend = addend;
        }
    }
    Ok(())
}

/// Relocations that keep one more thread busy.
pub(super) const RELOCATIONS_PER_WORKER: usize = 1 << 15;
/// Encoded pointers of unwind records that keep one more thread busy.
const FIELDS_PER_WORKER: usize = 1 << 12;

pub(super) struct Roots<'a> {
    pub entry: &'a str,
    pub undefined: &'a [String],
    pub exports: super::Exports<'a>,
}

pub(super) fn collect(
    sections: &mut Vec<Section>,
    units: &mut [Unit],
    frames: &mut BTreeMap<usize, unwind::Frames>,
    globals: &mut super::Globals,
    roots: Roots<'_>,
    sframe: &mut Option<(usize, sframe::Table)>,
    sframe_targets: &mut Option<sframe::Bindings>,
) -> Result<Vec<Option<usize>>> {
    let Roots {
        entry,
        undefined,
        exports,
    } = roots;
    let ids = Symbols::new(units, globals);
    let live = LiveSections(unmarked(sections.len()));
    let symbols = unmarked(ids.targets.len());
    // Marks go on when a section enters `pending`, so that cycles and
    // duplicate edges visit it once.
    let mark_symbol = |id: usize, pending: &mut Vec<usize>| {
        if mark(&symbols[id])
            && let Some(section) = ids.target(id)
            && live.insert(section)
        {
            pending.push(section);
        }
    };
    let mut pending = Vec::new();
    for name in std::iter::once(entry).chain(undefined.iter().map(String::as_str)) {
        if let Some((u, s)) = globals.get(name) {
            mark_symbol(ids.id(u, s).expect("root symbol"), &mut pending);
        }
    }
    // Dynamic exports, including common symbols, are roots.
    for (name, (u, s)) in exports.candidates(globals) {
        if exports.contains(name, units[u].symbols[&s].other) {
            mark_symbol(ids.id(u, s).expect("export symbol"), &mut pending);
        }
    }
    for (i, s) in sections.iter().enumerate() {
        if s.flags & 0x200000 != 0
            || matches!(
                &*s.name,
                ".init" | ".fini" | ".tm_clone_table" | ".note.ABI-tag"
            )
            || matches!(s.kind, 14..=16)
        {
            pending.extend(live.insert(i).then_some(i));
        }
    }
    let mut unwinds = vec![false; sections.len()];
    for &section in frames.keys() {
        unwinds[section] = true;
    }
    let sframe_section = sframe.as_ref().map(|(section, _)| *section);
    let scan = |(ui, unit): (usize, &Unit)| -> Result<References> {
        let mut found = References {
            symbols: vec![NONE; unit.relocs.len()],
            unwind: Vec::new(),
            rewritten: Vec::new(),
            frames: Vec::new(),
        };
        let mut start = 0;
        for relocs in unit.relocs.chunk_by(|a, b| a.section == b.section) {
            let first = start;
            start += relocs.len();
            let section = relocs[0].section;
            if unwinds[section] {
                let fields = relocs.iter().enumerate();
                let fields = fields.map(|(i, r)| ((section, r.offset), (ui, first + i)));
                found.unwind.extend(fields);
            }
            let metadata = unwinds[section] || sframe_section == Some(section);
            for (ri, r) in (first..).zip(relocs) {
                let id = ids.canonical(ui, r.symbol);
                if !metadata {
                    found.symbols[ri] = *id.as_ref().map_err(Clone::clone)? as u32;
                }
                let target = id.map(|id| ids.target(id));
                if !target.is_ok_and(|target| {
                    target.is_none_or(|at| !unwinds[at] && sframe_section != Some(at))
                }) {
                    found.rewritten.push(ri as u32);
                }
            }
        }
        // Index actual mappings, not raw ELF indices: sparse input indices
        // must never determine allocation size. A unit may contribute several
        // unwind sections (or several mappings to one), so deduplicate.
        let mapped = unit.sections.values().copied();
        found.frames.extend(mapped.filter(|&at| unwinds[at]));
        found.frames.sort_unstable();
        found.frames.dedup();
        Ok(found)
    };
    let mut references = super::parallel_map(
        units.iter().enumerate().collect(),
        |(_, unit)| unit.relocs.len(),
        RELOCATIONS_PER_WORKER,
        scan,
    )
    .into_iter()
    .collect::<Result<Vec<_>>>()?;
    let runs = super::RelocationRuns::new(units, sections.len());
    let relocations = references.iter_mut();
    let relocations = relocations.map(|unit| std::mem::take(&mut unit.unwind));
    let relocations = UnwindRelocations::new(relocations.collect::<Vec<_>>().concat());
    // Share each group's membership list rather than copying it per member.
    let mut section_groups = vec![Vec::new(); sections.len()];
    let mut groups = Vec::new();
    // SHF_LINK_ORDER sections describe the section they link to.
    let mut dependents = BTreeMap::<usize, Vec<usize>>::new();
    for u in units.iter() {
        for &(section, link) in &u.linked {
            if let (Some(&section), Some(&link)) = (u.sections.get(&section), u.sections.get(&link))
            {
                dependents.entry(link).or_default().push(section);
            }
        }
        let mut members: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for (&input, &group) in &u.groups {
            if let Some(&s) = u.sections.get(&input) {
                members.entry(group).or_default().push(s);
            }
        }
        for members in members.into_values() {
            let group = groups.len();
            for &s in &members {
                section_groups[s].push(group);
            }
            groups.push(members);
        }
    }
    // Metadata has an owner, never an unconditional edge to its code. CIE
    // personality and FDE LSDA references become edges only from that owner.
    let find_owners = |(&section, records): (&usize, &unwind::Frames)| -> Result<_> {
        let mut owned = Vec::new();
        let mut list = Vec::new();
        for unwind::FrameOwner {
            record,
            pc,
            range,
            fields,
        } in records.owners(&sections[section].data)?
        {
            let (ui, ri) = relocations
                .first(section, pc)
                .ok_or("--gc-sections requires a relocation for every FDE initial location")?;
            let r = &units[ui].relocs[ri];
            let resolved = ids.canonical(ui, r.symbol)?;
            let raw = ids.id(ui, r.symbol).expect("resolved owner symbol");
            let original = if ids.target(raw).is_some() {
                raw
            } else {
                resolved
            };
            let owner = ids
                .target(original)
                .ok_or("--gc-sections requires a selected section FDE owner")?;
            // Validate the original code range before deciding whether to drop
            // its FDE. Layout-time validation cannot see discarded metadata.
            let (unit, symbol) = ids.key(original);
            let value = units[unit].symbols[&symbol].value;
            let start = u64::try_from(i128::from(value) + i128::from(r.addend))
                .map_err(|_| "unwind FDE range is outside executable section data")?;
            if sections[owner].flags & 4 == 0
                || start
                    .checked_add(range)
                    .is_none_or(|end| end > sections[owner].size)
            {
                return Err("unwind FDE range is outside executable section data".into());
            }
            let rebound = ids.target(resolved) != Some(owner);
            for (ui, ri) in relocations.edges(section, pc, &fields) {
                owned.push((
                    owner as u32,
                    ids.canonical(ui, units[ui].relocs[ri].symbol)? as u32,
                ));
            }
            list.push((record, owner, rebound));
        }
        Ok(((section, list), owned))
    };
    let owners = super::parallel_map(
        frames.iter().collect(),
        |(_, records)| records.field_count(),
        FIELDS_PER_WORKER,
        find_owners,
    );
    let (owners, owned): (BTreeMap<_, _>, Vec<_>) = owners
        .into_iter()
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .unzip();
    let owned = Edges::new(sections.len(), owned.concat());
    let mut frame_units = BTreeMap::<usize, Vec<usize>>::new();
    for (ui, unit) in references.iter().enumerate() {
        for &section in &unit.frames {
            frame_units.entry(section).or_default().push(ui);
        }
    }
    // Only relocation edges trigger synthesized boundary retention, including
    // when the undefined symbol was already seeded by entry/export policy.
    // Remove each name after expansion: start/stop aliases and duplicate edges
    // must not repeatedly scan all selected contributions.
    let boundaries = LazyLock::new(|| {
        let mut boundaries = BTreeMap::<&str, Vec<usize>>::new();
        for section in super::bounds::registrations(sections) {
            let members = boundaries.entry(&sections[section].name).or_default();
            members.push(section);
        }
        Mutex::new(boundaries)
    });
    let referenced_by = |section: usize| {
        let runs = runs.of(section).iter();
        let symbols = runs.flat_map(|run| &references[run.unit].symbols[run.relocations.clone()]);
        symbols.filter(|&&id| id != NONE).map(|&id| id as usize)
    };
    let visited_groups = unmarked(groups.len());
    let visit = |section: usize, pending: &mut Vec<usize>| {
        for &group in &section_groups[section] {
            if mark(&visited_groups[group]) {
                let members = groups[group].iter().copied();
                pending.extend(members.filter(|&member| live.insert(member)));
            }
        }
        let dependents = dependents.get(&section).into_iter().flatten().copied();
        pending.extend(dependents.filter(|&member| live.insert(member)));
        let mut mark = |id: usize| {
            mark_symbol(id, pending);
            if ids.targets[id] == BOUNDARY {
                let (unit, symbol) = ids.key(id);
                let group = boundary(&units[unit].symbols[&symbol]).expect("a boundary symbol");
                let mut boundaries = boundaries.lock().unwrap_or_else(PoisonError::into_inner);
                let members = boundaries.remove(group).into_iter().flatten();
                pending.extend(members.filter(|&member| live.insert(member)));
            }
        };
        referenced_by(section).for_each(&mut mark);
        owned.of(section).for_each(&mut mark);
    };
    let relocations_total = units.iter().map(|unit| unit.relocs.len()).sum();
    let workers = crate::parallel::workers(relocations_total, RELOCATIONS_PER_WORKER);
    crate::parallel::explore(pending, workers.min(super::MAX_WORKERS), visit);
    drop(boundaries);
    // Keep constant-time membership through validation and compaction. Only
    // SFrame needs an ordered-set adapter at its existing API boundary.
    let mut rewritten = None;
    let mut exported = None;
    for section in owners
        .keys()
        .copied()
        .chain(sframe.as_ref().map(|(i, _)| *i))
    {
        // One pass over the globals serves every rewritten section. A scan per
        // section would cost the unwind section count times the global count.
        let exported = exported.get_or_insert_with(|| {
            exports
                .candidates(globals)
                .into_iter()
                .filter_map(|(name, key)| {
                    let section = ids.target(ids.id(key.0, key.1).expect("export symbol"))?;
                    let rewritten = owners.contains_key(&section)
                        || sframe.as_ref().is_some_and(|(i, _)| *i == section);
                    (rewritten && exports.contains(name, units[key.0].symbols[&key.1].other))
                        .then_some(section)
                })
                .collect::<BTreeSet<_>>()
        });
        if exported.contains(&section) {
            return Err(format!(
                "--gc-sections exports into rewritten {} are unsupported",
                sections[section].name
            )
            .into());
        }
        // DWARF sections become live only after compaction below. Their CIE
        // personality/FDE LSDA edges already belong to live code owners, so
        // consult those edges too before SFrame anchors can be reset/pruned.
        if sframe_section == Some(section) {
            let refers = |id: usize| ids.target(id) == Some(section);
            let referenced = units.iter().zip(&references).any(|(unit, found)| {
                found.rewritten.iter().any(|&ri| {
                    let id = found.symbols[ri as usize];
                    let owner = unit.relocs[ri as usize].section;
                    id != NONE && refers(id as usize) && live.contains(&owner)
                })
            });
            let owned = |owner| owned.of(owner).any(refers);
            if referenced || live.iter().any(owned) {
                return Err(
                    "--gc-sections references into rewritten .sframe are unsupported".into(),
                );
            }
        }
        // Build only when this validation is reached, after export/SFrame
        // checks. Cache targets in input traversal order and defer the first
        // symbol error so each metadata section keeps its original precedence.
        // Retain only rewritten targets, bounding this cache by metadata count.
        let rewritten = rewritten.get_or_insert_with(|| {
            let relocs = units.iter().zip(&references).enumerate();
            let relocs = relocs.flat_map(|(ui, (unit, found))| {
                let found = found.rewritten.iter();
                found.map(move |&ri| (ui, &unit.relocs[ri as usize]))
            });
            let relocs = relocs.filter(|(_, r)| live.contains(&r.section));
            ReferenceTargets::new(relocs.map(|(ui, r)| {
                let id = ids.canonical(ui, r.symbol)?;
                Ok(ids.target(id).filter(|&section| {
                    // Only absolute addresses have an unambiguous byte
                    // offset. Translate them after compaction.
                    let absolute = matches!(
                        r.kind,
                        object::elf::R_X86_64_64
                            | object::elf::R_X86_64_32
                            | object::elf::R_X86_64_32S
                    );
                    unwinds[section] && (!absolute || unwinds[r.section])
                        || sframe_section == Some(section)
                }))
            }))
        });
        if rewritten.contains(section)? {
            return Err(format!(
                "--gc-sections references into rewritten {} are unsupported",
                sections[section].name
            )
            .into());
        }
    }
    // A section already live before its FDEs are retained has an incoming
    // reference. Keep its mapping until all relocation sources are compacted.
    let filter = |(&section, list): (&usize, &Vec<(usize, usize, bool)>)| {
        if list
            .iter()
            .any(|(_, owner, rebound)| *rebound && live.contains(owner))
        {
            return Err("--gc-sections cannot rewrite a live FDE whose code symbol resolves to a different contribution".into());
        }
        let dead = list
            .iter()
            .filter(|(_, owner, _)| !live.contains(owner))
            .map(|(record, _, _)| *record)
            .collect();
        let relocated = relocations.section(section);
        let filtered = frames[&section].compact(&sections[section].data, &dead, |offset| {
            relocated
                .binary_search_by_key(&offset, |&((_, at), _)| at)
                .is_ok()
        })?;
        let compacted = frames[&section].compacted(&filtered);
        Ok((section, (filtered, compacted)))
    };
    let filtered = super::parallel_map(
        owners.iter().collect(),
        |(section, _)| frames[section].field_count(),
        FIELDS_PER_WORKER,
        filter,
    )
    .into_iter()
    .collect::<Result<BTreeMap<_, _>>>()?;
    // Relocations belong to the unit that owns their source contribution.
    // Retain only in contributing units. No saved relocation index is used
    // after this: it may have shifted positions within a unit.
    let mut contributions = vec![Vec::new(); units.len()];
    for (&section, contributors) in &frame_units {
        for &ui in contributors {
            contributions[ui].push(section);
        }
    }
    super::parallel_map(
        units
            .iter_mut()
            .zip(&contributions)
            .filter(|(_, sections)| !sections.is_empty())
            .collect(),
        |(unit, _)| unit.relocs.len(),
        RELOCATIONS_PER_WORKER,
        |(unit, sections)| {
            for section in sections {
                let (filtered, _) = &filtered[section];
                unit.relocs.retain_mut(|r| {
                    if r.section != *section {
                        return true;
                    }
                    if let Some(at) = filtered.offset(r.offset) {
                        r.offset = at;
                        true
                    } else {
                        false
                    }
                });
                if !live.contains(section) {
                    unit.rewrite_metadata_symbols(*section, |offset| filtered.offset(offset));
                }
            }
        },
    );
    let mut referenced = BTreeMap::new();
    let mut compacted = BTreeMap::new();
    let mut unwind = Vec::with_capacity(filtered.len());
    for (section, (filtered, records)) in filtered {
        compacted.insert(section, records);
        unwind.push((section, filtered));
    }
    for (section, filtered) in &mut unwind {
        let section = *section;
        let data = std::mem::take(&mut filtered.data);
        if live.contains(&section) {
            referenced.insert(section, (sections[section].size != 0).then_some(&*filtered));
        }
        sections[section].data = data.into();
        sections[section].size = sections[section].data.len() as u64;
        if sections[section].size > 0 {
            live.insert(section);
        }
    }
    if !referenced.is_empty() {
        rewrite_frame_references(units, globals, &live, frames, &referenced)?;
        if referenced.values().any(Option::is_none) {
            // An empty CRT registration marker must point at the following
            // record, even across an alignment gap, and a walk needs a sentinel.
            let mut next = None;
            for &i in frames.keys().rev().filter(|i| live.contains(i)) {
                let section = &mut sections[i];
                if let Some(align) = next {
                    if section.size == 0 {
                        section.align = section.align.max(align);
                    }
                } else {
                    section.size = super::end(section.size, 4)?;
                    section.data.to_mut().extend_from_slice(&[0; 4]);
                }
                next = Some(section.align);
            }
        }
        for (section, mapping) in referenced {
            if let Some(filtered) = mapping {
                for &ui in frame_units.get(&section).into_iter().flatten() {
                    units[ui].rewrite_metadata_symbols(section, |offset| filtered.offset(offset));
                }
            }
        }
    }
    if let Some((section, table)) = sframe {
        // The table itself is metadata, not a root for its code. Keep an empty
        // header so the producer/section/program-header contract stays explicit.
        let targets = sframe_targets
            .as_mut()
            .ok_or(".sframe: missing original bindings")?;
        let indices = table.live_indices(targets, |section| live.contains(&section));
        table.reconstruct(targets, indices, *section, sections, units)?;
        live.insert(*section);
        for u in units.iter_mut() {
            u.rewrite_metadata_symbols(*section, |_| None);
        }
    }
    let mut remap = vec![None; sections.len()];
    for (kept, section) in live.iter().enumerate() {
        remap[section] = Some(kept);
    }
    let mut marks = remap.iter();
    sections.retain(|_| marks.next().expect("one mark for each section").is_some());
    super::parallel_map(
        units.iter_mut().enumerate().collect(),
        |(_, unit)| unit.relocs.len() + unit.symbols.bound(),
        RELOCATIONS_PER_WORKER,
        |(ui, u)| {
            // Preserve the symbols of live relocations as well as canonical
            // winners.
            let mut related = vec![false; u.symbols.bound()];
            u.relocs.retain_mut(|r| {
                if let Some(at) = remap[r.section] {
                    r.section = at;
                    if let Some(related) = related.get_mut(r.symbol) {
                        *related = true;
                    }
                    true
                } else {
                    false
                }
            });
            u.sections.retain(|_, at| {
                if let Some(new) = remap[*at] {
                    *at = new;
                    true
                } else {
                    false
                }
            });
            u.symbols.retain(|&si, s| {
                let wanted = related[si]
                    || symbols[ids.id(ui, si).expect("original symbol")].load(Ordering::Relaxed);
                match s.section {
                    SymbolSection::Section(i) => {
                        // Offsets between debug sections name their symbols.
                        if u.sections.contains_key(&i.0)
                            || u.consumed_properties.contains(&i.0)
                            || u.debug.iter().any(|d| d.section == i.0)
                        {
                            true
                        } else if s.global() && wanted {
                            s.section = SymbolSection::Undefined;
                            true
                        } else {
                            false
                        }
                    }
                    SymbolSection::Undefined | SymbolSection::Common => wanted,
                    _ => true,
                }
            });
        },
    );
    globals.retain(|(u, raw)| units[u].symbols.contains_key(&raw));
    *frames = compacted
        .into_iter()
        .filter_map(|(i, frames)| Some((remap[i]?, frames)))
        .collect();
    if let Some((section, _)) = sframe {
        *section = remap[*section].ok_or(".sframe: metadata was discarded")?;
        sframe_targets.as_mut().unwrap().remap(&remap)?;
    }
    Ok(remap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::elf::{Reloc, slots::Slots};

    #[test]
    fn sparse_raw_weak_identity_survives_dense_marking() {
        let section = |name: &'static str| Section {
            merge: None,
            name: name.into(),
            flags: 6,
            kind: 1,
            align: 1,
            size: 1,
            bss: false,
            data: vec![0xc3].into(),
            offset: 0,
            file_offset: 0,
        };
        let symbol = |name: &'static str, input, info| Symbol {
            name,
            section: SymbolSection::Section(object::SectionIndex(input)),
            value: 0,
            size: 1,
            info,
            other: 0,
            id: crate::elf::UNBOUND,
        };
        let mut sections = vec![
            section(".text"),
            section(".text.weak"),
            section(".text.strong"),
        ];
        let mut units = [
            Unit {
                name: "weak.o".into(),
                sections: Slots::from_iter([(8, 0), (9, 1)]),
                symbols: Slots::from_iter([
                    (8, symbol("_start", 8, 0x12)),
                    (9, symbol("choice", 9, 0x22)),
                ]),
                relocs: vec![Reloc {
                    section: 0,
                    offset: 0,
                    symbol: 9,
                    kind: object::elf::R_X86_64_64,
                    addend: 0,
                }],
                consumed_properties: BTreeSet::new(),
                groups: BTreeMap::new(),
                debug: Vec::new(),
                linked: Vec::new(),
            },
            Unit {
                name: "strong.o".into(),
                sections: Slots::from_iter([(9, 2)]),
                symbols: Slots::from_iter([
                    (9, symbol("choice", 9, 0x12)),
                    // Prebinding must not diagnose an unreferenced, unmapped symbol.
                    (8, symbol("unused", 123, 0x12)),
                ]),
                relocs: vec![],
                consumed_properties: BTreeSet::new(),
                groups: BTreeMap::new(),
                debug: Vec::new(),
                linked: Vec::new(),
            },
        ];
        let mut globals = crate::elf::Globals::from_iter([
            ("_start", (0, 8)),
            ("choice", (1, 9)),
            ("unused", (1, 8)),
        ]);
        let remap = collect(
            &mut sections,
            &mut units,
            &mut BTreeMap::new(),
            &mut globals,
            Roots {
                entry: "_start",
                undefined: &[],
                exports: crate::elf::Exports::default(),
            },
            &mut None,
            &mut None,
        )
        .unwrap();
        assert_eq!(remap, [Some(0), None, Some(1)]);
        assert_eq!(units[0].relocs[0].symbol, 9);
        assert_eq!(units[0].symbols[&9].section, SymbolSection::Undefined);
        assert_eq!(
            units[1].symbols[&9].section,
            SymbolSection::Section(object::SectionIndex(9))
        );
        assert!(!units[1].symbols.contains_key(&(8)));
        assert_eq!(globals.get("choice"), Some((1, 9)));
    }

    #[test]
    fn prebinding_matches_lazy_symbol_and_section_selection() {
        let symbol = |name: &'static str, section, info| Symbol {
            name,
            section,
            info,
            value: u64::MAX,
            size: u64::MAX,
            other: 0,
            id: crate::elf::UNBOUND,
        };
        let mut units = vec![];
        for (sparse, raw_section) in [(false, 1), (true, 900)] {
            let offset = if sparse { 1000 } else { 0 };
            units.push(Unit {
                name: "bindings.o".into(),
                sections: Slots::from_iter([(raw_section, 0)]),
                symbols: Slots::from_iter([
                    (
                        offset,
                        symbol(
                            "choice",
                            SymbolSection::Section(object::SectionIndex(raw_section)),
                            0x22,
                        ),
                    ),
                    (offset + 1, symbol("choice", SymbolSection::Absolute, 0)),
                    (offset + 2, symbol("common", SymbolSection::Common, 0x11)),
                    (offset + 3, symbol("choice", SymbolSection::Undefined, 0x12)),
                    // An invalid unused definition is not validated by prebinding.
                    (
                        offset + 4,
                        symbol(
                            "unused",
                            SymbolSection::Section(object::SectionIndex(123)),
                            0x12,
                        ),
                    ),
                ]),
                relocs: vec![],
                consumed_properties: BTreeSet::new(),
                groups: BTreeMap::new(),
                debug: Vec::new(),
                linked: Vec::new(),
            });
        }
        let globals = crate::elf::Globals::from_iter([("choice", (1, 1000)), ("common", (0, 2))]);
        let ids = Symbols::new(&units, &globals);
        for (ui, unit) in units.iter().enumerate() {
            for (raw, symbol) in unit.symbols.iter() {
                let key = if symbol.global() {
                    globals.get(symbol.name).unwrap_or((ui, raw))
                } else {
                    (ui, raw)
                };
                let id = ids.id(ui, raw).unwrap();
                assert_eq!(ids.key(id), (ui, raw));
                let winner = ids.id(key.0, key.1).unwrap();
                assert_eq!(ids.canonical(ui, raw).unwrap(), winner);
                let expected = match units[key.0].symbols[&key.1].section {
                    SymbolSection::Section(input) => units[key.0].sections.get(&input.0).copied(),
                    _ => None,
                };
                assert_eq!(ids.target(winner), expected);
            }
            for hole in [5000, usize::MAX] {
                assert!(ids.id(ui, hole).is_none());
            }
        }
        assert!(ids.id(1, 0).is_none(), "a hole before the first symbol");
    }

    #[test]
    fn sparse_alias_mappings_rewrite_a_contributing_unit_only_once() {
        let code = 30;
        let dead = code - 1;
        let frame = code - 2;
        let alias = code - 3;
        let mut data = Vec::new();
        for word in [12u32, 0] {
            data.extend_from_slice(&word.to_le_bytes());
        }
        data.extend_from_slice(&[1, 0, 1, 120, 16, 0, 0, 0]);
        for cie in [20u32, 44] {
            data.extend_from_slice(&20u32.to_le_bytes());
            data.extend_from_slice(&cie.to_le_bytes());
            data.extend_from_slice(&0u64.to_le_bytes());
            data.extend_from_slice(&1u64.to_le_bytes());
        }
        let section = |name: &'static str, flags, data: Vec<u8>| Section {
            merge: None,
            name: name.into(),
            flags,
            kind: 1,
            align: 8,
            size: data.len() as u64,
            bss: false,
            data: data.into(),
            offset: 0,
            file_offset: 0,
        };
        let mut frames = BTreeMap::from([(2, unwind::Frames::parse(&data).unwrap())]);
        let mut sections = vec![
            section(".text", 6, vec![0xc3]),
            section(".text.dead", 6, vec![0xc3]),
            section(".eh_frame", 2, data),
        ];
        let symbol = |name: &'static str, input, value, size, info| super::super::Symbol {
            name,
            section: SymbolSection::Section(object::SectionIndex(input)),
            value,
            size,
            info,
            other: 0,
            id: crate::elf::UNBOUND,
        };
        let mut units = [Unit {
            name: "sparse.o".into(),
            sections: Slots::from_iter([(code, 0), (dead, 1), (frame, 2), (alias, 2)]),
            symbols: Slots::from_iter([
                (1, symbol("_start", code, 0, 1, 0x12)),
                (2, symbol("dead", dead, 0, 1, 2)),
                (3, symbol("record", alias, 40, 24, 0)),
                (4, symbol("", frame, 0, 64, 3)),
            ]),
            relocs: [(24, 2), (48, 1)]
                .into_iter()
                .map(|(offset, symbol)| Reloc {
                    section: 2,
                    offset,
                    symbol,
                    kind: object::elf::R_X86_64_64,
                    addend: 0,
                })
                .collect(),
            consumed_properties: BTreeSet::new(),
            groups: BTreeMap::new(),
            debug: Vec::new(),
            linked: Vec::new(),
        }];
        let mut globals = crate::elf::Globals::from_iter([("_start", (0, 1))]);
        let remap = collect(
            &mut sections,
            &mut units,
            &mut frames,
            &mut globals,
            Roots {
                entry: "_start",
                undefined: &[],
                exports: crate::elf::Exports::default(),
            },
            &mut None,
            &mut None,
        )
        .unwrap();
        assert_eq!(remap, [Some(0), None, Some(1)]);
        assert_eq!(sections[1].size, 40);
        assert_eq!(
            units[0]
                .sections
                .iter()
                .map(|(k, &v)| (k, v))
                .collect::<Vec<_>>(),
            [(alias, 1), (frame, 1), (code, 0)]
        );
        assert_eq!(units[0].relocs.len(), 1);
        assert_eq!(
            (units[0].relocs[0].section, units[0].relocs[0].offset),
            (1, 24)
        );
        assert_eq!(
            (units[0].symbols[&3].value, units[0].symbols[&3].size),
            (16, 24)
        );
        assert_eq!(
            (units[0].symbols[&4].value, units[0].symbols[&4].size),
            (0, 0)
        );
        assert!(!units[0].symbols.contains_key(&2));
        assert!(frames.contains_key(&1));
    }

    #[test]
    fn reference_index_preserves_each_original_scan_and_stops_at_first_error() {
        // Include sparse selected indices and multiple distinct errors. Each
        // query must match a fresh fallible scan, even when another target had
        // a reference before the error.
        let choices = [
            Ok(None),
            Ok(Some(0)),
            Ok(Some(usize::MAX)),
            Err("first".into()),
            Err("second".into()),
        ];
        for mut pattern in 0..choices.len().pow(4) {
            let targets: Vec<_> = (0..4)
                .map(|_| {
                    let target = choices[pattern % choices.len()].clone();
                    pattern /= choices.len();
                    target
                })
                .collect();
            let index = ReferenceTargets::new(targets.iter().cloned());
            for section in [0, 1, usize::MAX] {
                let mut expected = Ok(false);
                for target in &targets {
                    match target {
                        Ok(Some(at)) if *at == section => {
                            expected = Ok(true);
                            break;
                        }
                        Err(error) => {
                            expected = Err(error.clone());
                            break;
                        }
                        _ => {}
                    }
                }
                assert_eq!(index.contains(section), expected, "{targets:?} / {section}");
            }
        }
        let targets = std::iter::once(Err("invalid GC relocation symbol".into())).chain(
            std::iter::once_with(|| panic!("validated past first error")),
        );
        assert_eq!(
            ReferenceTargets::new(targets).contains(0),
            Err("invalid GC relocation symbol".into())
        );
    }

    #[test]
    fn unwind_index_preserves_first_owner_and_all_edges_in_input_order() {
        let units: [&[(usize, u64)]; 2] = [
            &[(2, 40), (2, 32), (2, 16), (2, 40), (2, 32)],
            &[(2, 32), (2, 40), (2, 16), (2, 48)],
        ];
        let fields = units.iter().enumerate().flat_map(|(ui, fields)| {
            let fields = fields.iter().enumerate();
            fields.map(move |(ri, &at)| (at, (ui, ri)))
        });
        let index = UnwindRelocations::new(fields.collect());
        let offsets = |section| -> BTreeSet<u64> {
            let relocs = index.section(section).iter();
            relocs.map(|&((_, offset), _)| offset).collect()
        };
        assert_eq!(offsets(2), BTreeSet::from([16, 32, 40, 48]));
        assert!(offsets(3).is_empty());
        assert_eq!(index.first(2, 32), Some((0, 1)));
        assert_eq!(index.first(2, 48), Some((1, 3)));
        assert_eq!(index.first(2, 24), None);
        assert_eq!(index.first(3, 16), None);
        // Duplicates at non-PC fields in both units are all retained; every
        // duplicate at the PC is excluded, and unrelated fields stay excluded.
        assert_eq!(
            index.edges(2, 32, &[16, 32, 40]),
            [(0, 0), (0, 2), (0, 3), (1, 1), (1, 2)]
        );
    }
}
