//! Identical code and constant folding over the collector's graph.
//!
//! Two functions fold when no reader of the image can tell them apart
//! except by address: their bytes are equal, their fixups have the same
//! kinds, places and addends and refer to interchangeable targets, and their
//! unwind records, with the LSDAs those name, are interchangeable too.
//!
//! Two constants fold under the same rule when their object files gave
//! neither a name that can stand for an identity: see [`anonymous`].
//!
//! "Interchangeable" is the coarsest partition that is stable under that
//! rule. Nodes start in one class per signature, which leaves out the nodes
//! a node refers to. A class whose members refer to nodes of different
//! classes then splits, and that repeats until no class splits. Starting
//! coarse folds functions that differ only in calls to functions that fold,
//! and identical recursive functions; comparing targets by identity once
//! would miss both.
//!
//! Anything this module cannot compare exactly stays in a class of its own.
use super::*;
use crate::fx::Map;
use std::hash::Hasher as _;
use std::ops::Range;

/// A node that folding leaves alone.
pub(super) const UNFOLDED: u32 = u32::MAX;

// Node kinds.
const ATOM: u8 = 1;
const COMPACT: u8 = 2;
const FDE: u8 = 3;
const CIE: u8 = 4;
const NATIVE_UNWIND: u8 = 5;
const CONSTANT: u8 = 6;
// Fixup forms.
const SINGLE: u8 = 16;
const DIFFERENCE: u8 = 17;
const NATIVE: u8 = 18;
const RECORD: u8 = 19;
// Targets.
const NAME: u8 = 32;
const ABSOLUTE: u8 = 33;
const NODE: u8 = 34;

/// What decides whether two nodes are interchangeable, apart from the
/// classes of the nodes they refer to.
struct Signature<'a> {
    node: u32,
    /// Zero for a node that only compares. Otherwise the node may fold, and
    /// of the nodes in its class the one with the highest rank stays.
    rank: u8,
    /// Of `shape` and `bytes`. It sorts signatures into candidates for one
    /// class; the shapes and bytes themselves decide.
    hash: u64,
    /// Section attributes, record fields, and each fixup's form, place and
    /// addend, in [`Signatures::shapes`]. A target outside the graph is here
    /// by name or value.
    shape: Range<usize>,
    /// The node's own bytes, when `shape` does not already hold them.
    bytes: &'a [u8],
    /// The nodes that fixups and unwind records refer to, in `shape` order,
    /// in [`Signatures::edges`].
    edges: Range<usize>,
}

/// The signatures that one worker built, with the storage they point into.
#[derive(Default)]
struct Signatures<'a> {
    list: Vec<Signature<'a>>,
    shapes: Vec<u8>,
    edges: Vec<NodeId>,
    /// The atoms that unwind records name as LSDAs. They compare, so that
    /// functions with equal exception tables fold, but never fold themselves.
    lsdas: Vec<NodeId>,
}

impl Signatures<'_> {
    fn shape(&self, signature: &Signature) -> &[u8] {
        &self.shapes[signature.shape.clone()]
    }
}

struct Builder<'g, 'a, 'data> {
    g: &'g Graph<'a, 'data>,
    list: Vec<Signature<'a>>,
    /// The shape and edges of the signature being built, after those of the
    /// finished ones.
    shape: Vec<u8>,
    edges: Vec<NodeId>,
    lsdas: Vec<NodeId>,
    // Reused from node to node.
    fixups: Vec<Fixup>,
    ignored: Vec<usize>,
    body: Vec<u8>,
    records: Vec<NodeId>,
}

impl<'g, 'a, 'data> Builder<'g, 'a, 'data> {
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

    fn new(g: &'g Graph<'a, 'data>) -> Self {
        Self {
            g,
            list: Vec::new(),
            shape: Vec::new(),
            edges: Vec::new(),
            lsdas: Vec::new(),
            fixups: Vec::new(),
            ignored: Vec::new(),
            body: Vec::new(),
            records: Vec::new(),
        }
    }

    fn finish(self) -> Signatures<'a> {
        Signatures {
            list: self.list,
            shapes: self.shape,
            edges: self.edges,
            lsdas: self.lsdas,
        }
    }

    /// Adds the signature that `build` writes for `node`, or nothing when
    /// it finds something it cannot compare. `build` returns the bytes to
    /// compare besides the shape.
    fn add(&mut self, node: usize, rank: u8, build: impl FnOnce(&mut Self) -> Option<&'a [u8]>) {
        let (shape, edges, lsdas) = (self.shape.len(), self.edges.len(), self.lsdas.len());
        let Some(bytes) = build(self) else {
            self.shape.truncate(shape);
            self.edges.truncate(edges);
            self.lsdas.truncate(lsdas);
            return;
        };
        let mut hasher = keel_util::fxhash::FxHasher::<26, true, false>::default();
        hasher.write(&self.shape[shape..]);
        hasher.write(bytes);
        self.list.push(Signature {
            // The graph has at most `u32::MAX` nodes.
            node: node as u32,
            rank,
            hash: hasher.finish(),
            shape: shape..self.shape.len(),
            bytes,
            edges: edges..self.edges.len(),
        });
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
    /// Decodes the fixups of a unit into `self.fixups`, in input order.
    fn fixups(&mut self, oi: usize, si: usize, ui: usize) -> Option<()> {
        let g = self.g;
        let s = &g.linker.objects[oi].sections[si];
        let p = &g.parts[oi][si];
        self.fixups.clear();
        if let Buckets::Ordered(ranges) = &p.buckets {
            let relocs = &s.relocs[ranges.get(ui)?.clone()];
            self.fixups
                .extend(relocs.iter().cloned().map(Fixup::Native));
            return Some(());
        }
        while let Some(at) = p.buckets.fixup(ui, self.fixups.len()) {
            self.fixups
                .push(read::fixups(&s.relocs[at..], 0..usize::MAX).next()?.ok()?);
        }
        Some(())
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
        self.body(oi, si, ui)
    }

    /// An atom of a section that [`constants`] accepts. The section's
    /// alignment and the atom's place in it are left out: [`rank`] picks a
    /// copy that is aligned at least as strictly as every copy it replaces.
    fn constant(&mut self, oi: usize, si: usize, ui: usize) -> Option<&'a [u8]> {
        let g = self.g;
        let s = &g.linker.objects[oi].sections[si];
        let unit = &g.parts[oi][si].units[ui];
        if unit.start == unit.end {
            return None;
        }
        self.shape.push(CONSTANT);
        // What selects the output section, where the copy that stays must
        // be: `__DATA,__const` and `__DATA_CONST,__const` share one.
        self.text(output_segment(&s.segment, &s.name, s.flags));
        self.body(oi, si, ui)
    }

    /// The fixups of an atom, after its section's part of the shape. Returns
    /// the bytes to compare besides the shape.
    fn body(&mut self, oi: usize, si: usize, ui: usize) -> Option<&'a [u8]> {
        let g = self.g;
        let s = &g.linker.objects[oi].sections[si];
        let unit = &g.parts[oi][si].units[ui];
        // POINTER_TO_GOT fields, whose bytes the linker ignores. Assemblers
        // leave placeholders there that vary with the field's position.
        self.ignored.clear();
        self.fixups(oi, si, ui)?;
        for i in 0..self.fixups.len() {
            match self.fixups[i].clone() {
                Fixup::Single { reloc, addend } => {
                    if !reloc.external || reloc.kind > 9 {
                        return None;
                    }
                    if reloc.kind == 7 {
                        self.ignored
                            .push((reloc.offset as usize).checked_sub(unit.start)?);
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
        if self.ignored.is_empty() {
            return Some(bytes);
        }
        self.u32(bytes.len() as u32);
        let masked = self.shape.len();
        self.shape.extend_from_slice(bytes);
        for &field in &self.ignored {
            self.shape
                .get_mut(masked + field..masked + field + 4)?
                .fill(0);
        }
        Some(&[])
    }

    /// A code atom: its own signature, then its unwind records by where
    /// each one's range starts in it. `first` is the node of the section's
    /// first unit.
    fn code(
        &mut self,
        oi: usize,
        si: usize,
        id: usize,
        first: usize,
        function_offsets: &[u32],
    ) -> Option<&'a [u8]> {
        let g = self.g;
        let bytes = self.atom(oi, si, id - first)?;
        let mut records = std::mem::take(&mut self.records);
        records.clear();
        records.extend_from_slice(
            &g.owners[g.owner_starts[id] as usize..g.owner_starts[id + 1] as usize],
        );
        records.sort_by_key(|record| function_offsets[record.index()]);
        for &record in &records {
            self.shape.push(RECORD);
            self.u32(function_offsets[record.index()]);
            self.edges.push(record);
        }
        self.records = records;
        Some(bytes)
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
        self.fixups(oi, si, ri)?;
        for i in 0..self.fixups.len() {
            let (r, native) = match self.fixups[i].clone() {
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
        let mut body = std::mem::take(&mut self.body);
        let compared = self.frame_in(oi, si, ri, &mut body);
        self.body = body;
        compared
    }
    /// [`Builder::frame`], with `body` to hold the record's bytes.
    fn frame_in(&mut self, oi: usize, si: usize, ri: usize, body: &mut Vec<u8>) -> Option<()> {
        let g = self.g;
        let linker = g.linker;
        let s = &linker.objects[oi].sections[si];
        let p = &g.parts[oi][si];
        let unit = &p.units[ri];
        body.clear();
        body.extend_from_slice(s.data.get(unit.start..unit.end)?);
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
        self.fixups(oi, si, ri)?;
        for i in 0..self.fixups.len() {
            let (anchor, plus, addend) = match self.fixups[i].clone() {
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

/// Whether the atoms of `s` are constants that may fold: a regular section
/// named `__const`, which the image maps read-only in each segment that the
/// linker accepts. Compilers put constants there. Any other data section may
/// be a table that the program walks from end to end, where a missing record
/// changes what it does.
fn constants(s: &Section) -> bool {
    s.name == "__const" && s.flags & 255 == 0
}

/// For each atom of a section of constants in `o`, whether folding may
/// remove it: `anonymous[section][atom]`, empty for any other section.
///
/// A constant stands for an identity when it has a name: a program may
/// compare the addresses of two named constants, or export one. Compilers
/// give a constant without an identity in the source, such as a literal, a
/// virtual table or a jump table, a linker-private label, which starts with
/// `l`, or no label. Only those fold. A symbol marked `N_NO_DEAD_STRIP` asks
/// for its bytes to stay. Code is signed before this is asked.
fn anonymous(g: &Graph<'_, '_>, oi: usize) -> Vec<Vec<bool>> {
    let o = &g.linker.objects[oi];
    let mut anonymous: Vec<Vec<bool>> = o
        .sections
        .iter()
        .zip(&g.parts[oi])
        .map(|(s, p)| {
            let folds = p.split && !p.records && constants(s);
            vec![true; if folds { p.units.len() } else { 0 }]
        })
        .collect();
    for symbol in o.symbols.iter() {
        let private =
            symbol.kind & 0x11 == 0 && symbol.desc & 0x20 == 0 && symbol.name.starts_with('l');
        if symbol.kind & 0xe != 0xe || private {
            continue;
        }
        let Some(si) = symbol.section.checked_sub(1) else {
            continue;
        };
        let Some(atoms) = anonymous.get_mut(si).filter(|atoms| !atoms.is_empty()) else {
            continue;
        };
        let offset = symbol.value.wrapping_sub(o.sections[si].address) as usize;
        atoms[g.parts[oi][si].atom(offset)] = false;
    }
    anonymous
}

/// The rank of a constant that starts at `start` in `s`: one more than the
/// base-two logarithm of the alignment its address is known to have. A live
/// atom keeps its offset modulo the section's alignment, so the copy with
/// the highest rank meets whatever alignment any copy was given.
fn rank(s: &Section, start: usize) -> u8 {
    1 + start.trailing_zeros().min(s.alignment).min(64) as u8
}

/// For each node, the identical copy that replaces it, or [`UNFOLDED`]. Empty
/// when nothing folds. `function_offsets` gives, for each unwind record,
/// where its function starts in the atom that owns it.
pub(super) fn fold(g: &Graph<'_, '_>, live: &[bool], function_offsets: &[u32]) -> Vec<u32> {
    let linker = g.linker;
    let count = g.nodes.len();
    // Each object's unwind records and code, on the linker's workers.
    let mut built = crate::parallel::map(
        (0..linker.objects.len()).collect(),
        |&oi| object_cost(&linker.objects[oi]),
        32768,
        |oi| {
            let o = &linker.objects[oi];
            let anonymous = anonymous(g, oi);
            let mut b = Builder::new(g);
            for (si, s) in o.sections.iter().enumerate() {
                let first = g.first[oi][si];
                let units = first..first + g.parts[oi][si].units.len();
                let alive = units.filter(|&id| live[id]);
                if g.records(oi, si) {
                    let compact = s.is_compact_unwind();
                    for id in alive {
                        b.add(id, 0, |b| {
                            if compact {
                                b.compact(oi, si, id - first)?;
                            } else {
                                b.frame(oi, si, id - first)?;
                            }
                            Some(&[][..])
                        });
                    }
                } else if s.flags & 0x8000_0400 != 0 {
                    for id in alive {
                        b.add(id, 1, |b| b.code(oi, si, id, first, function_offsets));
                    }
                } else if !anonymous[si].is_empty() {
                    for id in alive.filter(|&id| anonymous[si][id - first]) {
                        let rank = rank(s, g.parts[oi][si].units[id - first].start);
                        b.add(id, rank, |b| b.constant(oi, si, id - first));
                    }
                }
            }
            let first = g.unwind_first[oi];
            for id in (first..first + o.unwind.len()).filter(|&id| live[id]) {
                b.add(id, 0, |b| b.native(oi, id - first).map(|()| &[][..]));
            }
            b.finish()
        },
    );
    // The records say which atoms are LSDAs. Those outside code compare too,
    // and stay where the records that name them expect them.
    let mut lsda = vec![false; count];
    for signatures in &built {
        for node in &signatures.lsdas {
            if let Node::Unit(oi, si, _) = g.nodes[node.index()]
                && live[node.index()]
                && !g.records(oi, si)
                && linker.objects[oi].sections[si].flags & 0x8000_0400 == 0
            {
                lsda[node.index()] = true;
            }
        }
    }
    for signatures in &mut built {
        for signature in &mut signatures.list {
            if std::mem::take(&mut lsda[signature.node as usize]) {
                signature.rank = 0;
            }
        }
    }
    let mut lsdas: Vec<Vec<usize>> = vec![Vec::new(); linker.objects.len()];
    for (node, _) in lsda.iter().enumerate().filter(|&(_, &lsda)| lsda) {
        if let Node::Unit(oi, ..) = g.nodes[node] {
            lsdas[oi].push(node);
        }
    }
    drop(lsda);
    lsdas.retain(|nodes| !nodes.is_empty());
    built.extend(crate::parallel::map(lsdas, Vec::len, 1024, |nodes| {
        let mut b = Builder::new(g);
        for id in nodes {
            if let Node::Unit(oi, si, ui) = g.nodes[id] {
                b.add(id, 0, |b| b.atom(oi, si, ui));
            }
        }
        b.finish()
    }));
    // One class per node, then one per signature. A class number above
    // every node number names a class of signatures.
    let total: usize = built.iter().map(|signatures| signatures.list.len()).sum();
    let Some(base) = u32::try_from(count)
        .ok()
        .filter(|&base| u32::try_from(total).is_ok_and(|total| base.checked_add(total).is_some()))
    else {
        // Unreachable below two billion nodes. Nothing folds.
        return Vec::new();
    };
    let mut class: Vec<u32> = (0..base).collect();
    let mut graph = Edges {
        nodes: Vec::with_capacity(total),
        ranks: Vec::with_capacity(total),
        starts: Vec::with_capacity(total + 1),
        edges: Vec::with_capacity(built.iter().map(|s| s.edges.len()).sum()),
    };
    // Signatures with one hash are candidates for one class. `heads` has the
    // first class of each hash, `chain` the next class with the same hash,
    // and `first` the signature that started each class.
    const NONE: u32 = u32::MAX;
    let mut heads: Map<u64, u32> = Map::default();
    heads.reserve(total);
    let mut chain: Vec<u32> = Vec::new();
    let mut first: Vec<(&Signatures, &Signature)> = Vec::new();
    let mut of = Vec::with_capacity(total);
    for signatures in &built {
        for signature in &signatures.list {
            let fresh = first.len() as u32;
            let mut local = *heads.entry(signature.hash).or_insert(fresh);
            while local != fresh {
                let (others, other) = first[local as usize];
                if other.bytes == signature.bytes
                    && others.shape(other) == signatures.shape(signature)
                {
                    break;
                }
                if chain[local as usize] == NONE {
                    chain[local as usize] = fresh;
                }
                local = chain[local as usize];
            }
            if local == fresh {
                first.push((signatures, signature));
                chain.push(NONE);
            }
            class[signature.node as usize] = base + local;
            of.push(local);
            graph.nodes.push(signature.node);
            graph.ranks.push(signature.rank);
            graph.starts.push(graph.edges.len());
            graph
                .edges
                .extend_from_slice(&signatures.edges[signature.edges.clone()]);
        }
    }
    graph.starts.push(graph.edges.len());
    let classes = first.len();
    drop((heads, chain, first));
    drop(built);
    let mut partition = Partition::new(&graph, of, classes, base, count);
    partition.refine(&graph, &mut class);

    // The copy with the highest rank stays: of those, the first in input
    // order. Code has one rank.
    let mut keepers = vec![UNFOLDED; count];
    let mut any = false;
    for &(begin, end) in &partition.ranges {
        let members = &partition.members[begin as usize..end as usize];
        let folding = || {
            members
                .iter()
                .filter(|&&member| graph.ranks[member as usize] != 0)
                .map(|&member| (graph.ranks[member as usize], graph.nodes[member as usize]))
        };
        let Some((_, keeper)) =
            folding().max_by_key(|&(rank, node)| (rank, std::cmp::Reverse(node)))
        else {
            continue;
        };
        for (_, node) in folding().filter(|&(_, node)| node != keeper) {
            keepers[node as usize] = keeper;
            any = true;
        }
    }
    if any { keepers } else { Vec::new() }
}

/// What refinement reads of the signatures: each one's node and the nodes
/// it refers to, `edges[starts[s]..starts[s + 1]]`.
struct Edges {
    nodes: Vec<u32>,
    /// Each signature's [`Signature::rank`].
    ranks: Vec<u8>,
    starts: Vec<usize>,
    edges: Vec<NodeId>,
}

impl Edges {
    fn of(&self, signature: u32) -> &[NodeId] {
        let signature = signature as usize;
        &self.edges[self.starts[signature]..self.starts[signature + 1]]
    }
}

/// The classes of the signatures, as ranges of one array, so that a class
/// splits by reordering its own range.
struct Partition {
    /// Signature numbers. Each class is contiguous.
    members: Vec<u32>,
    /// Where each signature is in `members`.
    position: Vec<u32>,
    /// The class of each signature.
    of: Vec<u32>,
    /// Each class's range in `members`.
    ranges: Vec<(u32, u32)>,
    /// How many members at the start of each class's range refer to a node
    /// whose class changed since the class last split.
    waiting: Vec<u32>,
    /// The classes with members waiting.
    pending: Vec<u32>,
    /// For each signature, the signatures that refer to it:
    /// `referrers[referrer_starts[s]..referrer_starts[s + 1]]`. Only between
    /// signatures that start in a class of two or more, since no other class
    /// can split.
    referrer_starts: Vec<usize>,
    referrers: Vec<u32>,
    /// Class numbers in `class` are `base` plus a number here.
    base: u32,
}

impl Partition {
    /// `of` gives each signature's class out of `classes`, and `count` is
    /// the number of nodes.
    fn new(graph: &Edges, of: Vec<u32>, classes: usize, base: u32, count: usize) -> Self {
        let mut ranges = vec![(0u32, 0u32); classes];
        for &class in &of {
            ranges[class as usize].1 += 1;
        }
        let mut start = 0;
        for range in &mut ranges {
            let size = range.1;
            *range = (start, start);
            start += size;
        }
        let mut members = vec![0; of.len()];
        let mut position = vec![0; of.len()];
        for (signature, &class) in of.iter().enumerate() {
            let end = &mut ranges[class as usize].1;
            members[*end as usize] = signature as u32;
            position[signature] = *end;
            *end += 1;
        }
        // Every member of a class that can split waits for a first look.
        let mut waiting = vec![0; classes];
        let mut pending = Vec::new();
        for (class, &(begin, end)) in ranges.iter().enumerate() {
            if end - begin > 1 {
                waiting[class] = end - begin;
                pending.push(class as u32);
            }
        }
        const NONE: u32 = u32::MAX;
        let splits = |signature: usize| waiting[of[signature] as usize] != 0;
        let mut signature_of = vec![NONE; count];
        for (signature, &node) in graph.nodes.iter().enumerate() {
            if splits(signature) {
                signature_of[node as usize] = signature as u32;
            }
        }
        // The edges between signatures that can split, found once.
        let mut found: Vec<(u32, u32)> = Vec::new();
        let mut referrer_starts = vec![0usize; of.len() + 1];
        for signature in (0..of.len()).filter(|&signature| splits(signature)) {
            for edge in graph.of(signature as u32) {
                let target = signature_of[edge.index()];
                if target != NONE {
                    found.push((target, signature as u32));
                    referrer_starts[target as usize + 1] += 1;
                }
            }
        }
        for signature in 0..of.len() {
            referrer_starts[signature + 1] += referrer_starts[signature];
        }
        let mut referrers = vec![0; found.len()];
        let mut next = referrer_starts.clone();
        for (target, signature) in found {
            referrers[next[target as usize]] = signature;
            next[target as usize] += 1;
        }
        Self {
            members,
            position,
            of,
            ranges,
            waiting,
            pending,
            referrer_starts,
            referrers,
            base,
        }
    }

    /// Splits classes until the members of each refer, edge by edge, to
    /// nodes of the same classes. `class` holds each node's class.
    ///
    /// A class is looked at again only when a node that one of its members
    /// refers to changes class, and then only those members are compared.
    /// When a class splits, its largest part keeps the class number, so a
    /// node changes class at most log2(nodes) times and the work is bounded
    /// without a limit on rounds.
    fn refine(&mut self, graph: &Edges, class: &mut [u32]) {
        let hash = |signature: u32, class: &[u32]| {
            graph.of(signature).iter().fold(0u64, |hash, edge| {
                (hash.rotate_left(5) ^ u64::from(class[edge.index()]))
                    .wrapping_mul(0x517c_c1b7_2722_0a95)
            })
        };
        let same = |a: u32, b: u32, class: &[u32]| {
            let (a, b) = (graph.of(a), graph.of(b));
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|(a, b)| class[a.index()] == class[b.index()])
        };
        let order = |a: u32, b: u32, class: &[u32]| {
            let key = |s: u32| graph.of(s).iter().map(|edge| class[edge.index()]);
            key(a).cmp(key(b))
        };
        // The waiting members of the class at hand, by the hash of the
        // classes they refer to, and the parts they fall into.
        let mut keyed: Vec<(u64, u32)> = Vec::new();
        let mut parts: Vec<(u32, u32)> = Vec::new();
        // The members that changed class in the split at hand.
        let mut moved: Vec<u32> = Vec::new();
        while let Some(at) = self.pending.pop() {
            let (begin, end) = self.ranges[at as usize];
            let waiting = std::mem::take(&mut self.waiting[at as usize]);
            let split = begin + waiting;
            keyed.clear();
            keyed.extend(
                self.members[begin as usize..split as usize]
                    .iter()
                    .map(|&member| (hash(member, class), member)),
            );
            keyed.sort_unstable();
            parts.clear();
            let mut run = 0;
            while run < keyed.len() {
                let stop = run + keyed[run..].partition_point(|&(hash, _)| hash == keyed[run].0);
                // Equal hashes are almost always equal keys.
                if keyed[run + 1..stop]
                    .iter()
                    .any(|&(_, member)| !same(keyed[run].1, member, class))
                {
                    keyed[run..stop]
                        .sort_unstable_by(|a, b| order(a.1, b.1, class).then(a.1.cmp(&b.1)));
                }
                let mut first = run;
                for i in run + 1..=stop {
                    if i == stop || !same(keyed[first].1, keyed[i].1, class) {
                        parts.push((begin + first as u32, begin + i as u32));
                        first = i;
                    }
                }
                run = stop;
            }
            // The members that did not wait still agree with each other,
            // and with none that waited: each of those refers to a class
            // that did not exist when this class last split.
            if split < end {
                parts.push((split, end));
            }
            if parts.len() == 1 {
                continue;
            }
            for (i, &(_, member)) in keyed.iter().enumerate() {
                self.members[begin as usize + i] = member;
                self.position[member as usize] = begin + i as u32;
            }
            // The first of the largest parts keeps the class number.
            let largest = (0..parts.len())
                .max_by_key(|&i| (parts[i].1 - parts[i].0, std::cmp::Reverse(i)))
                .expect("a class has members");
            self.ranges[at as usize] = parts.swap_remove(largest);
            moved.clear();
            for &(begin, end) in &parts {
                let new = self.ranges.len() as u32;
                self.ranges.push((begin, end));
                self.waiting.push(0);
                for &member in &self.members[begin as usize..end as usize] {
                    self.of[member as usize] = new;
                    class[graph.nodes[member as usize] as usize] = self.base + new;
                    moved.push(member);
                }
            }
            // Whatever refers to a member of a new class waits in its own.
            for &member in &moved {
                let member = member as usize;
                for i in self.referrer_starts[member]..self.referrer_starts[member + 1] {
                    self.wait(self.referrers[i]);
                }
            }
        }
    }

    /// Moves `signature` among the waiting members of its class.
    fn wait(&mut self, signature: u32) {
        let class = self.of[signature as usize] as usize;
        let (begin, end) = self.ranges[class];
        let waiting = self.waiting[class];
        let at = self.position[signature as usize];
        if end - begin < 2 || at < begin + waiting {
            return;
        }
        let to = begin + waiting;
        let other = self.members[to as usize];
        self.members.swap(at as usize, to as usize);
        self.position[other as usize] = at;
        self.position[signature as usize] = to;
        self.waiting[class] = waiting + 1;
        if waiting == 0 {
            self.pending.push(class as u32);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::macho::{JitSymbols, MachOInput, Options, prepare_inputs};

    #[test]
    fn a_jit_image_rejects_folding_and_stripping() {
        struct Symbols;
        impl JitSymbols for Symbols {
            fn prior(&mut self, _: &str) -> Option<u64> {
                None
            }
            fn system(&mut self, _: &str) -> Option<u64> {
                None
            }
        }
        let folding = Options {
            icf: true,
            ..Options::default()
        };
        let stripping = Options {
            strip_local_symbols: true,
            ..Options::default()
        };
        for (options, message) in [
            (
                folding,
                "identical code folding is unsupported for JIT images",
            ),
            (stripping, "a JIT image keeps its local symbols"),
        ] {
            let error = prepare_inputs(
                std::iter::empty::<MachOInput>(),
                Vec::new(),
                options,
                Some((1 << 32, &mut Symbols)),
            )
            .err()
            .unwrap();
            assert_eq!(error.kind(), crate::ErrorKind::InvalidOption);
            assert_eq!(error.message(), message);
        }
    }
}
