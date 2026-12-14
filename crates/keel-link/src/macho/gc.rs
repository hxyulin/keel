//! Collection over original contribution IDs, before output sections exist.
//!
//! Each section splits into units, the collector's nodes. Unwind metadata
//! splits into records. A section of an object with
//! MH_SUBSECTIONS_VIA_SYMBOLS splits into atoms that start at its symbols.
//! Any other section is one atom.
use super::{
    read::{self, Fixup, Operation, Reader, Reloc, Section},
    unwind::{cie_offset, dwarf_length},
    *,
};

mod icf;

/// Unit `ui` of a section, or a common.
#[derive(Clone, Copy)]
enum Node<'a> {
    Unit(usize, usize, usize),
    Common(&'a str),
    Unwind(usize, usize),
}
/// Dense graph identity; descriptors are stored once in Graph::nodes.
#[derive(Clone, Copy, PartialEq, Eq)]
struct NodeId(u32);
impl NodeId {
    fn index(self) -> usize {
        self.0 as usize
    }
}
/// Where a reference lands, before it is mapped to a node.
#[derive(Clone, Copy)]
enum Place<'a> {
    /// An offset in section `.1` of object `.0`.
    In(usize, usize, usize),
    Common(&'a str),
}
#[derive(Clone)]
struct Unit {
    start: usize,
    end: usize,
    /// An FDE's CIE, by offset.
    cie: Option<usize>,
}
/// A section's units, with its relocations bucketed by unit.
struct Parts {
    /// Sorted by start and disjoint. Atoms tile the section; records may
    /// leave gaps.
    units: Vec<Unit>,
    records: bool,
    /// Whether the section may split into atoms at symbols.
    split: bool,
    buckets: Buckets,
}
/// The edges of a section's units, found before marking. Unit `ui` has
/// `nodes[starts[ui]..starts[ui + 1]]` and the undefined symbols it demands,
/// `demands[demand_starts[ui]..demand_starts[ui + 1]]`.
struct Known {
    starts: Vec<u32>,
    nodes: Vec<NodeId>,
    demand_starts: Vec<u32>,
    demands: Vec<u32>,
}
impl Known {
    fn nodes(&self, ui: usize) -> &[NodeId] {
        &self.nodes[self.starts[ui] as usize..self.starts[ui + 1] as usize]
    }
    fn demands(&self, ui: usize) -> &[u32] {
        &self.demands[self.demand_starts[ui] as usize..self.demand_starts[ui + 1] as usize]
    }
}
/// A contiguous run needs only a range per unit. Native operations are
/// already decoded. Mach-O records still go through the foreign decoder.
enum Buckets {
    Ordered(Vec<std::ops::Range<usize>>),
    Descending(Vec<std::ops::Range<usize>>),
    Indexed {
        relocs: Vec<Vec<u32>>,
        fixups: Vec<Vec<u32>>,
    },
}
impl Buckets {
    fn relocation(&self, unit: usize, index: usize) -> Option<usize> {
        match self {
            Self::Ordered(ranges) | Self::Descending(ranges) => {
                let range = &ranges[unit];
                (index < range.len()).then(|| range.start + index)
            }
            Self::Indexed { relocs, .. } => relocs[unit].get(index).map(|&i| i as usize),
        }
    }
    fn fixup(&self, unit: usize, index: usize) -> Option<usize> {
        match self {
            Self::Ordered(_) | Self::Descending(_) => self.relocation(unit, index),
            Self::Indexed { fixups, .. } => fixups[unit].get(index).map(|&i| i as usize),
        }
    }
}
impl Parts {
    fn whole(s: &Section, split: bool) -> Self {
        Self {
            units: vec![Unit {
                start: 0,
                end: s.size,
                cie: None,
            }],
            records: false,
            split,
            buckets: Buckets::Ordered(Vec::new()),
        }
    }
    /// The unit whose bytes contain `offset`.
    fn find(&self, offset: usize) -> Option<usize> {
        let i = self.units.partition_point(|u| u.start <= offset);
        i.checked_sub(1).filter(|&i| offset < self.units[i].end)
    }
    /// The atom a symbol at `offset` belongs to: the last one starting at or
    /// before it, so a label at an atom's end belongs to the next atom.
    fn atom(&self, offset: usize) -> usize {
        self.units
            .partition_point(|u| u.start <= offset)
            .saturating_sub(1)
    }
    fn starting_at(&self, start: usize) -> Option<usize> {
        self.units.binary_search_by_key(&start, |u| u.start).ok()
    }
    /// Bucket `s`'s relocations by unit. A fixup belongs to one unit in its
    /// entirety. Otherwise dropping its unit could silently remove a write
    /// into a surviving neighbor, or reinterpret it after compaction. Dead
    /// units are validated too, before pruning.
    fn bucket(&mut self, s: &Section) -> Result<()> {
        // Native ingestion validates disjoint, ascending fixups before GC.
        let ordered = s.relocs.iter().all(|r| r.operation != Operation::Foreign);
        // Mach-O usually stores relocations in descending address order.
        // Keep prefix/pair handling and unordered records on the indexed path.
        let descending = !ordered
            && s.descending_relocations
            && !s
                .relocs
                .iter()
                .any(|r| matches!(r.kind, read::ADDEND | read::SUBTRACTOR));
        if ordered || descending {
            let mut ranges = vec![0..0; self.units.len()];
            let mut ui = if descending {
                self.units.len().saturating_sub(1)
            } else {
                0
            };
            for (at, rel) in s.relocs.iter().enumerate() {
                let offset = rel.offset as usize;
                if descending {
                    while ui > 0 && offset < self.units[ui].start {
                        ui -= 1;
                    }
                } else {
                    while ui < self.units.len() && offset >= self.units[ui].end {
                        ui += 1;
                    }
                }
                let found = self
                    .units
                    .get(ui)
                    .filter(|u| u.start <= offset && offset < u.end);
                self.validate_relocation(found, rel)?;
                let range = &mut ranges[ui];
                if range.start == range.end {
                    range.start = at;
                }
                range.end = at + 1;
            }
            self.buckets = if descending {
                Buckets::Descending(ranges)
            } else {
                Buckets::Ordered(ranges)
            };
        } else {
            let mut relocs = vec![Vec::new(); self.units.len()];
            let mut fixups = vec![Vec::new(); self.units.len()];
            let mut next_fixup = 0;
            for (at, rel) in s.relocs.iter().enumerate() {
                let found = self.find(rel.offset as usize);
                self.validate_relocation(found.map(|ui| &self.units[ui]), rel)?;
                let ui = found.expect("validated relocation belongs to a unit");
                relocs[ui].push(at as u32);
                // Prefix/pair records consume the next relocation too.
                if at == next_fixup {
                    fixups[ui].push(at as u32);
                    let paired = rel.operation == Operation::Foreign
                        && matches!(rel.kind, read::ADDEND | read::SUBTRACTOR)
                        && read::fixups(&s.relocs[at..], 0..usize::MAX)
                            .next()
                            .is_some_and(|f| f.is_ok());
                    next_fixup = at + 1 + paired as usize;
                }
            }
            self.buckets = Buckets::Indexed { relocs, fixups };
        }
        Ok(())
    }
    fn validate_relocation(&self, unit: Option<&Unit>, rel: &Reloc) -> Result<()> {
        let Some(unit) = unit else {
            return fail(if self.records {
                "dead_strip: relocation outside an unwind record"
            } else {
                "dead_strip: relocation outside its section"
            });
        };
        if (rel.offset as usize)
            .checked_add(rel.width as usize)
            .is_none_or(|end| end > unit.end)
        {
            return fail(if self.records {
                "dead_strip: relocation crosses an unwind record boundary"
            } else {
                "dead_strip: relocation crosses a linker atom"
            });
        }
        if rel.operation == Operation::PagePair
            && (rel.aux as usize + 4 > unit.end || (rel.aux as usize) < unit.start)
        {
            return fail("dead_strip: paired relocation crosses a linker atom");
        }
        Ok(())
    }
}
/// Whether a symbol names the start of an atom: a definition that is not an
/// alternate entry or a temporary label.
fn starts_atom(s: &Symbol) -> bool {
    s.kind & 0xe == 0xe && s.desc & 0x200 == 0 && !temporary_label(&s.name)
}
/// Assembler-local names: `L` labels and `ltmp` section anchors. They start
/// no atom and get no debug-map entry.
pub(crate) fn temporary_label(name: &str) -> bool {
    name.starts_with('L') || name.starts_with("ltmp")
}
/// Whether section `s` of an object may split into atoms at its symbols.
/// Unwind metadata splits into records instead. Module initializer and
/// no-dead-strip sections are roots as a whole, and DWARF is never linked.
fn splits(o: &Object, s: &Section) -> bool {
    o.subsections
        && s.segment != "__DWARF"
        && s.flags & 0x10000000 == 0
        && !matches!(s.flags & 255, 9 | 0xa)
}
struct Graph<'a, 'data> {
    linker: &'a Linker<'data>,
    /// `parts[object][section]`.
    parts: Vec<Vec<Parts>>,
    /// `first[object][section]` is the node id of the section's first unit.
    first: Vec<Vec<usize>>,
    /// Common node ids, after every section's nodes.
    common_ids: BTreeMap<&'a str, usize>,
    nodes: Vec<Node<'a>>,
    /// One bit per node: whether it is a unit of unwind metadata.
    record_nodes: Vec<u64>,
    unwind_first: Vec<usize>,
    /// The records owned by each code atom, by node id.
    owner_starts: Vec<u32>,
    owners: Vec<NodeId>,
    demanded: Vec<Vec<bool>>,
    /// Targets after coalescing. An outer None defers a resolution error
    /// until a live edge actually needs the symbol.
    targets: Vec<Vec<Option<Option<NodeId>>>>,
}
impl<'a, 'data> Graph<'a, 'data> {
    fn records(&self, oi: usize, si: usize) -> bool {
        self.parts[oi][si].records
    }
    fn is_record(&self, node: NodeId) -> bool {
        self.record_nodes[node.index() / 64] >> (node.index() % 64) & 1 != 0
    }
    fn id(&self, node: Node<'_>) -> NodeId {
        let index = match node {
            Node::Unit(oi, si, ui) => self.first[oi][si] + ui,
            Node::Common(name) => self.common_ids[name],
            Node::Unwind(o, r) => self.unwind_first[o] + r,
        };
        NodeId(u32::try_from(index).expect("validated graph node count"))
    }
    fn node(&self, place: Place<'a>) -> Result<NodeId> {
        match place {
            Place::Common(name) => Ok(self.id(Node::Common(name))),
            Place::In(oi, si, offset) => {
                let parts = &self.parts[oi][si];
                let ui = if parts.records {
                    parts
                        .find(offset)
                        .ok_or("dead_strip: reference outside an unwind record")?
                } else {
                    parts.atom(offset)
                };
                Ok(self.id(Node::Unit(oi, si, ui)))
            }
        }
    }
    fn resolve_node(&self, oi: usize, si: usize) -> Result<Option<NodeId>> {
        self.place(oi, si)?.map(|p| self.node(p)).transpose()
    }
    /// Resolve without marking the symbol as demanded.
    fn resolved(&self, oi: usize, si: usize) -> Result<Option<NodeId>> {
        match self.targets[oi]
            .get(si)
            .ok_or("relocation symbol index out of range")?
        {
            Some(node) => Ok(*node),
            None => self.resolve_node(oi, si),
        }
    }
    /// What [`Graph::edges`] finds for each unit of a section, without side
    /// effects. `None` when a unit's edges would fail, so that marking reports
    /// the error in traversal order.
    fn known(&self, oi: usize, si: usize) -> Option<Known> {
        let object = &self.linker.objects[oi];
        let s = &object.sections[si];
        let p = &self.parts[oi][si];
        if s.segment == "__DWARF" {
            return None;
        }
        let records = p.records;
        let mut known = Known {
            starts: Vec::with_capacity(p.units.len() + 1),
            nodes: Vec::with_capacity(s.relocs.len()),
            demand_starts: Vec::with_capacity(p.units.len() + 1),
            demands: Vec::new(),
        };
        known.starts.push(0);
        known.demand_starts.push(0);
        // Graph::edge_node.
        let edge = |known: &mut Known, r: &Reloc, pointer: bool| -> Option<()> {
            let node = if r.external {
                let symbol = object.symbols.get(r.symbol as usize)?;
                if records && symbol.kind & 0xe == 0xe {
                    self.definition(oi, r.symbol as usize)
                        .map(|p| self.node(p))
                        .transpose()
                        .ok()?
                } else {
                    if symbol.kind & 0xe == 0 && symbol.value == 0 {
                        known.demands.push(r.symbol);
                    }
                    self.resolved(oi, r.symbol as usize).ok()?
                }
            } else {
                let place = self.local_target(oi, r, &s.data, pointer).ok()?;
                place.map(|p| self.node(p)).transpose().ok()?
            };
            known.nodes.extend(node);
            Some(())
        };
        // A difference against a local anchor in unwind metadata's own
        // section is arithmetic, not an edge.
        let anchored = |minus: u32| -> Option<bool> {
            let anchor = object.symbols.get(minus as usize)?;
            Some(
                records
                    && anchor.kind & 0xe == 0xe
                    && anchor.kind & 1 == 0
                    && anchor.section == si + 1,
            )
        };
        // Graph::native_edges.
        let native = |known: &mut Known, r: &Reloc| -> Option<()> {
            if r.operation == Operation::Difference && !anchored(r.aux)? {
                let mut minus = r.clone();
                minus.symbol = r.aux;
                minus.kind = 1;
                edge(known, &minus, false)?;
            }
            edge(known, r, false)
        };
        for ui in 0..p.units.len() {
            if let Buckets::Ordered(ranges) = &p.buckets {
                for r in &s.relocs[ranges.get(ui)?.clone()] {
                    native(&mut known, r)?;
                }
            } else {
                let mut i = 0;
                while let Some(at) = p.buckets.fixup(ui, i) {
                    i += 1;
                    match read::fixups(&s.relocs[at..], 0..usize::MAX).next()?.ok()? {
                        Fixup::Difference { minus, plus } => {
                            if !anchored(minus.symbol)? {
                                edge(&mut known, &minus, false)?;
                            }
                            edge(&mut known, &plus, false)?;
                        }
                        Fixup::Native(r) => native(&mut known, &r)?,
                        Fixup::Single { reloc: r, .. } => {
                            if r.kind > 9 {
                                return None;
                            }
                            let pointer = r.kind == read::UNSIGNED && (r.width as usize) == 8;
                            edge(&mut known, &r, pointer)?;
                        }
                    }
                }
            }
            known.starts.push(u32::try_from(known.nodes.len()).ok()?);
            known
                .demand_starts
                .push(u32::try_from(known.demands.len()).ok()?);
        }
        Some(known)
    }
    #[inline]
    fn symbol(&mut self, oi: usize, si: usize) -> Result<Option<NodeId>> {
        let node = self.resolved(oi, si)?;
        self.demanded[oi][si] = true;
        Ok(node)
    }
    /// Where symbol `si` of object `oi` is defined, without demanding it.
    fn place(&self, oi: usize, si: usize) -> Result<Option<Place<'a>>> {
        let linker = self.linker;
        let s = linker.objects[oi]
            .symbols
            .get(si)
            .ok_or("relocation symbol index out of range")?;
        let (oi, si) = if s.kind & 1 != 0 || s.kind & 0xe == 0 {
            match linker.global_target(oi, si) {
                Some(Target::Definition(o, s)) => (o, s),
                Some(Target::Header) => return Ok(None),
                None if self.common_ids.contains_key(s.name.as_ref()) => {
                    return Ok(Some(Place::Common(s.name.as_ref())));
                }
                None => return Ok(None), // imports and synthesized boundaries resolve after GC
                _ => return fail("dead_strip: unexpected pre-layout symbol target"),
            }
        } else {
            (oi, si)
        };
        Ok(self.definition(oi, si))
    }
    fn definition(&self, oi: usize, si: usize) -> Option<Place<'a>> {
        let s = &self.linker.objects[oi].symbols[si];
        if s.kind & 0xe == 2 {
            return None;
        }
        let section = &self.linker.objects[oi].sections[s.section - 1];
        Some(Place::In(
            oi,
            s.section - 1,
            (s.value - section.address) as usize,
        ))
    }
    /// Where a relocation lands, without demanding its symbol.
    fn target(
        &self,
        oi: usize,
        r: &Reloc,
        data: &[u8],
        pointer: bool,
    ) -> Result<Option<Place<'a>>> {
        if r.external {
            return self.place(oi, r.symbol as usize);
        }
        self.local_target(oi, r, data, pointer)
    }
    /// [`Graph::target`] of a section-relative relocation.
    fn local_target(
        &self,
        oi: usize,
        r: &Reloc,
        data: &[u8],
        pointer: bool,
    ) -> Result<Option<Place<'a>>> {
        let si = (r.symbol as usize)
            .checked_sub(1)
            .ok_or("relocation section ordinal out of range")?;
        let section = self.linker.objects[oi]
            .sections
            .get(si)
            .ok_or("relocation section ordinal out of range")?;
        // Local pointer payloads carry original object addresses, not symbol
        // IDs. Other section-relative fields reach only unsplit sections, where
        // the addend cannot change the target node.
        let offset = if pointer {
            Reader(data)
                .u64(r.offset as usize)?
                .checked_sub(section.address)
                .ok_or("dead_strip: local pointer precedes its input section")? as usize
        } else {
            0
        };
        if self.records(oi, si) {
            return fail(
                "dead_strip: local section relocation into unwind metadata is unsupported; use explicit symbol differences",
            );
        }
        if pointer && offset > section.size {
            return fail("dead_strip: local pointer outside its input section");
        }
        if !pointer && self.parts[oi][si].units.len() > 1 {
            return fail(
                "dead_strip: section-relative difference into a section split at symbols is unsupported",
            );
        }
        Ok(Some(Place::In(oi, si, offset)))
    }
    /// Where a relocation in section `si` lands. Unwind metadata names its
    /// own object's copy of a definition, also when that copy is a losing
    /// weak one (see Linker::unwind_target).
    fn edge(
        &self,
        oi: usize,
        si: usize,
        r: &Reloc,
        data: &[u8],
        pointer: bool,
    ) -> Result<Option<Place<'a>>> {
        if self.records(oi, si)
            && r.external
            && self.linker.objects[oi]
                .symbols
                .get(r.symbol as usize)
                .is_some_and(|s| s.kind & 0xe == 0xe)
        {
            return Ok(self.definition(oi, r.symbol as usize));
        }
        self.target(oi, r, data, pointer)
    }
    /// Ordinary external references resolve once per symbol. Metadata's own
    /// definitions bypass global winners, so they retain their ownership path.
    fn edge_node(
        &mut self,
        oi: usize,
        si: usize,
        r: &Reloc,
        data: &[u8],
        pointer: bool,
    ) -> Result<Option<NodeId>> {
        if r.external
            && !(self.records(oi, si)
                && self.linker.objects[oi]
                    .symbols
                    .get(r.symbol as usize)
                    .is_some_and(|s| s.kind & 0xe == 0xe))
        {
            return self.symbol(oi, r.symbol as usize);
        }
        self.edge(oi, si, r, data, pointer)?
            .map(|p| self.node(p))
            .transpose()
    }
    /// Decode prefix/pair records before interpreting symbol fields. ADDEND's
    /// 24-bit symbol field is a signed number, never an edge.
    fn edges(&mut self, oi: usize, si: usize, ui: usize, edges: &mut Vec<NodeId>) -> Result<()> {
        let linker = self.linker;
        let s = &linker.objects[oi].sections[si];
        let records = self.records(oi, si);
        edges.clear();
        // Ordered buckets contain validated native operations, one per record.
        // Their symbol IDs need no object-format prefix/pair decoding.
        if let Buckets::Ordered(ranges) = &self.parts[oi][si].buckets {
            let range = ranges[ui].clone();
            for r in &s.relocs[range] {
                self.native_edges(oi, si, r, edges)?;
            }
            return Ok(());
        }
        let mut i = 0;
        while let Some(at) = self.parts[oi][si].buckets.fixup(ui, i) {
            i += 1;
            let fixup = read::fixups(&s.relocs[at..], 0..usize::MAX)
                .next()
                .expect("bucketed fixup exists");
            match fixup? {
                Fixup::Difference { minus, plus } => {
                    // Native FDE differences use a local metadata anchor. It is
                    // arithmetic, not a liveness dependency on the anchor's record.
                    let anchor = linker.objects[oi]
                        .symbols
                        .get(minus.symbol as usize)
                        .ok_or("invalid subtractor symbol")?;
                    if !(records
                        && anchor.kind & 0xe == 0xe
                        && anchor.kind & 1 == 0
                        && anchor.section == si + 1)
                        && let Some(node) = self.edge_node(oi, si, &minus, &s.data, false)?
                    {
                        edges.push(node);
                    }
                    if let Some(node) = self.edge_node(oi, si, &plus, &s.data, false)? {
                        edges.push(node);
                    }
                }
                Fixup::Native(r) => self.native_edges(oi, si, &r, edges)?,
                Fixup::Single { reloc: r, .. } => {
                    if r.kind > 9 {
                        return fail(format!(
                            "dead_strip: unsupported ARM64 relocation {}",
                            r.kind
                        ));
                    }
                    if let Some(node) = self.edge_node(
                        oi,
                        si,
                        &r,
                        &s.data,
                        r.kind == read::UNSIGNED && (r.width as usize) == 8,
                    )? {
                        edges.push(node);
                    }
                }
            }
        }
        Ok(())
    }
    #[inline]
    fn native_edges(
        &mut self,
        oi: usize,
        si: usize,
        r: &Reloc,
        edges: &mut Vec<NodeId>,
    ) -> Result<()> {
        let s = &self.linker.objects[oi].sections[si];
        let records = self.records(oi, si);
        // Native references use validated symbol IDs. Ordinary contributions
        // need only the cached graph node; metadata retains its own-copy rule.
        if !records && r.external {
            if r.operation == Operation::Difference
                && let Some(node) = self.symbol(oi, r.aux as usize)?
            {
                edges.push(node);
            }
            if let Some(node) = self.symbol(oi, r.symbol as usize)? {
                edges.push(node);
            }
            return Ok(());
        }
        if r.operation == Operation::Difference {
            let mut minus = r.clone();
            minus.symbol = r.aux;
            minus.kind = 1;
            let anchor = &self.linker.objects[oi].symbols[minus.symbol as usize];
            if !(records
                && anchor.kind & 0xe == 0xe
                && anchor.kind & 1 == 0
                && anchor.section == si + 1)
                && let Some(node) = self.edge_node(oi, si, &minus, &s.data, false)?
            {
                edges.push(node);
            }
        }
        if let Some(node) = self.edge_node(oi, si, r, &s.data, false)? {
            edges.push(node);
        }
        Ok(())
    }
    /// Mark what `pending` reaches. `keepers` names, for each folded node,
    /// the identical copy that stays: references to the folded node reach
    /// the copy instead, and the folded node's own unwind records die.
    /// Returns each node's liveness and the live commons.
    fn mark(
        &mut self,
        known: &[Vec<Option<Known>>],
        mut pending: Vec<NodeId>,
        keepers: &[u32],
    ) -> Result<(Vec<bool>, BTreeSet<String>)> {
        let objects = &self.linker.objects;
        let mut live = vec![false; self.nodes.len()];
        let mut commons = BTreeSet::new();
        let mut edges = Vec::new();
        let kept = |node: NodeId| match keepers.get(node.index()) {
            Some(&keeper) if keeper != icf::UNFOLDED => keeper as usize,
            _ => node.index(),
        };
        while let Some(node) = pending.pop() {
            let id = kept(node);
            if std::mem::replace(&mut live[id], true) {
                continue;
            }
            pending.extend_from_slice(
                &self.owners[self.owner_starts[id] as usize..self.owner_starts[id + 1] as usize],
            );
            match self.nodes[id] {
                Node::Unit(oi, si, ui) => {
                    let s = &objects[oi].sections[si];
                    let records = self.records(oi, si);
                    if !records && s.segment == "__DWARF" {
                        return fail("dead_strip: live reference into debug metadata");
                    }
                    let successors = if let Some(known) = &known[oi][si] {
                        for &demand in known.demands(ui) {
                            self.demanded[oi][demand as usize] = true;
                        }
                        known.nodes(ui)
                    } else {
                        let result = self.edges(oi, si, ui, &mut edges);
                        if records {
                            result?;
                        } else {
                            result.map_err(|e| located(e, &objects[oi].name, Some(s)))?;
                        }
                        &edges
                    };
                    if !records && successors.iter().any(|&n| self.is_record(n)) {
                        return fail(
                            "dead_strip: ordinary input relocation into moving unwind metadata is unsupported",
                        );
                    }
                    // Popping a live node does nothing, so leaving it out
                    // keeps the order in which nodes are visited.
                    pending.extend(successors.iter().filter(|&&n| !live[kept(n)]));
                    if let Some(cie) = self.parts[oi][si].units[ui].cie {
                        let c = self.parts[oi][si].starting_at(cie).unwrap();
                        pending.push(self.id(Node::Unit(oi, si, c)));
                    }
                }
                Node::Common(name) => {
                    commons.insert(name.to_string());
                }
                Node::Unwind(oi, ui) => {
                    let u = &objects[oi].unwind[ui];
                    for si in [u.personality, u.lsda].into_iter().flatten() {
                        pending.extend(self.symbol(oi, si)?);
                    }
                }
            }
        }
        Ok((live, commons))
    }
    /// [`Graph::mark`] on `workers` threads. The live nodes, the demanded
    /// symbols and the live commons are the same in every visiting order, so
    /// they do not depend on the thread count. `None` when a live node needs
    /// the serial walk: its edges were not found ahead of marking, or it is
    /// an error, which the serial walk reports in its own visiting order.
    #[allow(clippy::type_complexity)]
    fn mark_on_workers(
        &self,
        known: &[Vec<Option<Known>>],
        roots: &[NodeId],
        keepers: &[u32],
        workers: usize,
    ) -> Option<(Vec<bool>, BTreeSet<String>, Vec<Vec<bool>>)> {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
        /// Work that a busy worker gave away, and who waits for it.
        #[derive(Default)]
        struct Shared {
            chunks: Vec<Vec<u32>>,
            idle: usize,
            done: bool,
        }
        let live: Vec<AtomicBool> = self.nodes.iter().map(|_| AtomicBool::new(false)).collect();
        let demanded: Vec<Vec<AtomicBool>> = self
            .demanded
            .iter()
            .map(|symbols| symbols.iter().map(|&d| AtomicBool::new(d)).collect())
            .collect();
        // The first caller to claim a node visits it.
        let claim = |node: NodeId, stack: &mut Vec<u32>| {
            let id = match keepers.get(node.index()) {
                Some(&keeper) if keeper != icf::UNFOLDED => keeper,
                _ => node.0,
            };
            let seen = &live[id as usize];
            if !seen.load(Relaxed) && !seen.swap(true, Relaxed) {
                stack.push(id);
            }
        };
        let visit = |id: u32, stack: &mut Vec<u32>, commons: &mut Vec<&'a str>| -> Option<()> {
            let id = id as usize;
            for &record in
                &self.owners[self.owner_starts[id] as usize..self.owner_starts[id + 1] as usize]
            {
                claim(record, stack);
            }
            match self.nodes[id] {
                Node::Unit(oi, si, ui) => {
                    let parts = &self.parts[oi][si];
                    let known = known[oi][si].as_ref()?;
                    if !parts.records
                        && (self.linker.objects[oi].sections[si].segment == "__DWARF"
                            || known.nodes(ui).iter().any(|&n| self.is_record(n)))
                    {
                        return None;
                    }
                    for &demand in known.demands(ui) {
                        demanded[oi][demand as usize].store(true, Relaxed);
                    }
                    for &node in known.nodes(ui) {
                        claim(node, stack);
                    }
                    if let Some(cie) = parts.units[ui].cie {
                        claim(self.id(Node::Unit(oi, si, parts.starting_at(cie)?)), stack);
                    }
                }
                Node::Common(name) => commons.push(name),
                Node::Unwind(oi, ui) => {
                    let u = &self.linker.objects[oi].unwind[ui];
                    for si in [u.personality, u.lsda].into_iter().flatten() {
                        let node = self.resolved(oi, si).ok()?;
                        demanded[oi][si].store(true, Relaxed);
                        if let Some(node) = node {
                            claim(node, stack);
                        }
                    }
                }
            }
            Some(())
        };
        let mut shared = Shared::default();
        let mut stack = Vec::new();
        for &root in roots {
            claim(root, &mut stack);
        }
        shared.chunks.push(stack);
        let shared = std::sync::Mutex::new(shared);
        let ready = std::sync::Condvar::new();
        // Mirrors `Shared::idle`, so that a busy worker reads it without the lock.
        let hungry = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let work = || {
            let mut stack: Vec<u32> = Vec::new();
            let mut commons = Vec::new();
            loop {
                while let Some(id) = stack.pop() {
                    if failed.load(Relaxed) || visit(id, &mut stack, &mut commons).is_none() {
                        failed.store(true, Relaxed);
                        let mut shared = shared.lock().expect("mark worker panicked");
                        shared.done = true;
                        ready.notify_all();
                        return commons;
                    }
                    // Give the older half to a worker that waits.
                    if stack.len() >= 64 && hungry.load(Relaxed) != 0 {
                        let given = stack.drain(..stack.len() / 2).collect();
                        shared
                            .lock()
                            .expect("mark worker panicked")
                            .chunks
                            .push(given);
                        ready.notify_one();
                    }
                }
                let mut shared = shared.lock().expect("mark worker panicked");
                loop {
                    if shared.done {
                        return commons;
                    }
                    if let Some(chunk) = shared.chunks.pop() {
                        stack = chunk;
                        break;
                    }
                    // Every worker waits and nothing is queued: all is marked.
                    if shared.idle + 1 == workers {
                        shared.done = true;
                        ready.notify_all();
                        return commons;
                    }
                    shared.idle += 1;
                    hungry.store(shared.idle, Relaxed);
                    shared = ready.wait(shared).expect("mark worker panicked");
                    shared.idle -= 1;
                    hungry.store(shared.idle, Relaxed);
                }
            }
        };
        let commons: BTreeSet<String> = std::thread::scope(|scope| {
            let work = &work;
            let handles: Vec<_> = (1..workers).map(|_| scope.spawn(work)).collect();
            let mut commons = work();
            for handle in handles {
                commons.extend(handle.join().expect("mark worker panicked"));
            }
            commons.into_iter().map(str::to_owned).collect()
        });
        if failed.into_inner() {
            return None;
        }
        Some((
            live.into_iter().map(AtomicBool::into_inner).collect(),
            commons,
            demanded
                .into_iter()
                .map(|symbols| symbols.into_iter().map(AtomicBool::into_inner).collect())
                .collect(),
        ))
    }
    /// The owner of each unwind record of object `oi`, in record order: the
    /// code section and byte range of its function, then the record's node.
    /// Ownership demands no symbol: a dead record's references must not
    /// become import or common demand.
    #[allow(clippy::type_complexity)]
    fn record_owners(&self, oi: usize) -> Result<Vec<(usize, usize, usize, usize, Node<'a>)>> {
        let object = &self.linker.objects[oi];
        let mut owned = Vec::new();
        for (si, section) in object.sections.iter().enumerate() {
            if !self.records(oi, si) {
                continue;
            }
            let compact = section.name == "__compact_unwind";
            let units = &self.parts[oi][si].units;
            for (ri, r) in units.iter().enumerate() {
                if !compact && r.cie.is_none() {
                    continue;
                }
                let (o, sec, start, end) = self
                    .owner(oi, si, ri, r.start + if compact { 0 } else { 8 }, !compact)
                    .map_err(|e| located(e, &object.name, None))?;
                owned.push((o, sec, start, end, Node::Unit(oi, si, ri)));
                if let Some(cie) = r.cie {
                    let c = self.parts[oi][si]
                        .starting_at(cie)
                        .filter(|&c| units[c].cie.is_none())
                        .ok_or("invalid FDE CIE pointer")?;
                    super::unwind::validate_cie(&section.data, units[c].start)?;
                }
            }
        }
        Ok(owned)
    }
    /// The function range that record `ri` describes: its code section and
    /// the byte range in it.
    fn owner(
        &self,
        oi: usize,
        si: usize,
        ri: usize,
        field: usize,
        fde: bool,
    ) -> Result<(usize, usize, usize, usize)> {
        let linker = self.linker;
        let s = &linker.objects[oi].sections[si];
        let matches: Vec<_> = (0..)
            .map_while(|i| self.parts[oi][si].buckets.relocation(ri, i))
            .map(|at| &s.relocs[at])
            .filter(|r| (r.offset as usize) == field)
            .collect();
        let native_difference =
            fde && matches.len() == 1 && matches[0].operation == Operation::Difference;
        let negative_id = if native_difference {
            matches[0].aux as usize
        } else {
            matches.first().map_or(0, |r| r.symbol as usize)
        };
        let rel = if fde {
            if !native_difference
                && (matches.len() != 2
                    || matches[0].kind != 1
                    || matches[1].kind != 0
                    || !matches[1].external
                    || !matches[0].external
                    || matches[0].pc
                    || matches[1].pc
                    || (matches[0].width as usize) != 8
                    || (matches[1].width as usize) != 8)
            {
                return fail(
                    "dead_strip: implicit/foreign eh_frame FDE ownership requires native-width SUBTRACTOR/UNSIGNED fixups",
                );
            }
            // The native pcrel field may subtract its own label or a section
            // anchor with an offset folded into the payload. Rebuild remaps both.
            let negative = linker.objects[oi]
                .symbols
                .get(negative_id)
                .ok_or("invalid FDE subtractor symbol")?;
            if negative.kind & 0xe != 0xe || negative.kind & 1 != 0 || negative.section != si + 1 {
                return fail(
                    "dead_strip: FDE subtractor must be a local anchor in its own section",
                );
            }
            if native_difference {
                matches[0]
            } else {
                matches[1]
            }
        } else {
            if matches.len() != 1
                || matches[0].kind != 0
                || matches[0].pc
                || (matches[0].width as usize) != 8
            {
                return fail(
                    "dead_strip: compact unwind ownership requires one UNSIGNED function pointer",
                );
            }
            matches[0]
        };
        let owner = self
            .edge(oi, si, rel, &s.data, !fde && !rel.external)?
            .ok_or("dead_strip: unwind owner is not an input definition")?;
        if let Place::In(o, sec, _) = owner
            && !self.records(o, sec)
        {
            let code = &linker.objects[o].sections[sec];
            if code.segment == "__TEXT" && code.flags & 0x80000400 != 0 && !zero_fill(code.flags) {
                let raw = if rel.operation != Operation::Foreign {
                    rel.addend as u64
                } else {
                    Reader(&s.data).u64(field)?
                };
                let start = if rel.external {
                    let original = &linker.objects[oi].symbols[rel.symbol as usize];
                    let sym = if original.kind & 0xe == 0 {
                        let Some(Target::Definition(o, id)) =
                            linker.global_target(oi, rel.symbol as usize)
                        else {
                            return fail("dead_strip: unwind owner is not an input definition");
                        };
                        &linker.objects[o].symbols[id]
                    } else {
                        original
                    };
                    let raw = if fde {
                        let negative = &linker.objects[oi].symbols[negative_id];
                        raw.wrapping_add(s.address + field as u64)
                            .wrapping_sub(negative.value)
                    } else {
                        raw
                    };
                    sym.value.wrapping_add(raw).checked_sub(code.address)
                } else {
                    raw.checked_sub(code.address)
                }
                .ok_or("dead_strip: unwind function precedes owner section")?;
                let length = if fde {
                    Reader(&s.data).u64(field + 8)?
                } else {
                    Reader(&s.data).u32(field + 8)? as u64
                };
                let Some(end) = start
                    .checked_add(length)
                    .filter(|&end| length != 0 && end <= code.size as u64)
                else {
                    return fail(
                        "dead_strip: unwind function range crosses its input section contribution",
                    );
                };
                return Ok((o, sec, start as usize, end as usize));
            }
        }
        fail("dead_strip: unwind owner must be file-backed executable __TEXT")
    }
}
/// Split an unwind metadata section into records.
fn records(s: &Section, compact: bool) -> Result<Vec<Unit>> {
    let mut records = Vec::new();
    let mut at = 0;
    let r = Reader(&s.data);
    while at < s.data.len() {
        let (end, cie) = if compact {
            (at + read::COMPACT_UNWIND_SIZE, None)
        } else {
            let length =
                dwarf_length(&r, at, "dead_strip: unsupported/malformed DWARF FDE length")?;
            if length == 0 {
                at += 4;
                continue;
            }
            let ptr = r.u32(at + 4)?;
            if ptr != 0 && length < 21 {
                return fail("dead_strip: truncated native-width FDE");
            }
            (
                at.checked_add(4 + length).ok_or("unwind size overflow")?,
                if ptr == 0 {
                    None
                } else {
                    Some(cie_offset(at, ptr)?)
                },
            )
        };
        if end > s.data.len() {
            return fail("dead_strip: truncated unwind record");
        }
        records.push(Unit {
            start: at,
            end,
            cie,
        });
        at = end;
    }
    Ok(records)
}
/// Split a section into atoms at `starts`, which are sorted and unique and
/// include 0, after removing the boundaries strictly inside each of `joined`.
fn atoms(s: &Section, mut starts: Vec<usize>, joined: &mut [(usize, usize)]) -> Vec<Unit> {
    joined.sort_unstable();
    let mut j = 0;
    let mut cover = 0;
    starts.retain(|&b| {
        while j < joined.len() && joined[j].0 < b {
            cover = cover.max(joined[j].1);
            j += 1;
        }
        b >= cover
    });
    let mut units: Vec<_> = starts
        .iter()
        .map(|&start| Unit {
            start,
            end: 0,
            cie: None,
        })
        .collect();
    for i in 0..units.len() {
        units[i].end = units.get(i + 1).map_or(s.size, |u| u.start);
    }
    units
}
/// Puts the input that an error is about before it, as context, so that the
/// option prefix of the message can still be found after it.
fn located(e: Error, object: &str, section: Option<&Section>) -> Error {
    let e = Error::new(ErrorKind::Other, e.message());
    match section {
        Some(s) => e.with_context(format_args!("{object}: {},{}", s.segment, s.name)),
        None => e.with_context(object),
    }
}
fn object_cost(o: &Object<'_>) -> usize {
    o.symbols.len() + o.sections.iter().map(|s| s.relocs.len()).sum::<usize>()
}
impl Linker<'_> {
    pub(crate) fn collect(&mut self) -> Result<BTreeSet<String>> {
        let commons: BTreeSet<&str> = self
            .objects
            .iter()
            .flat_map(|o| o.symbols.iter())
            .filter(|c| c.kind & 0xe == 0 && c.value != 0)
            .map(|c| c.name.as_ref())
            .collect();
        // Parse record extents first, so all symbol references can be mapped to
        // records even when a CIE or an FDE is shared or appears out of order.
        let parts = crate::parallel::map(
            self.objects.iter().collect(),
            |o| object_cost(o),
            32768,
            |o| -> Result<Vec<Parts>> {
                let mut sections = Vec::with_capacity(o.sections.len());
                for (si, s) in o.sections.iter().enumerate() {
                    let compact = s.is_compact_unwind();
                    if !compact && s.name != "__eh_frame" {
                        sections.push(Parts::whole(s, splits(o, s)));
                        continue;
                    }
                    if o.symbols
                        .iter()
                        .any(|sym| sym.section == si + 1 && sym.kind & 1 != 0)
                    {
                        return fail(
                            "dead_strip: external symbols in unwind metadata are unsupported",
                        );
                    }
                    let mut p = Parts {
                        units: records(s, compact)?,
                        records: true,
                        split: false,
                        buckets: Buckets::Ordered(Vec::new()),
                    };
                    p.bucket(s)?;
                    sections.push(p);
                }
                Ok(sections)
            },
        )
        .into_iter()
        .collect::<Result<Vec<_>>>()?;
        let mut g = Graph {
            linker: self,
            parts,
            first: Vec::new(),
            common_ids: BTreeMap::new(),
            nodes: Vec::new(),
            record_nodes: Vec::new(),
            unwind_first: Vec::new(),
            owner_starts: Vec::new(),
            owners: Vec::new(),
            targets: Vec::new(),
            demanded: self
                .objects
                .iter()
                .map(|o| vec![false; o.symbols.len()])
                .collect(),
        };
        // Each record's function range. A range joins every atom it covers,
        // so a record and its function stay together. Each object's records
        // resolve independently; merging them in input order keeps the order
        // of the ranges and of the first error.
        let found = crate::parallel::map(
            (0..self.objects.len()).collect(),
            |&oi| object_cost(&self.objects[oi]),
            32768,
            |oi| g.record_owners(oi),
        );
        let mut owned = Vec::new();
        let mut joined: Vec<Vec<Vec<(usize, usize)>>> = self
            .objects
            .iter()
            .map(|o| vec![Vec::new(); o.sections.len()])
            .collect();
        for records in found {
            for (o, sec, start, end, record) in records? {
                if g.parts[o][sec].split {
                    joined[o][sec].push((start, end));
                }
                owned.push((o, sec, start, record));
            }
        }
        for (oi, o) in self.objects.iter().enumerate() {
            for (ui, u) in o.unwind.iter().enumerate() {
                let sym = o.symbols.get(u.owner).ok_or("invalid unwind owner atom")?;
                let si = sym
                    .section
                    .checked_sub(1)
                    .ok_or("unwind owner is not a definition")?;
                let sec = o.sections.get(si).ok_or("invalid unwind owner section")?;
                let start = sym.value;
                let end = start
                    .checked_add(u.length as u64)
                    .ok_or("unwind range overflow")?;
                if sec.segment != "__TEXT"
                    || sec.flags & 0x80000400 == 0
                    || zero_fill(sec.flags)
                    || u.length == 0
                    || end > sec.size as u64
                {
                    return fail("native unwind owner range is outside executable section");
                }
                if g.parts[oi][si].split {
                    joined[oi][si].push((start as usize, end as usize));
                }
                owned.push((oi, si, start as usize, Node::Unwind(oi, ui)));
            }
        }
        let prepared = std::mem::take(&mut g.parts)
            .into_iter()
            .zip(joined)
            .enumerate()
            .collect();
        g.parts = crate::parallel::map(
            prepared,
            |(oi, _)| object_cost(&self.objects[*oi]),
            32768,
            |(oi, (mut sections, mut joined))| -> Result<Vec<Parts>> {
                let o = &self.objects[oi];
                let mut starts = vec![vec![0]; o.sections.len()];
                for sym in o.symbols.iter() {
                    if starts_atom(sym) {
                        let s = &o.sections[sym.section - 1];
                        starts[sym.section - 1].push((sym.value - s.address) as usize);
                    }
                }
                for (si, s) in o.sections.iter().enumerate() {
                    let p = &mut sections[si];
                    if p.records {
                        continue;
                    }
                    if p.split {
                        let mut starts = std::mem::take(&mut starts[si]);
                        starts.sort_unstable();
                        starts.dedup();
                        p.units = atoms(s, starts, &mut joined[si]);
                        // dyld walks thread-local descriptors in 24-byte steps, so
                        // they split only where no padding can enter between them.
                        if s.flags & 255 == 0x13
                            && (s.alignment > 3 || p.units.iter().any(|u| u.start % 24 != 0))
                        {
                            *p = Parts::whole(s, false);
                        }
                    }
                    if s.segment != "__DWARF" {
                        p.bucket(s).map_err(|e| located(e, &o.name, Some(s)))?;
                    }
                }
                Ok(sections)
            },
        )
        .into_iter()
        .collect::<Result<Vec<_>>>()?;
        let count = g
            .parts
            .iter()
            .flatten()
            .map(|p| p.units.len())
            .sum::<usize>()
            + self.objects.iter().map(|o| o.unwind.len()).sum::<usize>()
            + commons.len();
        if count > u32::MAX as usize {
            return fail("dead_strip: graph exceeds 32-bit node IDs");
        }
        g.nodes.reserve(count);
        g.record_nodes = vec![0; count.div_ceil(64)];
        for (oi, sections) in g.parts.iter().enumerate() {
            let mut first = Vec::with_capacity(sections.len());
            for (si, p) in sections.iter().enumerate() {
                first.push(g.nodes.len());
                if p.records {
                    for id in g.nodes.len()..g.nodes.len() + p.units.len() {
                        g.record_nodes[id / 64] |= 1 << (id % 64);
                    }
                }
                g.nodes
                    .extend((0..p.units.len()).map(|ui| Node::Unit(oi, si, ui)));
            }
            g.first.push(first);
        }
        for (oi, o) in self.objects.iter().enumerate() {
            g.unwind_first.push(g.nodes.len());
            g.nodes
                .extend((0..o.unwind.len()).map(|ui| Node::Unwind(oi, ui)));
        }
        for name in commons {
            g.common_ids.insert(name, g.nodes.len());
            g.nodes.push(Node::Common(name));
        }
        // Atom boundaries and symbol winners are now fixed. Resolve each
        // symbol once, without demanding imports or diagnosing dead edges.
        g.targets = crate::parallel::map(
            self.objects.iter().enumerate().collect(),
            |(_, o)| o.symbols.len(),
            8192,
            |(oi, o)| {
                (0..o.symbols.len())
                    .map(|si| g.resolve_node(oi, si).ok())
                    .collect()
            },
        );
        g.owner_starts = vec![0; count + 1];
        // Folding compares where each record's function starts in its atom.
        let mut function_offsets = Vec::new();
        if self.options.icf {
            function_offsets.resize(count, 0u32);
        }
        let owned: Vec<_> = owned
            .into_iter()
            .map(|(o, sec, start, record)| {
                let parts = &g.parts[o][sec];
                let atom = parts.atom(start);
                let record = g.id(record);
                if let Some(offset) = function_offsets.get_mut(record.index()) {
                    // A merged section is at most 512 MiB.
                    *offset = (start - parts.units[atom].start) as u32;
                }
                (g.id(Node::Unit(o, sec, atom)), record)
            })
            .collect();
        for &(owner, _) in &owned {
            g.owner_starts[owner.index() + 1] += 1;
        }
        // Each record has one owner. The node count bounds every cursor.
        // As we fill the lists, their starting cursors become their ends.
        let mut total = 0;
        for count in &mut g.owner_starts[1..] {
            total += std::mem::replace(count, total);
        }
        g.owners = vec![NodeId(0); owned.len()];
        for (owner, record) in owned {
            let next = &mut g.owner_starts[owner.index() + 1];
            g.owners[*next as usize] = record;
            *next += 1;
        }
        let mut pending = Vec::new();
        // A dylib's roots are its exports: public definitions and commons.
        let mut exports = Vec::new();
        if !self.options.dead_strip {
            // Only folding was asked for, so nothing is removed for being
            // unreferenced: every atom and common is a root. Unwind records
            // stay with the functions that own them.
            for (oi, o) in self.objects.iter().enumerate() {
                for (si, s) in o.sections.iter().enumerate() {
                    if s.segment != "__DWARF"
                        && !g.records(oi, si)
                        && !self.discarded.contains(&(oi, si))
                    {
                        let units = g.parts[oi][si].units.len();
                        pending.extend((0..units).map(|ui| g.id(Node::Unit(oi, si, ui))));
                    }
                }
            }
            pending.extend(
                g.common_ids
                    .values()
                    .map(|&id| NodeId(u32::try_from(id).expect("validated graph node count"))),
            );
        } else if self.options.library.is_some() {
            for (name, target) in &self.globals {
                match *target {
                    Target::Definition(o, s) if self.objects[o].symbols[s].kind & 0x10 == 0 => {
                        pending.extend(g.symbol(o, s)?)
                    }
                    Target::Common(_) if !self.private_commons.contains(name) => {
                        exports.push(name.to_owned())
                    }
                    _ => {}
                }
            }
        } else {
            let main = self
                .globals
                .get("_main")
                .ok_or("missing entry symbol `_main`")?;
            if let Target::Definition(o, s) = *main {
                pending.extend(g.symbol(o, s)?);
            } else {
                return fail("_main is not a text definition");
            }
        }
        // Each common's declarations, in input order.
        let mut common_decls: BTreeMap<&str, Vec<(usize, usize)>> = BTreeMap::new();
        if !self.options.required_exports.is_empty() || !exports.is_empty() {
            for (oi, o) in self.objects.iter().enumerate() {
                for (si, s) in o.symbols.iter().enumerate() {
                    if s.kind & 0xe == 0 && s.value != 0 {
                        common_decls
                            .entry(s.name.as_ref())
                            .or_default()
                            .push((oi, si));
                    }
                }
            }
        }
        let required = self
            .options
            .required_exports
            .iter()
            .filter(|_| self.options.dead_strip);
        for name in required.chain(&exports) {
            if name.is_empty() || name.contains('\0') {
                return fail("required export must be a nonempty symbol name without NUL");
            }
            let definition = match self.globals.get(name) {
                Some(Target::Definition(o, s)) => Some((*o, *s)),
                // Commons merge visibility across every declaration: any
                // public common makes the selected common public.
                _ => common_decls.get(name.as_str()).and_then(|decls| {
                    decls
                        .iter()
                        .copied()
                        .min_by_key(|&(oi, si)| self.objects[oi].symbols[si].kind & 0x10)
                }),
            };
            let Some((o, s)) = definition else {
                return fail(format!(
                    "required export `{name}` has no selected-input definition (required exports do not extract archive members)"
                ));
            };
            if self.objects[o].symbols[s].kind & 0x10 != 0 {
                return fail(format!("required export `{name}` is private extern"));
            }
            pending.extend(g.symbol(o, s)?);
        }
        for (oi, o) in self.objects.iter().enumerate() {
            if !self.options.dead_strip {
                break;
            }
            for (si, s) in o.sections.iter().enumerate() {
                if s.segment == "__DWARF" {
                    continue;
                }
                if s.flags & 0x10000000 != 0 || matches!(s.flags & 255, 9 | 0xa) {
                    let units = g.parts[oi][si].units.len();
                    pending.extend((0..units).map(|ui| g.id(Node::Unit(oi, si, ui))));
                }
            }
            for (si, sym) in o.symbols.iter().enumerate() {
                if sym.desc & 0x20 != 0 {
                    pending.extend(g.symbol(oi, si)?);
                }
            }
        }
        // Most edges are found in parallel; marking then only follows them.
        let known: Vec<Vec<Option<Known>>> = crate::parallel::map(
            (0..self.objects.len()).collect(),
            |&oi| object_cost(&self.objects[oi]),
            32768,
            |oi| {
                (0..self.objects[oi].sections.len())
                    .map(|si| g.known(oi, si))
                    .collect()
            },
        );
        // Folding marks twice: once to find the live code it may fold, and
        // again from the same roots with the folded copies redirected.
        let again = self
            .options
            .icf
            .then(|| (pending.clone(), g.demanded.clone()));
        // A worker needs enough nodes to amortize its start.
        let workers = crate::parallel::workers(g.nodes.len(), 32768);
        let mark = |g: &mut Graph<'_, '_>, roots: Vec<NodeId>, keepers: &[u32]| {
            if workers > 1
                && let Some((live, commons, demanded)) =
                    g.mark_on_workers(&known, &roots, keepers, workers)
            {
                g.demanded = demanded;
                return Ok((live, commons));
            }
            g.mark(&known, roots, keepers)
        };
        let (mut live, mut commons) = mark(&mut g, pending, &[])?;
        let mut keepers = Vec::new();
        if let Some((roots, demanded)) = again {
            keepers = icf::fold(&g, &live, &function_offsets);
            if !keepers.is_empty() {
                g.demanded = demanded;
                (live, commons) = mark(&mut g, roots, &keepers)?;
            }
        }
        drop(known);
        // Each folded atom, by ascending node id, and the copy that stays.
        let kept: Vec<(usize, [usize; 3])> = keepers
            .iter()
            .enumerate()
            .filter(|&(_, &keeper)| keeper != icf::UNFOLDED)
            .map(|(id, &keeper)| {
                let Node::Unit(o, s, u) = g.nodes[keeper as usize] else {
                    unreachable!("only atoms fold");
                };
                (id, [o, s, g.parts[o][s].units[u].start])
            })
            .collect();
        let unwind_first = std::mem::take(&mut g.unwind_first);
        let demanded = std::mem::take(&mut g.demanded);
        let parts = std::mem::take(&mut g.parts);
        let first = std::mem::take(&mut g.first);
        drop(g);
        for (oi, o) in self.objects.iter_mut().enumerate() {
            let mut i = 0;
            o.unwind.retain(|_| {
                let keep = live[unwind_first[oi] + i];
                i += 1;
                keep
            });
        }
        // Rebuild metadata before sizing, preserving original contribution IDs.
        // Remap local metadata symbols and FDE backward CIE pointers; section
        // relocations into these moving records were rejected above. Each
        // object rebuilds its own records; the first error in input order wins.
        let live = &live;
        let rebuilt = crate::parallel::map(
            self.objects.iter_mut().zip(&parts).zip(&first).collect(),
            |((object, _), _)| object_cost(object),
            32768,
            |((object, sections), first)| -> Result<()> {
                for (si, m) in sections.iter().enumerate() {
                    if !m.records {
                        continue;
                    }
                    let records = &m.units;
                    let section = &mut object.sections[si];
                    let mut mapping = vec![None; records.len()];
                    let mut data = Vec::new();
                    for (ri, r) in records.iter().enumerate() {
                        if live[first[si] + ri] {
                            mapping[ri] = Some(data.len());
                            data.extend_from_slice(&section.data[r.start..r.end]);
                        }
                    }
                    for (ri, r) in records.iter().enumerate() {
                        if let (Some(at), Some(cie)) = (mapping[ri], r.cie) {
                            let cie = m
                                .starting_at(cie)
                                .and_then(|c| mapping[c])
                                .ok_or("dead_strip: live FDE lost its CIE")?;
                            let delta = u32::try_from(at + 4 - cie)
                                .map_err(|_| "FDE CIE offset overflow")?;
                            data[at + 4..at + 8].copy_from_slice(&delta.to_le_bytes());
                        }
                    }
                    // Adjust differences before moving the anchors. Reading original
                    // symbol values here avoids copying the entire symbol table.
                    let remap = |offset: usize| {
                        let ri = m.find(offset)?;
                        mapping[ri].map(|at| at + (offset - records[ri].start))
                    };
                    let end = data.len();
                    let anchor = |value: u64| {
                        remap((value - section.address) as usize).unwrap_or(end) as u64
                    };
                    for rel in section.relocs.iter().filter(|r| r.kind == read::SUBTRACTOR) {
                        let Some(at) = remap(rel.offset as usize) else {
                            continue;
                        };
                        let old = object
                            .symbols
                            .get(rel.symbol as usize)
                            .ok_or("invalid subtractor symbol")?;
                        if old.kind & 0xe != 0xe || old.kind & 1 != 0 || old.section != si + 1 {
                            return fail(
                                "dead_strip: unwind difference requires a local anchor in its own section",
                            );
                        }
                        let raw = if rel.width == 8 {
                            Reader(&data).u64(at)?
                        } else {
                            Reader(&data).u32(at)? as u64
                        };
                        let value = raw
                            .wrapping_add(u64::from(rel.offset))
                            .wrapping_sub(at as u64)
                            .wrapping_add(section.address + anchor(old.value))
                            .wrapping_sub(old.value);
                        data[at..at + rel.width as usize]
                            .copy_from_slice(&value.to_le_bytes()[..rel.width as usize]);
                    }
                    section.relocs.retain_mut(|rel| {
                        let Some(at) = remap(rel.offset as usize) else {
                            return false;
                        };
                        if rel.operation == Operation::Difference {
                            let old = object.symbols[rel.aux as usize].value;
                            rel.addend = rel
                                .addend
                                .wrapping_add(i64::from(rel.offset))
                                .wrapping_sub(at as i64)
                                .wrapping_add(anchor(old) as i64)
                                .wrapping_sub((old - section.address) as i64);
                        }
                        rel.offset = at as u32;
                        true
                    });
                    for i in 0..object.symbols.len() {
                        let sym = &object.symbols[i];
                        if sym.section == si + 1 {
                            let value = section.address + anchor(sym.value);
                            if value != sym.value {
                                object.symbols.to_mut()[i].value = value;
                            }
                        }
                    }
                    section.size = data.len();
                    section.data = data.into();
                }
                Ok(())
            },
        );
        for result in rebuilt {
            result?;
        }
        let folded = |id: usize| keepers.get(id).is_some_and(|&k| k != icf::UNFOLDED);
        for (oi, o) in self.objects.iter_mut().enumerate() {
            for (si, section) in o.sections.iter_mut().enumerate() {
                let id = first[oi][si];
                let p = &parts[oi][si];
                let units = &live[id..id + p.units.len()];
                // A section whose atoms all folded away keeps its labels.
                let any_live = units.contains(&true) || (id..id + p.units.len()).any(folded);
                if !any_live {
                    self.discarded.insert((oi, si));
                }
                if p.records && any_live && section.data.is_empty() {
                    return fail("dead_strip: empty live metadata");
                }
                // A section whose atoms all live is placed whole, as before.
                if !p.records && any_live && units.contains(&false) {
                    section.atoms = p
                        .units
                        .iter()
                        .zip(units)
                        .enumerate()
                        .map(|(ui, (u, &live))| read::Atom {
                            start: u.start,
                            end: u.end,
                            live,
                            folded: folded(id + ui),
                            offset: 0,
                        })
                        .collect();
                    for ui in (0..p.units.len()).filter(|&ui| folded(id + ui)) {
                        let at = kept
                            .binary_search_by_key(&(id + ui), |&(folded, _)| folded)
                            .expect("each folded atom has a copy that stays");
                        self.folds.push(([oi, si, ui], kept[at].1));
                    }
                    // Native operations were validated and bucketed before
                    // marking. Remove dead writes once, so GOT planning and
                    // patching do not rescan them or search their atom again.
                    // Foreign pairs retain their decoder and error ordering.
                    if matches!(p.buckets, Buckets::Ordered(_)) {
                        let mut ui = 0;
                        section.relocs.retain(|r| {
                            while ui + 1 < p.units.len() && r.offset as usize >= p.units[ui].end {
                                ui += 1;
                            }
                            units[ui]
                        });
                    }
                }
            }
        }
        self.globals.retain(|_, t| match *t {
            Target::Definition(o, s) => {
                let symbol = &self.objects[o].symbols[s];
                symbol.section == 0 || {
                    let section = &self.objects[o].sections[symbol.section - 1];
                    !self.discarded.contains(&(o, symbol.section - 1))
                        && section.placed_at((symbol.value - section.address) as usize)
                }
            }
            _ => true,
        });
        self.weak_names
            .retain(|name| self.globals.contains_key(name));
        // Without dead stripping every undefined symbol must still resolve.
        if self.options.dead_strip {
            self.demanded = Some(demanded);
        }
        Ok(commons)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section(size: usize, relocs: Vec<Reloc>) -> Section<'static> {
        Section {
            segment: "__TEXT".into(),
            name: "__text".into(),
            size,
            alignment: 2,
            flags: 0x80000400,
            data: vec![0; size].into(),
            relocs,
            ..Section::default()
        }
    }
    fn symbol(name: &str, kind: u8, desc: u16) -> Symbol<'_> {
        Symbol {
            name: name.into(),
            kind,
            section: 1,
            desc,
            value: 0,
        }
    }
    fn bounds(units: &[Unit]) -> Vec<(usize, usize)> {
        units.iter().map(|u| (u.start, u.end)).collect()
    }

    #[test]
    fn atoms_start_at_symbols_that_are_not_alternate_entries_or_temporaries() {
        assert!(starts_atom(&symbol("_f", 0xf, 0)));
        assert!(starts_atom(&symbol("_static", 0xe, 0)));
        // Clang's linker-private strings keep their own atoms.
        assert!(starts_atom(&symbol("l_.str", 0xe, 0)));
        assert!(!starts_atom(&symbol("Lloop", 0xe, 0)));
        assert!(!starts_atom(&symbol("ltmp0", 0xe, 0)));
        assert!(!starts_atom(&symbol("_alt", 0xf, 0x200)));
        assert!(!starts_atom(&symbol("_undefined", 1, 0)));
        assert!(!starts_atom(&symbol("_absolute", 3, 0)));
    }

    #[test]
    fn unwind_ranges_join_the_atoms_they_cover() {
        let s = section(48, Vec::new());
        // Content before the first symbol is an atom of its own, and a symbol
        // at the section end makes a zero-size atom there.
        assert_eq!(
            bounds(&atoms(&s, vec![0, 8, 16, 24, 48], &mut [])),
            [(0, 8), (8, 16), (16, 24), (24, 48), (48, 48)]
        );
        // A boundary strictly inside a range goes; one at either end stays.
        assert_eq!(
            bounds(&atoms(&s, vec![0, 8, 16, 24], &mut [(8, 24)])),
            [(0, 8), (8, 24), (24, 48)]
        );
        assert_eq!(
            bounds(&atoms(&s, vec![0, 8, 16, 24], &mut [(8, 24), (4, 9)])),
            [(0, 24), (24, 48)]
        );
        // Overlapping ranges, given out of order, join through both.
        assert_eq!(
            bounds(&atoms(&s, vec![0, 8, 16, 24, 32], &mut [(12, 30), (0, 14)])),
            [(0, 32), (32, 48)]
        );
    }

    #[test]
    fn labels_belong_to_the_atom_that_starts_at_or_before_them() {
        let s = section(32, Vec::new());
        let mut parts = Parts::whole(&s, true);
        parts.units = atoms(&s, vec![0, 16, 32], &mut []);
        assert_eq!(parts.atom(15), 0);
        // A label at an atom's end belongs to the next atom.
        assert_eq!(parts.atom(16), 1);
        assert_eq!(parts.atom(32), 2);
        // Relocations never land in the zero-size atom.
        assert_eq!(parts.find(31), Some(1));
        assert_eq!(parts.find(32), None);
    }

    #[test]
    fn descending_mach_relocations_skip_empty_atoms_and_keep_record_order() {
        let reloc = |offset| Reloc {
            offset,
            width: 8,
            operation: Operation::Foreign,
            ..Reloc::default()
        };
        let mut s = section(48, vec![reloc(40), reloc(32), reloc(8), reloc(0)]);
        s.descending_relocations = true;
        let mut parts = Parts::whole(&s, true);
        parts.units = atoms(&s, vec![0, 16, 32, 48], &mut []);
        parts.bucket(&s).unwrap();
        assert!(matches!(parts.buckets, Buckets::Descending(_)));
        assert_eq!(parts.buckets.fixup(0, 0), Some(2));
        assert_eq!(parts.buckets.fixup(0, 1), Some(3));
        assert_eq!(parts.buckets.fixup(1, 0), None);
        assert_eq!(parts.buckets.fixup(2, 0), Some(0));
        assert_eq!(parts.buckets.relocation(2, 1), Some(1));
        assert_eq!(parts.buckets.relocation(3, 0), None);

        let mut s = section(48, vec![reloc(40), reloc(12)]);
        s.descending_relocations = true;
        assert!(
            parts
                .bucket(&s)
                .unwrap_err()
                .to_string()
                .contains("crosses a linker atom")
        );
    }

    #[test]
    fn a_relocation_may_not_cross_an_atom() {
        let reloc = |offset| Reloc {
            offset,
            symbol: 0,
            external: true,
            pc: false,
            width: 8,
            kind: read::UNSIGNED,
            ..Reloc::default()
        };
        for operation in [Operation::Foreign, Operation::Single] {
            let reloc = |offset| Reloc {
                operation,
                ..reloc(offset)
            };
            let s = section(32, vec![reloc(8), reloc(12)]);
            let mut parts = Parts::whole(&s, true);
            parts.units = atoms(&s, vec![0, 16], &mut []);
            let error = parts.bucket(&s).unwrap_err();
            assert!(
                error.to_string().contains("crosses a linker atom"),
                "{operation:?}: {error}"
            );
            let s = section(32, vec![reloc(8)]);
            parts.bucket(&s).unwrap();
            assert_eq!(parts.buckets.relocation(0, 0), Some(0));
            assert_eq!(parts.buckets.relocation(0, 1), None);
            assert_eq!(parts.buckets.relocation(1, 0), None);
        }
    }

    /// Objects whose link uses every worker path of dead stripping: unwind
    /// records with owners in each object, a root with enough edges for
    /// workers to share the marking, identical functions to fold, a common,
    /// and with `dead` code whose imports must stay undemanded.
    fn worker_objects(dead: bool) -> Vec<Vec<u8>> {
        use std::fmt::Write as _;
        const OBJECTS: usize = 5;
        const FUNCTIONS: usize = 60;
        let mut main = String::from(
            ".subsections_via_symbols\n.globl _main\n_main:\n.cfi_startproc\nadrp x1, _cell@PAGE\n",
        );
        for o in 0..OBJECTS {
            for f in 0..FUNCTIONS {
                writeln!(main, "bl _live_{o}_{f}").unwrap();
            }
        }
        main.push_str("mov w0,#0\nret\n.cfi_endproc\n.data\n_cell:\n.quad _shared\n");
        main.push_str(".comm _shared,16,3\n.comm _unused,16,3\n");
        let mut objects = vec![keel_asm::assemble_object(&main).unwrap()];
        for o in 0..OBJECTS {
            let mut source = String::from(".subsections_via_symbols\n");
            for f in 0..FUNCTIONS {
                // Frames of three sizes, so that only some records are equal.
                let frame = 16 + 16 * (f % 3);
                let next = (o + 1) % OBJECTS;
                writeln!(
                    source,
                    ".globl _live_{o}_{f}\n_live_{o}_{f}:\n.cfi_startproc\n.cfi_def_cfa sp,{frame}\n\
                     adrp x0, _table_{o}_{f}@PAGE\nbl _deep_{next}_{f}\nbl _puts\nret\n.cfi_endproc\n\
                     .globl _deep_{o}_{f}\n_deep_{o}_{f}:\n.cfi_startproc\nret\n.cfi_endproc"
                )
                .unwrap();
                if dead {
                    writeln!(
                        source,
                        ".globl _dead_{o}_{f}\n_dead_{o}_{f}:\n.cfi_startproc\nbl _missing_{o}_{f}\nret\n.cfi_endproc"
                    )
                    .unwrap();
                }
            }
            source.push_str(".data\n");
            for f in 0..FUNCTIONS {
                writeln!(
                    source,
                    "_table_{o}_{f}:\n.quad _deep_{o}_{}",
                    (f + 1) % FUNCTIONS
                )
                .unwrap();
            }
            objects.push(keel_asm::assemble_object(&source).unwrap());
        }
        objects
    }

    fn link_on_workers(
        objects: &[Vec<u8>],
        workers: usize,
        options: impl Fn(&mut crate::Options),
    ) -> Result<Vec<u8>> {
        let names: Vec<_> = (0..objects.len()).map(|i| format!("{i}.o")).collect();
        let inputs: Vec<_> = objects
            .iter()
            .zip(&names)
            .map(|(bytes, name)| crate::Input { name, bytes })
            .collect();
        let mut link_options = crate::Options {
            dylibs: vec![crate::Dylib {
                install_name: "/usr/lib/libSystem.B.dylib".into(),
                exports: ["_puts"].into_iter().collect(),
                weak_exports: Default::default(),
            }],
            ..Default::default()
        };
        options(&mut link_options);
        crate::parallel::FORCED_WORKERS.with(|limit| {
            let saved = limit.replace(Some(workers));
            let linked = crate::link(&inputs, link_options);
            limit.set(saved);
            linked.map(|executable| executable.bytes)
        })
    }

    #[test]
    fn the_image_is_the_same_for_every_worker_count() {
        let contains = |image: &[u8], name: &str| {
            image
                .windows(name.len())
                .any(|bytes| bytes == name.as_bytes())
        };
        for (dead_strip, icf, debug_map) in [
            (true, false, false),
            (true, true, false),
            (false, true, false),
            (false, false, false),
            (true, false, true),
        ] {
            let objects = worker_objects(dead_strip);
            let options = |options: &mut crate::Options| {
                options.dead_strip = dead_strip;
                options.icf = icf;
                options.debug_directory =
                    debug_map.then(|| std::env::temp_dir().join("keel-gc-workers-debug"));
            };
            let serial = link_on_workers(&objects, 1, options).unwrap();
            assert!(contains(&serial, "_live_4_59\0"));
            assert!(!contains(&serial, "_dead_0_0\0") && !contains(&serial, "_missing_0_0\0"));
            assert_eq!(contains(&serial, "_unused\0"), !dead_strip);
            for workers in [2, 3, 8] {
                assert!(
                    link_on_workers(&objects, workers, options).unwrap() == serial,
                    "{workers} workers, dead_strip {dead_strip}, icf {icf}, debug map {debug_map}"
                );
            }
        }
    }

    /// Each object's unwind owners are found on a worker. The error of the
    /// first input wins, as when one thread reads the inputs in order.
    #[test]
    fn the_first_input_with_a_bad_unwind_record_is_the_one_reported() {
        // A compact unwind record whose function pointer has no relocation.
        let bad = |name: &str| {
            keel_asm::assemble_object(&format!(
                ".globl {name}\n{name}:\nret\n.section __LD,__compact_unwind\n\
                 .quad 0\n.long 4\n.long 0x02000000\n.quad 0\n.quad 0\n"
            ))
            .unwrap()
        };
        let mut objects = worker_objects(true);
        let first = objects.len();
        objects.extend([bad("_bad_first"), bad("_bad_second")]);
        let options = |options: &mut crate::Options| options.dead_strip = true;
        for workers in [1, 2, 8] {
            let error = link_on_workers(&objects, workers, options).unwrap_err();
            assert!(
                error.contains(&format!("{first}.o")) && error.contains("compact unwind ownership"),
                "{workers} workers: {error}"
            );
        }
    }

    /// Workers hand a failing walk back to the serial one, which names the
    /// error in its own visiting order.
    #[test]
    fn a_marking_error_is_the_same_for_every_worker_count() {
        let mut objects = worker_objects(true);
        objects.push(
            keel_asm::assemble_object(
                ".subsections_via_symbols\n.globl _live_0_0\n.globl _into_metadata\n_into_metadata:\n\
                 adrp x0, Lrecord@PAGE\nret\n.no_dead_strip _into_metadata\n\
                 .section __LD,__compact_unwind\nLrecord:\n.quad _into_metadata\n.long 8\n.long 0x02000000\n.quad 0\n.quad 0\n",
            )
            .unwrap(),
        );
        let options = |options: &mut crate::Options| options.dead_strip = true;
        let serial = link_on_workers(&objects, 1, options).unwrap_err();
        assert!(serial.contains("unwind metadata"), "{serial}");
        for workers in [2, 8] {
            assert_eq!(
                link_on_workers(&objects, workers, options).unwrap_err(),
                serial
            );
        }
    }
}
