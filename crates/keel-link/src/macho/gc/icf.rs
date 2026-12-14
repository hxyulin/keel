//! Identical code folding over the collector's graph.
//!
//! Two functions fold when no reader of the image can tell them apart
//! except by address: their bytes are equal, their fixups have the same
//! kinds, places and addends and refer to interchangeable targets, and their
//! unwind records, with the LSDAs those name, are interchangeable too.
//!
//! "Interchangeable" is the coarsest partition that is stable under that
//! rule. Nodes start in one class per signature, which leaves out the nodes
//! a node refers to. Each round then splits the classes whose members refer
//! to nodes of different classes, until no class splits. Starting coarse
//! folds functions that differ only in calls to functions that fold, and
//! identical recursive functions; a single round of comparing targets by
//! identity would miss both.
//!
//! Anything this module cannot compare exactly stays in a class of its own.
use super::*;
use crate::fx::Map;

/// A node that folding leaves alone.
pub(super) const UNFOLDED: u32 = u32::MAX;
/// Rounds of splitting before giving up. A round splits at least one class,
/// and a class at call depth `n` below a difference splits in round `n`.
const ROUNDS: usize = 4096;

// Node kinds.
const ATOM: u8 = 1;
const COMPACT: u8 = 2;
const FDE: u8 = 3;
const CIE: u8 = 4;
const NATIVE_UNWIND: u8 = 5;
// Fixup forms.
const SINGLE: u8 = 16;
const DIFFERENCE: u8 = 17;
const NATIVE: u8 = 18;
const RECORD: u8 = 19;
// Targets.
const NAME: u8 = 32;
const ABSOLUTE: u8 = 33;
const NODE: u8 = 34;

/// What decides whether two nodes are interchangeable.
struct Signature<'a> {
    node: usize,
    /// Whether the node is code that may fold, not only compare.
    folds: bool,
    /// Section attributes, record fields, and each fixup's form, place and
    /// addend. A target outside the graph is here by name or value.
    shape: Vec<u8>,
    /// The node's own bytes, when `shape` does not already hold them.
    bytes: &'a [u8],
    /// The nodes that fixups and unwind records refer to, in `shape` order.
    edges: Vec<NodeId>,
}

struct Builder<'g, 'a, 'data> {
    g: &'g Graph<'a, 'data>,
    shape: Vec<u8>,
    edges: Vec<NodeId>,
    /// The atoms that unwind records name as LSDAs. They compare, so that
    /// functions with equal exception tables fold, but never fold themselves.
    lsdas: Vec<NodeId>,
}

impl<'a> Builder<'_, 'a, '_> {
    fn u32(&mut self, n: u32) {
        self.shape.extend_from_slice(&n.to_le_bytes());
    }
    fn u64(&mut self, n: u64) {
        self.shape.extend_from_slice(&n.to_le_bytes());
    }
    fn text(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.shape.extend_from_slice(s.as_bytes());
    }
    /// A fixup's place in its node, and its kind.
    fn field(&mut self, r: &Reloc, start: usize) {
        self.u32(r.offset.wrapping_sub(start as u32));
        self.shape.extend_from_slice(&[r.kind, r.pc as u8, r.width]);
    }

    fn take(&mut self) -> (Vec<u8>, Vec<NodeId>) {
        (
            std::mem::take(&mut self.shape),
            std::mem::take(&mut self.edges),
        )
    }

    /// What a fixup against symbol `si` of object `oi` resolves to.
    fn symbol(&mut self, oi: usize, si: usize) -> Option<()> {
        let linker = self.g.linker;
        let symbol = linker.objects[oi].symbols.get(si)?;
        let (o, d) = if symbol.kind & 1 != 0 || symbol.kind & 0xe == 0 {
            match linker.global_target(oi, si) {
                Some(Target::Definition(o, d)) => {
                    let definition = &linker.objects[o].symbols[d];
                    // A reference to a coalescing weak definition goes by
                    // name, through a stub or a weak binding.
                    if definition.desc & 0x80 != 0 && definition.kind & 0x10 == 0 {
                        return self.name(symbol);
                    }
                    (o, d)
                }
                None => {
                    if let Some(&id) = self.g.common_ids.get(symbol.name.as_ref()) {
                        self.shape.push(NODE);
                        self.u64(0);
                        self.edges.push(NodeId(id as u32));
                        return Some(());
                    }
                    // An import or a section boundary, resolved after this.
                    return self.name(symbol);
                }
                Some(Target::Header) => return self.name(symbol),
                Some(_) => return None,
            }
        } else {
            (oi, si)
        };
        let definition = &linker.objects[o].symbols[d];
        if definition.kind & 0xe == 2 {
            self.shape.push(ABSOLUTE);
            self.u64(definition.value);
            return Some(());
        }
        let section = definition.section.checked_sub(1)?;
        let address = linker.objects[o].sections.get(section)?.address;
        self.place(o, section, definition.value.checked_sub(address)? as usize)
    }
    fn name(&mut self, symbol: &Symbol) -> Option<()> {
        self.shape.push(NAME);
        // Whether every reference to an import is weak decides its binding.
        self.shape.push((symbol.desc & 0x40) as u8);
        self.text(&symbol.name);
        Some(())
    }
    /// A reference to input offset `offset` of a section: the atom there and
    /// the offset in it.
    fn place(&mut self, oi: usize, si: usize, offset: usize) -> Option<()> {
        let g = self.g;
        let parts = &g.parts[oi][si];
        if parts.records {
            return None;
        }
        let ui = parts.atom(offset);
        let start = parts.units.get(ui)?.start;
        self.shape.push(NODE);
        self.u64((offset as u64).wrapping_sub(start as u64));
        self.edges.push(g.id(Node::Unit(oi, si, ui)));
        Some(())
    }
    /// The decoded fixups of a unit, in input order.
    fn fixups(&self, oi: usize, si: usize, ui: usize) -> Option<Vec<Fixup>> {
        let g = self.g;
        let s = &g.linker.objects[oi].sections[si];
        let p = &g.parts[oi][si];
        if let Buckets::Ordered(ranges) = &p.buckets {
            let relocs = &s.relocs[ranges.get(ui)?.clone()];
            return Some(relocs.iter().cloned().map(Fixup::Native).collect());
        }
        let mut fixups = Vec::new();
        while let Some(at) = p.buckets.fixup(ui, fixups.len()) {
            fixups.push(read::fixups(&s.relocs[at..], 0..usize::MAX).next()?.ok()?);
        }
        Some(fixups)
    }

    /// An atom of read-only bytes in a section that splits at symbols.
    /// Returns the bytes to compare besides the shape. Embedded addends
    /// compare with them.
    fn atom(&mut self, oi: usize, si: usize, ui: usize) -> Option<&'a [u8]> {
        let g = self.g;
        let s = &g.linker.objects[oi].sections[si];
        let p = &g.parts[oi][si];
        let unit = &p.units[ui];
        if !p.split
            || p.records
            || s.segment != "__TEXT"
            || s.flags & 255 != 0
            || unit.start == unit.end
        {
            return None;
        }
        self.shape.push(ATOM);
        self.text(&s.name);
        // Whether a section has relocations says nothing about an atom.
        self.u32(s.flags & !0x300);
        self.u32(s.alignment);
        // A live atom keeps its offset modulo the section alignment. The
        // copy that stays must sit where the folded one would have.
        let alignment = 1usize.checked_shl(s.alignment)?;
        self.u64((unit.start & (alignment - 1)) as u64);
        // POINTER_TO_GOT fields, whose bytes the linker ignores. Assemblers
        // leave placeholders there that vary with the field's position.
        let mut ignored = Vec::new();
        for fixup in self.fixups(oi, si, ui)? {
            match fixup {
                Fixup::Single { reloc, addend } => {
                    if !reloc.external || reloc.kind > 9 {
                        return None;
                    }
                    if reloc.kind == 7 {
                        ignored.push((reloc.offset as usize).checked_sub(unit.start)?);
                    }
                    self.shape.push(SINGLE);
                    self.field(&reloc, unit.start);
                    self.u64(addend as u64);
                    self.symbol(oi, reloc.symbol as usize)?;
                }
                Fixup::Difference { minus, plus } => {
                    if !plus.external {
                        return None;
                    }
                    self.shape.push(DIFFERENCE);
                    self.field(&plus, unit.start);
                    self.symbol(oi, minus.symbol as usize)?;
                    self.symbol(oi, plus.symbol as usize)?;
                }
                Fixup::Native(reloc) => {
                    if !reloc.external {
                        return None;
                    }
                    self.shape.push(NATIVE);
                    self.field(&reloc, unit.start);
                    self.shape.push(reloc.operation as u8);
                    self.u64(reloc.addend as u64);
                    match reloc.operation {
                        Operation::PagePair => self.u32(reloc.aux.wrapping_sub(unit.start as u32)),
                        Operation::Difference => self.symbol(oi, reloc.aux as usize)?,
                        _ => {}
                    }
                    self.symbol(oi, reloc.symbol as usize)?;
                }
            }
        }
        let bytes = s.data.get(unit.start..unit.end)?;
        if ignored.is_empty() {
            return Some(bytes);
        }
        let mut masked = bytes.to_vec();
        for field in ignored {
            masked.get_mut(field..field + 4)?.fill(0);
        }
        self.u32(masked.len() as u32);
        self.shape.extend_from_slice(&masked);
        Some(&[])
    }

    /// A compact unwind record, apart from the function it describes: its
    /// length and encoding, its personality and its LSDA.
    fn compact(&mut self, oi: usize, si: usize, ri: usize) -> Option<()> {
        let g = self.g;
        let linker = g.linker;
        let s = &linker.objects[oi].sections[si];
        let unit = &g.parts[oi][si].units[ri];
        let record: &[u8; read::COMPACT_UNWIND_SIZE] =
            s.data.get(unit.start..unit.end)?.try_into().ok()?;
        self.shape.push(COMPACT);
        self.shape.extend_from_slice(&record[8..16]);
        let mut pointers = <[u8; 16]>::try_from(&record[16..]).ok()?;
        for fixup in self.fixups(oi, si, ri)? {
            let (r, native) = match fixup {
                Fixup::Single { reloc, addend: 0 } => (reloc, false),
                Fixup::Native(reloc) if reloc.operation == Operation::Single => (reloc, true),
                _ => return None,
            };
            let field = (r.offset as usize).checked_sub(unit.start)?;
            if r.kind != read::UNSIGNED || r.pc || r.width != 8 {
                return None;
            }
            // The collector resolved the function when it found the owner.
            if field == 0 {
                continue;
            }
            if field != 16 && field != 24 {
                return None;
            }
            let raw = if native {
                r.addend as u64
            } else {
                u64::from_le_bytes(record[field..field + 8].try_into().ok()?)
            };
            self.shape.push(field as u8);
            let edges = self.edges.len();
            if r.external {
                self.u64(raw);
                self.symbol(oi, r.symbol as usize)?;
            } else {
                // A section-relative pointer holds an input address.
                let target = (r.symbol as usize).checked_sub(1)?;
                let t = linker.objects[oi].sections.get(target)?;
                let offset = raw.checked_sub(t.address).filter(|&o| o <= t.size as u64)?;
                self.place(oi, target, offset as usize)?;
            }
            pointers[field - 16..field - 8].fill(0);
            if field == 24 {
                self.lsdas.extend(self.edges.get(edges).copied());
            }
        }
        self.shape.extend_from_slice(&pointers);
        Some(())
    }

    /// A CIE, or an FDE apart from the function it describes. Their
    /// pointers are relative to their own position, so each compares by
    /// what it points to.
    fn frame(&mut self, oi: usize, si: usize, ri: usize) -> Option<()> {
        let g = self.g;
        let linker = g.linker;
        let s = &linker.objects[oi].sections[si];
        let p = &g.parts[oi][si];
        let unit = &p.units[ri];
        let mut body = s.data.get(unit.start..unit.end)?.to_vec();
        // The length counts padding, which is removed below.
        body.get_mut(..4)?.fill(0);
        if let Some(cie) = unit.cie {
            self.shape.push(FDE);
            // The CIE pointer and the function's start vary with position.
            body.get_mut(4..16)?.fill(0);
            let cie = p.starting_at(cie)?;
            self.edges.push(g.id(Node::Unit(oi, si, cie)));
        } else {
            self.shape.push(CIE);
        }
        for fixup in self.fixups(oi, si, ri)? {
            let (anchor, plus, addend) = match fixup {
                // POINTER_TO_GOT ignores the bytes of its field.
                Fixup::Single { reloc, addend: 0 }
                    if reloc.kind == 7 && reloc.external && reloc.pc && reloc.width == 4 =>
                {
                    let field = (reloc.offset as usize).checked_sub(unit.start)?;
                    body.get_mut(field..field + 4)?.fill(0);
                    self.shape.push(SINGLE);
                    self.field(&reloc, unit.start);
                    self.symbol(oi, reloc.symbol as usize)?;
                    continue;
                }
                Fixup::Difference { minus, plus } => (minus.symbol, plus, None),
                Fixup::Native(reloc) if reloc.operation == Operation::Difference => {
                    (reloc.aux, reloc.clone(), Some(reloc.addend as u64))
                }
                _ => return None,
            };
            let field = (plus.offset as usize).checked_sub(unit.start)?;
            let width = plus.width as usize;
            // The collector resolved the function when it found the owner.
            if unit.cie.is_some() && field == 8 {
                continue;
            }
            let anchor = linker.objects[oi].symbols.get(anchor as usize)?;
            if anchor.kind & 0xe != 0xe
                || anchor.kind & 1 != 0
                || anchor.section != si + 1
                || !plus.external
            {
                return None;
            }
            let bytes = body.get_mut(field..field.checked_add(width)?)?;
            let raw = match (addend, width) {
                (Some(addend), 4 | 8) => addend,
                (None, 8) => u64::from_le_bytes((&*bytes).try_into().ok()?),
                (None, 4) => i32::from_le_bytes((&*bytes).try_into().ok()?) as i64 as u64,
                _ => return None,
            };
            bytes.fill(0);
            // The field subtracts a local anchor of its own section, so it
            // is relative to its position, and stays so when records move.
            let relative = raw
                .wrapping_add(s.address + u64::from(plus.offset))
                .wrapping_sub(anchor.value);
            self.shape.push(DIFFERENCE);
            self.u32(field as u32);
            self.shape.push(width as u8);
            self.u64(relative);
            let edges = self.edges.len();
            self.symbol(oi, plus.symbol as usize)?;
            if unit.cie.is_some() {
                self.lsdas.extend(self.edges.get(edges).copied());
            }
        }
        // A record ends in DW_CFA_nop padding to its alignment, so the last
        // record of a section can be longer than an equal earlier one. Zero
        // bytes that end two well-formed programs are operands in both or
        // padding in both, so programs equal without them are equivalent.
        let end = body
            .iter()
            .rposition(|&b| b != 0)
            .map_or(0, |last| last + 1);
        self.u32(end as u32);
        self.shape.extend_from_slice(&body[..end]);
        Some(())
    }

    /// A native unwind record, apart from the function it describes.
    fn native(&mut self, oi: usize, ui: usize) -> Option<()> {
        let linker = self.g.linker;
        let u = &linker.objects[oi].unwind[ui];
        self.shape.push(NATIVE_UNWIND);
        self.u32(u.length);
        self.u32(u.encoding);
        for (symbol, lsda) in [(u.personality, false), (u.lsda, true)] {
            self.shape.push(symbol.is_some() as u8);
            if let Some(si) = symbol {
                let edges = self.edges.len();
                self.symbol(oi, si)?;
                if lsda {
                    self.lsdas.extend(self.edges.get(edges).copied());
                }
            }
        }
        Some(())
    }
}

/// For each node, the identical earlier copy that replaces it, or
/// [`UNFOLDED`]. Empty when nothing folds, and `None` when the classes did
/// not settle. `function_offsets` gives, for each unwind record, where its
/// function starts in the atom that owns it.
pub(super) fn fold(g: &Graph<'_, '_>, live: &[bool], function_offsets: &[u32]) -> Option<Vec<u32>> {
    let linker = g.linker;
    let count = g.nodes.len();
    let mut b = Builder {
        g,
        shape: Vec::new(),
        edges: Vec::new(),
        lsdas: Vec::new(),
    };
    let mut signatures: Vec<Signature> = Vec::new();
    // Unwind records first: they say which atoms are LSDAs.
    for (id, node) in g.nodes.iter().enumerate().filter(|&(id, _)| live[id]) {
        let compared = match *node {
            Node::Unit(oi, si, ri) if g.records(oi, si) => {
                if linker.objects[oi].sections[si].is_compact_unwind() {
                    b.compact(oi, si, ri)
                } else {
                    b.frame(oi, si, ri)
                }
            }
            Node::Unwind(oi, ui) => b.native(oi, ui),
            _ => continue,
        };
        let (shape, edges) = b.take();
        if compared.is_some() {
            signatures.push(Signature {
                node: id,
                folds: false,
                shape,
                bytes: &[],
                edges,
            });
        }
    }
    let mut lsda = vec![false; count];
    for node in std::mem::take(&mut b.lsdas) {
        lsda[node.index()] = true;
    }
    for (id, node) in g.nodes.iter().enumerate().filter(|&(id, _)| live[id]) {
        let Node::Unit(oi, si, ui) = *node else {
            continue;
        };
        let code = linker.objects[oi].sections[si].flags & 0x8000_0400 != 0;
        if g.records(oi, si) || !(code || lsda[id]) {
            continue;
        }
        let bytes = b.atom(oi, si, ui);
        if bytes.is_some() && code {
            // A function's unwind records, by where each one's range starts.
            let mut records =
                g.owners[g.owner_starts[id] as usize..g.owner_starts[id + 1] as usize].to_vec();
            records.sort_by_key(|record| function_offsets[record.index()]);
            for record in records {
                b.shape.push(RECORD);
                b.u32(function_offsets[record.index()]);
                b.edges.push(record);
            }
        }
        let (shape, edges) = b.take();
        if let Some(bytes) = bytes {
            signatures.push(Signature {
                node: id,
                folds: code,
                shape,
                bytes,
                edges,
            });
        }
    }

    // One class per node, then one per signature.
    let mut next = u32::try_from(count).ok()?;
    let mut class: Vec<u32> = (0..next).collect();
    let mut shapes: Map<(&[u8], &[u8]), u32> = Map::default();
    for signature in &signatures {
        let fresh = next + shapes.len() as u32;
        class[signature.node] = *shapes
            .entry((&signature.shape, signature.bytes))
            .or_insert(fresh);
    }
    next += shapes.len() as u32;
    drop(shapes);

    // Split classes until none splits. A class of one cannot split, so its
    // member leaves the worklist and keeps its class.
    let mut members: Vec<&Signature> = signatures.iter().collect();
    let mut settled = false;
    for _ in 0..ROUNDS {
        let mut sizes: Map<u32, u32> = Map::default();
        for member in &members {
            *sizes.entry(class[member.node]).or_default() += 1;
        }
        members.retain(|member| sizes[&class[member.node]] > 1);
        let classes = sizes.values().filter(|&&size| size > 1).count();
        let mut keys: Map<Vec<u32>, u32> = Map::default();
        let mut assigned = Vec::with_capacity(members.len());
        for member in &members {
            let mut key = Vec::with_capacity(1 + member.edges.len());
            key.push(class[member.node]);
            key.extend(member.edges.iter().map(|edge| class[edge.index()]));
            let fresh = next.checked_add(keys.len() as u32)?;
            assigned.push(*keys.entry(key).or_insert(fresh));
        }
        for (member, class_id) in members.iter().zip(assigned) {
            class[member.node] = class_id;
        }
        next += keys.len() as u32;
        if keys.len() == classes {
            settled = true;
            break;
        }
    }
    if !settled {
        return None;
    }

    // The first copy in input order stays.
    let mut keepers = vec![UNFOLDED; count];
    let mut first: Map<u32, u32> = Map::default();
    let mut any = false;
    for member in members.iter().filter(|member| member.folds) {
        let keeper = *first
            .entry(class[member.node])
            .or_insert(member.node as u32);
        if keeper != member.node as u32 {
            keepers[member.node] = keeper;
            any = true;
        }
    }
    Some(if any { keepers } else { Vec::new() })
}
