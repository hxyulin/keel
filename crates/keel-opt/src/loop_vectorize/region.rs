//! Counted loops whose body branches, vectorized with selects.
//!
//! Each path through the body becomes an expression over the header's
//! parameters, and joining paths become selects. Only pure operations and
//! loads that every path performs are moved this way, so the vector loop reads
//! exactly the bytes the scalar loop reads. The scalar loop stays as it is and
//! finishes the last iterations.
//!
//! A header parameter must step by a constant, add up a wrapping integer sum,
//! or keep an integer minimum or maximum. The body may also store to one
//! stream, once on every path. On NEON, the data may include ramps, values that
//! grow by a constant in every iteration. The vector loop keeps their next lanes.
use super::*;
use crate::loop_ir::{ptr_bits, ranges_disjoint};
use keel_ir::{MemoryFlags, VectorReduceOp};

const MAX_BLOCKS: usize = 8;
const MAX_NODES: usize = 96;
/// Bounds the work on expressions that share their operands many times.
const BUDGET: usize = 1024;
const MAX_STREAMS: usize = 4;

type Id = usize;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Node {
    /// A header parameter in the current iteration.
    Param(usize),
    /// A value computed before the loop.
    Outside(Value),
    Const(Type, i64),
    Binary(B, [Id; 2]),
    Convert(ConvertOp, Type, Id),
    Icmp(IntCC, [Id; 2]),
    /// The condition is always an `Icmp`.
    Select([Id; 3]),
    Load(Type, Id),
}

/// What the loop does on one path, and after joining, on every path.
#[derive(Clone)]
struct Path {
    values: FxHashMap<Value, Id>,
    loads: Vec<Id>,
    /// The address and value stored.
    store: Option<[Id; 2]>,
    /// The next header parameters.
    next: Vec<Id>,
}

struct Graph<'a> {
    f: &'a Function,
    dom: &'a DominatorTree,
    /// The block the loop is entered from.
    above: Block,
    header: Block,
    /// The loop's blocks except its header.
    body: &'a [Block],
    /// Operands come before their users.
    nodes: Vec<Node>,
    types: Vec<Type>,
    /// The header parameters each node depends on, as bits.
    params: Vec<u8>,
    /// Whether each node is a comparison or combines only comparisons.
    boolean: Vec<bool>,
    ids: FxHashMap<Node, Id>,
    /// The weakest alignment of any access.
    align: u32,
    budget: usize,
    /// How many more blocks the paths may enter.
    blocks: usize,
}

fn bits(ty: Type) -> Option<u32> {
    matches!(ty, Type::I8 | Type::I16 | Type::I32 | Type::I64).then(|| ty.bytes().unwrap() * 8)
}

/// Sign-extends the low bits of `n`, as `iconst` stores them.
fn canonical(ty: Type, n: i64) -> i64 {
    let unused = 64 - bits(ty).unwrap_or(64);
    n << unused >> unused
}

fn fold(op: B, ty: Type, a: i64, b: i64) -> Option<i64> {
    let width = bits(ty)?;
    Some(canonical(
        ty,
        match op {
            B::Iadd => a.wrapping_add(b),
            B::Isub => a.wrapping_sub(b),
            B::Imul => a.wrapping_mul(b),
            B::And => a & b,
            B::Or => a | b,
            B::Xor => a ^ b,
            B::Shl => a << (b as u32 & (width - 1)),
            _ => return None,
        },
    ))
}

impl Graph<'_> {
    fn add(&mut self, node: Node) -> Option<Id> {
        if let Some(&id) = self.ids.get(&node) {
            return Some(id);
        }
        if self.nodes.len() == MAX_NODES {
            return None;
        }
        let (ty, params) = match node {
            Node::Param(index) => {
                let param = self.f.block_params(self.header)[index];
                (self.f.value_type(param), 1 << index)
            }
            Node::Outside(v) => (self.f.value_type(v), 0),
            Node::Const(ty, _) => (ty, 0),
            Node::Convert(_, ty, arg) | Node::Load(ty, arg) => (ty, self.params[arg]),
            Node::Binary(_, [a, b]) => (self.types[a], self.params[a] | self.params[b]),
            Node::Icmp(_, [a, b]) => (Type::I8, self.params[a] | self.params[b]),
            Node::Select([cond, yes, no]) => (
                self.types[yes],
                self.params[cond] | self.params[yes] | self.params[no],
            ),
        };
        self.boolean.push(match node {
            Node::Icmp(..) => true,
            Node::Binary(B::And | B::Or, args) => args.iter().all(|&id| self.boolean[id]),
            _ => false,
        });
        self.nodes.push(node);
        self.types.push(ty);
        self.params.push(params);
        self.ids.insert(node, self.nodes.len() - 1);
        Some(self.nodes.len() - 1)
    }

    fn spend(&mut self) -> Option<()> {
        self.budget = self.budget.checked_sub(1)?;
        Some(())
    }

    fn constant(&self, id: Id) -> Option<i64> {
        match self.nodes[id] {
            Node::Const(_, n) => Some(n),
            _ => None,
        }
    }

    fn value(&mut self, path: &Path, v: Value) -> Option<Id> {
        let v = self.f.resolve(v);
        if let Some(&id) = path.values.get(&v) {
            return Some(id);
        }
        if let Some(n) = int_const(self.f, v) {
            return self.add(Node::Const(self.f.value_type(v), n));
        }
        if !invariant(self.f, self.dom, self.above, v) {
            return None;
        }
        self.add(Node::Outside(v))
    }

    fn binary(&mut self, op: B, args: [Id; 2]) -> Option<Id> {
        let ty = self.types[args[0]];
        if op == B::Rotr {
            // Tests for even divisors rotate. No target has the vector form.
            let width = bits(ty)? as i64;
            let right = self.constant(args[1])? & (width - 1);
            if right == 0 {
                return Some(args[0]);
            }
            let shift = |n| Node::Const(ty, n);
            let (right, left) = (self.add(shift(right))?, self.add(shift(width - right))?);
            let low = self.binary(B::Ushr, [args[0], right])?;
            let high = self.binary(B::Shl, [args[0], left])?;
            return self.binary(B::Or, [low, high]);
        }
        if let Some(b) = self.constant(args[1]) {
            if b == 0 && matches!(op, B::Iadd | B::Isub | B::Or | B::Xor | B::Shl) {
                return Some(args[0]);
            }
            if let Some(a) = self.constant(args[0])
                && let Some(n) = fold(op, ty, a, b)
            {
                return self.add(Node::Const(ty, n));
            }
            // A comparison result scaled or masked is a choice of constants.
            if let Node::Select([cond, yes, no]) = self.nodes[args[0]]
                && let (Some(yes), Some(no)) = (self.constant(yes), self.constant(no))
                && let (Some(yes), Some(no)) = (fold(op, ty, yes, b), fold(op, ty, no, b))
            {
                let yes = self.add(Node::Const(ty, yes))?;
                let no = self.add(Node::Const(ty, no))?;
                return self.select(cond, yes, no);
            }
        }
        if op == B::Iadd && self.constant(args[0]) == Some(0) {
            return Some(args[1]);
        }
        self.add(Node::Binary(op, args))
    }

    fn convert(&mut self, op: ConvertOp, ty: Type, arg: Id) -> Option<Id> {
        self.spend()?;
        let from = self.types[arg];
        let (to_bits, from_bits) = (bits(ty)?, bits(from)?);
        if let Node::Const(_, n) = self.nodes[arg] {
            let n = match op {
                ConvertOp::Uext => n & (u64::MAX >> (64 - from_bits)) as i64,
                ConvertOp::Sext | ConvertOp::Trunc => n,
                _ => return None,
            };
            return self.add(Node::Const(ty, canonical(ty, n)));
        }
        match (op, self.nodes[arg]) {
            // A comparison gives 0 or 1.
            (ConvertOp::Uext | ConvertOp::Sext, Node::Icmp(..)) => {
                let one = self.add(Node::Const(ty, 1))?;
                let zero = self.add(Node::Const(ty, 0))?;
                return self.select(arg, one, zero);
            }
            // The low bits of these depend only on the operands' low bits, so
            // promoted arithmetic can stay in its narrow type.
            (ConvertOp::Trunc, Node::Convert(inner, _, source)) => {
                let source_bits = bits(self.types[source])?;
                return if source_bits == to_bits {
                    Some(source)
                } else if source_bits > to_bits {
                    self.convert(op, ty, source)
                } else {
                    self.convert(inner, ty, source)
                };
            }
            (
                ConvertOp::Trunc,
                Node::Binary(
                    binary @ (B::Iadd | B::Isub | B::Imul | B::And | B::Or | B::Xor),
                    args,
                ),
            ) => {
                let a = self.convert(op, ty, args[0])?;
                let b = self.convert(op, ty, args[1])?;
                return self.binary(binary, [a, b]);
            }
            (ConvertOp::Trunc, Node::Binary(B::Shl, [a, count]))
                if self
                    .constant(count)
                    .is_some_and(|n| (0..i64::from(to_bits)).contains(&n)) =>
            {
                let a = self.convert(op, ty, a)?;
                return self.binary(B::Shl, [a, count]);
            }
            (ConvertOp::Trunc, Node::Select([cond, yes, no])) => {
                let yes = self.convert(op, ty, yes)?;
                let no = self.convert(op, ty, no)?;
                return self.select(cond, yes, no);
            }
            (ConvertOp::Uext | ConvertOp::Sext | ConvertOp::Trunc, _) => {}
            _ => return None,
        }
        self.add(Node::Convert(op, ty, arg))
    }

    /// `id` in the type it was extended from with `op`, if that keeps its value.
    fn unextended(&mut self, id: Id, op: ConvertOp, ty: Type) -> Option<Id> {
        match self.nodes[id] {
            Node::Convert(actual, _, arg) if actual == op && self.types[arg] == ty => Some(arg),
            Node::Const(wide, n) => {
                let narrow = canonical(ty, n);
                let width = bits(ty)?;
                let back = if op == ConvertOp::Uext {
                    canonical(wide, narrow & (u64::MAX >> (64 - width)) as i64)
                } else {
                    narrow
                };
                (back == n).then(|| self.add(Node::Const(ty, narrow)))?
            }
            _ => None,
        }
    }

    /// The extension both values share, and the values before it.
    fn unextend_both(&mut self, args: [Id; 2]) -> Option<(ConvertOp, [Id; 2])> {
        let (op, ty) = args.iter().find_map(|&id| match self.nodes[id] {
            Node::Convert(op @ (ConvertOp::Uext | ConvertOp::Sext), _, arg) => {
                Some((op, self.types[arg]))
            }
            _ => None,
        })?;
        let a = self.unextended(args[0], op, ty)?;
        let b = self.unextended(args[1], op, ty)?;
        Some((op, [a, b]))
    }

    fn icmp(&mut self, mut cond: IntCC, mut args: [Id; 2]) -> Option<Id> {
        if matches!(cond, IntCC::Eq | IntCC::Ne) && self.constant(args[1]) == Some(0) {
            match self.nodes[args[0]] {
                Node::Binary(B::Isub, operands) => args = operands,
                Node::Icmp(inner, operands) => {
                    cond = if cond == IntCC::Ne {
                        inner
                    } else {
                        inner.inverted()
                    };
                    args = operands;
                }
                _ => {}
            }
        }
        if let Some((op, narrow)) = self.unextend_both(args) {
            // Zero-extended values are never negative.
            cond = match (op, cond) {
                (ConvertOp::Uext, IntCC::Slt) => IntCC::Ult,
                (ConvertOp::Uext, IntCC::Sle) => IntCC::Ule,
                (ConvertOp::Uext, IntCC::Sgt) => IntCC::Ugt,
                (ConvertOp::Uext, IntCC::Sge) => IntCC::Uge,
                _ => cond,
            };
            args = narrow;
        }
        self.add(Node::Icmp(cond, args))
    }

    fn select(&mut self, cond: Id, yes: Id, no: Id) -> Option<Id> {
        self.spend()?;
        if yes == no {
            return Some(yes);
        }
        let Node::Icmp(cc, compared) = self.nodes[cond] else {
            // Other conditions test a value against zero, or combine
            // comparisons.
            if let Node::Binary(op @ (B::And | B::Or), [a, b]) = self.nodes[cond]
                && self.boolean[cond]
            {
                let inner = self.select(b, yes, no)?;
                return if op == B::And {
                    self.select(a, inner, no)
                } else {
                    self.select(a, yes, inner)
                };
            }
            let zero = self.add(Node::Const(self.types[cond], 0))?;
            let cond = self.icmp(IntCC::Ne, [cond, zero])?;
            return self.select(cond, yes, no);
        };
        // Choosing between two equal values.
        if matches!(cc, IntCC::Eq | IntCC::Ne) && (compared == [yes, no] || compared == [no, yes]) {
            return Some(if cc == IntCC::Eq { no } else { yes });
        }
        // Choose before extending, in the comparison's own width.
        let width = bits(self.types[compared[0]])?;
        let narrow = self.unextend_both([yes, no]).or_else(|| {
            let ty = [Type::I8, Type::I16, Type::I32]
                .into_iter()
                .find(|&ty| bits(ty) == Some(width))?;
            if bits(self.types[yes])? <= width {
                return None;
            }
            let yes = self.unextended(yes, ConvertOp::Uext, ty)?;
            let no = self.unextended(no, ConvertOp::Uext, ty)?;
            Some((ConvertOp::Uext, [yes, no]))
        });
        if let Some((op, narrow)) = narrow
            && bits(self.types[narrow[0]]) == Some(width)
        {
            let ty = self.types[yes];
            let chosen = self.add(Node::Select([cond, narrow[0], narrow[1]]))?;
            return self.add(Node::Convert(op, ty, chosen));
        }
        self.add(Node::Select([cond, yes, no]))
    }

    /// Follow an edge of the body until every path is back at the header.
    fn follow(&mut self, dest: &BlockCall, mut path: Path) -> Option<Path> {
        let args = dest
            .args
            .iter()
            .map(|&v| self.value(&path, v))
            .collect::<Option<Vec<_>>>()?;
        if dest.block == self.header {
            path.next = args;
            return Some(path);
        }
        // Leaving the loop may lead back to the header by way of an outer loop.
        if !self.body.contains(&dest.block) {
            return None;
        }
        // An inner loop runs out of this.
        self.blocks = self.blocks.checked_sub(1)?;
        let f = self.f;
        path.values
            .extend(f.block_params(dest.block).iter().copied().zip(args));
        for &i in f.block_insts(dest.block) {
            let id = match *f.inst_data(i) {
                D::Iconst { .. } => continue,
                D::Load { ty, flags, addr } if !flags.volatile => {
                    if path.store.is_some() || !(flags.trap_ub || flags.notrap) {
                        return None;
                    }
                    bits(ty)?;
                    self.align = self.align.min(flags.align);
                    let addr = self.value(&path, addr)?;
                    let load = self.add(Node::Load(ty, addr))?;
                    path.loads.push(load);
                    load
                }
                D::Store { flags, value, addr } if !flags.volatile => {
                    if path.store.is_some() || !(flags.trap_ub || flags.notrap) {
                        return None;
                    }
                    self.align = self.align.min(flags.align);
                    path.store = Some([self.value(&path, addr)?, self.value(&path, value)?]);
                    continue;
                }
                D::Binary { op, args } => {
                    if !matches!(
                        op,
                        B::Iadd
                            | B::Isub
                            | B::Imul
                            | B::Umulhi
                            | B::And
                            | B::Or
                            | B::Xor
                            | B::Shl
                            | B::Ushr
                            | B::Sshr
                            | B::Rotr
                            | B::Ptradd
                    ) {
                        return None;
                    }
                    let a = self.value(&path, args[0])?;
                    let b = self.value(&path, args[1])?;
                    self.binary(op, [a, b])?
                }
                D::Convert { op, ty, arg } => {
                    let arg = self.value(&path, arg)?;
                    self.convert(op, ty, arg)?
                }
                D::Icmp { cond, args } => {
                    let a = self.value(&path, args[0])?;
                    let b = self.value(&path, args[1])?;
                    self.icmp(cond, [a, b])?
                }
                D::Select { args } => {
                    let cond = self.value(&path, args[0])?;
                    let yes = self.value(&path, args[1])?;
                    let no = self.value(&path, args[2])?;
                    self.select(cond, yes, no)?
                }
                D::Jump { ref dest } => return self.follow(dest, path),
                D::Brif { cond, ref dests } => {
                    let cond = self.value(&path, cond)?;
                    let yes = self.follow(&dests[0], path.clone())?;
                    let no = self.follow(&dests[1], path)?;
                    return self.join(cond, yes, no);
                }
                _ => return None,
            };
            path.values.insert(f.first_result(i), id);
        }
        None
    }

    fn join(&mut self, cond: Id, yes: Path, no: Path) -> Option<Path> {
        let store = match (yes.store, no.store) {
            (None, None) => None,
            (Some([a, x]), Some([b, y])) if a == b => Some([a, self.select(cond, x, y)?]),
            _ => return None,
        };
        let next = yes
            .next
            .iter()
            .zip(&no.next)
            .map(|(&a, &b)| self.select(cond, a, b))
            .collect::<Option<_>>()?;
        Some(Path {
            values: FxHashMap::default(),
            loads: yes
                .loads
                .into_iter()
                .filter(|load| no.loads.contains(load))
                .collect(),
            store,
            next,
        })
    }

    fn uses_param(&self, id: Id, index: usize) -> bool {
        self.params[id] & 1 << index != 0
    }

    fn constant_step(&self, next: Id, index: usize) -> Option<i64> {
        let Node::Binary(op, [a, b]) = self.nodes[next] else {
            return None;
        };
        let is_param = |id: Id| self.nodes[id] == Node::Param(index);
        match op {
            B::Iadd if is_param(b) => self.constant(a),
            B::Iadd | B::Ptradd if is_param(a) => self.constant(b),
            B::Isub if is_param(a) => self.constant(b).map(i64::wrapping_neg),
            _ => None,
        }
    }

    /// What `next` adds to parameter `index`, when it does nothing else to it.
    fn addend(&mut self, next: Id, index: usize) -> Option<Id> {
        self.spend()?;
        match self.nodes[next] {
            Node::Param(other) if other == index => self.add(Node::Const(self.types[next], 0)),
            Node::Binary(B::Iadd, [a, b]) => {
                let (sum, rest) = if self.uses_param(a, index) {
                    (a, b)
                } else {
                    (b, a)
                };
                if self.uses_param(rest, index) {
                    return None;
                }
                let sum = self.addend(sum, index)?;
                self.binary(B::Iadd, [sum, rest])
            }
            Node::Select([cond, yes, no]) if !self.uses_param(cond, index) => {
                let yes = self.addend(yes, index)?;
                let no = self.addend(no, index)?;
                self.select(cond, yes, no)
            }
            _ => None,
        }
    }

    /// The value at the address `id`, which the loop has already loaded.
    fn pointee(&mut self, ty: Type, id: Id) -> Option<Id> {
        if let Node::Select([cond, yes, no]) = self.nodes[id] {
            let yes = self.pointee(ty, yes)?;
            let no = self.pointee(ty, no)?;
            return self.select(cond, yes, no);
        }
        self.ids.get(&Node::Load(ty, id)).copied()
    }

    /// How `next` keeps the smaller or larger of `current` and another value.
    /// `current` is parameter `index` or the value it points to.
    fn extreme(&self, next: Id, current: Id, index: usize) -> Option<(IntCC, Id)> {
        let Node::Select([cond, yes, no]) = self.nodes[next] else {
            return None;
        };
        let Node::Icmp(mut cc, [a, b]) = self.nodes[cond] else {
            return None;
        };
        // Read the comparison as `yes cc no`.
        if [a, b] == [no, yes] {
            cc = cc.swapped();
        } else if [a, b] != [yes, no] {
            return None;
        }
        let other = if yes == current {
            no
        } else if no == current {
            yes
        } else {
            return None;
        };
        let cc = match cc {
            IntCC::Slt | IntCC::Sle => IntCC::Slt,
            IntCC::Sgt | IntCC::Sge => IntCC::Sgt,
            IntCC::Ult | IntCC::Ule => IntCC::Ult,
            IntCC::Ugt | IntCC::Uge => IntCC::Ugt,
            IntCC::Eq | IntCC::Ne => return None,
        };
        (!self.uses_param(other, index)).then_some((cc, other))
    }
}

/// The value that a sum extends to its own type before adding it.
fn extended(nodes: &[Node], addend: Id) -> Option<(ConvertOp, Id)> {
    match nodes[addend] {
        Node::Convert(op @ (ConvertOp::Uext | ConvertOp::Sext), _, narrow) => Some((op, narrow)),
        _ => None,
    }
}

/// What a header parameter does from one iteration to the next.
#[derive(Clone, Copy, Debug)]
enum Role {
    Step(i64),
    Sum(Id),
    /// Keeps the operand for which the comparison holds.
    Extreme(IntCC, Id),
}

/// A header parameter that points to the value the loop keeps.
struct Held {
    index: usize,
    /// The node that loads the value.
    load: Id,
    /// Loads of the value after the loop.
    reads: Vec<Inst>,
}

/// Facts about the function before the pass, shared by its loops. Vectorizing
/// a loop leaves them valid for the others: it changes only that loop's body and
/// the edge into it, and no candidate contains another loop.
#[derive(Default)]
pub(super) struct Facts {
    analysis: Option<std::rc::Rc<crate::analysis::Analysis>>,
    uses: Option<Vec<u32>>,
}

impl Facts {
    pub(super) fn invalidate(&mut self) {
        self.analysis = None;
        self.uses = None;
    }

    fn analysis(&mut self, f: &Function) -> std::rc::Rc<crate::analysis::Analysis> {
        let analysis = self.analysis.get_or_insert_with(|| {
            let analysis = crate::analysis::get(f);
            analysis.loops(f);
            analysis
        });
        analysis.clone()
    }

    /// How often the function uses `v`.
    fn uses(&mut self, f: &Function, v: Value) -> u32 {
        let uses = self.uses.get_or_insert_with(|| {
            let mut uses = vec![0; f.num_values()];
            for (_, i) in f.layout_insts() {
                f.inst_data(i)
                    .for_each_operand(|v| uses[f.resolve(v).index()] += 1);
            }
            uses
        });
        uses[v.index()]
    }
}

/// The uses of `pointer` after the loop, if they all load the value the loop
/// left it at.
fn exit_reads(
    f: &Function,
    facts: &mut Facts,
    blocks: &[Block],
    exit: Block,
    pointer: Value,
    ty: Type,
) -> Option<Vec<Inst>> {
    let header = blocks[0];
    if facts.analysis(f).cfg.preds(exit) != [header] {
        return None;
    }
    let mut reads = Vec::new();
    let mut unwritten = true;
    for &i in f.block_insts(exit) {
        let data = f.inst_data(i);
        if let D::Load {
            ty: read,
            flags,
            addr,
        } = *data
            && f.resolve(addr) == pointer
        {
            if !unwritten || read != ty || flags.volatile || !(flags.trap_ub || flags.notrap) {
                return None;
            }
            reads.push(i);
        } else if !data.is_readonly_non_trapping() {
            unwritten = false;
        }
    }
    // The header's own edges may pass the pointer on, so they do not count as
    // uses inside the loop.
    let &branch = f.block_insts(header).last()?;
    let mut inside = 0;
    for &i in blocks.iter().flat_map(|&block| f.block_insts(block)) {
        if i != branch {
            f.inst_data(i)
                .for_each_operand(|v| inside += usize::from(f.resolve(v) == pointer));
        }
    }
    let outside = facts.uses(f, pointer) as usize - inside;
    (!reads.is_empty() && outside == reads.len()).then_some(reads)
}

/// Makes the loop keep the value itself, in one block without branches.
/// Returns that block.
fn keep_value(f: &mut Function, plan: &Plan, held: &Held) -> Block {
    let &entry = f.block_insts(plan.pre).last().expect("a preheader jumps");
    let &branch = f
        .block_insts(plan.header)
        .last()
        .expect("a header branches");
    let ty = plan.types[held.load];
    let flags = MemoryFlags {
        align: plan.align,
        trap_ub: true,
        ..Default::default()
    };
    // The loop or the block after it always loads the first pointer, but maybe
    // only the latter.
    let first_flags = held.reads.iter().fold(flags, |flags, &read| {
        let D::Load { flags: read, .. } = f.inst_data(read) else {
            unreachable!("`exit_reads` returns loads")
        };
        MemoryFlags {
            align: flags.align.min(read.align),
            ..flags
        }
    });
    let D::Jump { dest } = f.inst_data(entry).clone() else {
        unreachable!("a preheader jumps to its header")
    };
    let first = f.insert_inst(
        keel_ir::InsertPoint::Before(entry),
        D::Load {
            ty,
            flags: first_flags,
            addr: dest.args[held.index],
        },
    );
    let first = f.first_result(first);
    let value = f.append_block_param(plan.header, ty);
    let mut params = f.block_params(plan.header).to_vec();
    params.pop();

    let body = f.create_block();
    let mut scalar = Scalar {
        nodes: &plan.nodes,
        params: &params,
        flags,
        done: FxHashMap::from_iter([(held.load, value)]),
    };
    let mut next: Vec<_> = plan
        .next
        .iter()
        .map(|&id| scalar.emit(f, body, id))
        .collect();
    let last = next.remove(held.index);
    next.push(last);
    jump(f, body, plan.header, next);

    let mut args = dest.args;
    args.remove(held.index);
    args.push(first);
    *f.inst_data_mut(entry) = D::Jump {
        dest: BlockCall {
            cold: false,
            block: plan.header,
            args,
        },
    };
    for dest in f.inst_data_mut(branch).branch_dests_mut() {
        if plan.body.contains(&dest.block) {
            *dest = BlockCall {
                cold: false,
                block: body,
                args: vec![],
            };
        }
    }
    for &read in &held.reads {
        f.replace_all_uses(f.first_result(read), value);
        f.remove_inst(read);
    }
    f.remove_blocks(&plan.body);
    f.remove_block_param(plan.header, held.index);
    body
}

/// Recomputes nodes as scalars.
struct Scalar<'a> {
    nodes: &'a [Node],
    params: &'a [Value],
    flags: MemoryFlags,
    done: FxHashMap<Id, Value>,
}

impl Scalar<'_> {
    fn emit(&mut self, f: &mut Function, block: Block, id: Id) -> Value {
        if let Some(&value) = self.done.get(&id) {
            return value;
        }
        let data = match self.nodes[id] {
            Node::Param(index) => return self.params[index],
            Node::Outside(v) => return v,
            Node::Const(ty, n) => D::iconst(ty, n),
            Node::Binary(op, args) => D::Binary {
                op,
                args: args.map(|arg| self.emit(f, block, arg)),
            },
            Node::Convert(op, ty, arg) => D::Convert {
                op,
                ty,
                arg: self.emit(f, block, arg),
            },
            Node::Icmp(cond, args) => D::Icmp {
                cond,
                args: args.map(|arg| self.emit(f, block, arg)),
            },
            Node::Select(args) => D::Select {
                args: args.map(|arg| self.emit(f, block, arg)),
            },
            Node::Load(ty, addr) => D::Load {
                ty,
                flags: self.flags,
                addr: self.emit(f, block, addr),
            },
        };
        let value = emit(f, block, data);
        self.done.insert(id, value);
        value
    }
}

/// The arguments `pre` passes to `header`, when only one of its edges goes there.
fn entry_args(f: &Function, pre: Block, header: Block) -> Option<&[Value]> {
    let &last = f.block_insts(pre).last()?;
    let mut edges = f
        .inst_data(last)
        .branch_dests()
        .iter()
        .filter(|dest| dest.block == header);
    match (edges.next(), edges.next()) {
        (Some(dest), None) => Some(&dest.args),
        _ => None,
    }
}

/// Gives the loop a block of its own to enter from.
fn split_entry(f: &mut Function, plan: &mut Plan) {
    let &last = f
        .block_insts(plan.pre)
        .last()
        .expect("a block ends in a branch");
    if matches!(f.inst_data(last), D::Jump { .. }) {
        return;
    }
    let pre = f.create_block();
    for dest in f.inst_data_mut(last).branch_dests_mut() {
        if dest.block == plan.header {
            let dest = std::mem::replace(
                dest,
                BlockCall {
                    cold: false,
                    block: pre,
                    args: vec![],
                },
            );
            f.append_inst(pre, D::Jump { dest });
            break;
        }
    }
    plan.pre = pre;
}

struct Plan {
    /// The loop's blocks except its header.
    body: Vec<Block>,
    header: Block,
    pre: Block,
    nodes: Vec<Node>,
    types: Vec<Type>,
    roles: Vec<Role>,
    /// The exit test: the stepping parameter, the bound it stays different
    /// from or below, and for the latter whether the comparison is signed.
    counter: usize,
    bound: Value,
    below: Option<bool>,
    store: Option<[Id; 2]>,
    next: Vec<Id>,
    held: Option<Held>,
    /// The addresses accessed, each advancing by its element's size in bytes.
    streams: Vec<(Id, u32)>,
    /// The data that grows by a constant in every iteration, and that constant.
    ramps: Vec<(Id, i64)>,
    align: u32,
    /// Iterations per vector of the narrowest element.
    lanes: u32,
    /// Vectors of the narrowest element per vector iteration.
    chunks: u32,
}

impl Plan {
    /// `rebuilt` is the block the loop is entered from and its only body block,
    /// once `keep_value` has changed them.
    fn find(
        f: &Function,
        facts: &mut Facts,
        header: Block,
        rebuilt: Option<[Block; 2]>,
        target: VectorTarget,
        stores: bool,
    ) -> Option<Self> {
        let params = f.block_params(header);
        if !(1..=5).contains(&params.len()) || params.iter().any(|&v| f.resolve(v) != v) {
            return None;
        }
        let (&branch, rest) = f.block_insts(header).split_last()?;
        let D::Brif { cond: test, dests } = f.inst_data(branch) else {
            return None;
        };
        let compare = def(f, f.resolve(*test)).filter(|i| rest.contains(i))?;
        let D::Icmp { cond, args } = f.inst_data(compare) else {
            return None;
        };
        // Literals may be there for the exit's arguments, and a counter that
        // is also an index may be widened before the test.
        let simple = rest.iter().copied().filter(|&i| i != compare);
        if !simple.clone().all(|i| {
            matches!(
                f.inst_data(i),
                D::Iconst { .. }
                    | D::Convert {
                        op: ConvertOp::Uext | ConvertOp::Sext,
                        ..
                    }
            )
        }) {
            return None;
        }
        let args = args.map(|v| f.resolve(v));
        let at = |v| params.iter().position(|&p| p == v);
        let (counter, bound, mut cond) = match args.map(at) {
            [Some(counter), None] => (counter, args[1], *cond),
            [None, Some(counter)] => (counter, args[0], cond.swapped()),
            _ => return None,
        };

        let analysis = facts.analysis(f);
        let loops = analysis.loops(f);
        let blocks = loops.loop_at(header)?.blocks;
        if !(2..=MAX_BLOCKS).contains(&blocks.len())
            || blocks[1..].iter().any(|&b| loops.loop_at(b).is_some())
        {
            return None;
        }
        let mut outside = analysis.cfg.preds(header).iter();
        let mut outside = outside.by_ref().filter(|pred| !blocks.contains(pred));
        // Values computed up to here do not change in the loop.
        let (Some(&above), None) = (outside.next(), outside.next()) else {
            return None;
        };
        let rebuilt = rebuilt.map(|[pre, body]| (pre, [header, body]));
        let (pre, blocks) = match &rebuilt {
            Some((pre, blocks)) => (*pre, &blocks[..]),
            None => (above, blocks),
        };
        let entry = entry_args(f, pre, header)?;
        let inside = [0, 1].map(|edge| blocks.contains(&dests[edge].block));
        let edge = match inside {
            [true, false] => 0,
            [false, true] => {
                cond = cond.inverted();
                1
            }
            _ => return None,
        };
        let below = match cond {
            IntCC::Ne => None,
            IntCC::Ult => Some(false),
            IntCC::Slt => Some(true),
            _ => return None,
        };
        if dests[edge].block == header
            || !invariant(f, &analysis.dom, above, bound) && int_const(f, bound).is_none()
        {
            return None;
        }

        let mut graph = Graph {
            f,
            dom: &analysis.dom,
            above,
            header,
            body: &blocks[1..],
            nodes: Vec::new(),
            types: Vec::new(),
            params: Vec::new(),
            boolean: Vec::new(),
            ids: FxHashMap::default(),
            align: u32::MAX,
            budget: BUDGET,
            blocks: 2 * MAX_BLOCKS,
        };
        let mut path = Path {
            values: FxHashMap::default(),
            loads: Vec::new(),
            store: None,
            next: Vec::new(),
        };
        for (index, &param) in params.iter().enumerate() {
            path.values.insert(param, graph.add(Node::Param(index))?);
        }
        for i in simple {
            if let D::Convert { op, ty, arg } = *f.inst_data(i) {
                let arg = graph.value(&path, arg)?;
                let id = graph.convert(op, ty, arg)?;
                path.values.insert(f.first_result(i), id);
            }
        }
        let mut body = graph.follow(&dests[edge], path)?;
        if body.store.is_some() != stores {
            return None;
        }

        let mut roles = Vec::new();
        let mut held = None;
        for index in 0..params.len() {
            let mut next = body.next[index];
            let mut current = graph.add(Node::Param(index))?;
            if f.value_type(params[index]) == Type::Ptr
                && graph.constant_step(next, index).is_none()
            {
                // The loop keeps a pointer to the value it compares. A store
                // could change that value.
                if stores {
                    return None;
                }
                let reads =
                    |&id: &Id| matches!(graph.nodes[id], Node::Load(_, at) if at == current);
                let load = body.loads.iter().copied().find(reads)?;
                if held.is_some() {
                    return None;
                }
                next = graph.pointee(graph.types[load], next)?;
                body.next[index] = next;
                current = load;
                held = Some(Held {
                    index,
                    load,
                    reads: exit_reads(
                        f,
                        facts,
                        blocks,
                        dests[1 - edge].block,
                        params[index],
                        graph.types[load],
                    )?,
                });
            }
            roles.push(if let Some(step) = graph.constant_step(next, index) {
                Role::Step(step)
            } else if bits(graph.types[current]).is_none_or(|bits| bits < 32) {
                return None;
            } else if let Some((cc, value)) = graph.extreme(next, current, index) {
                Role::Extreme(cc, value)
            } else {
                Role::Sum(graph.addend(next, index)?)
            });
        }
        let Role::Step(step) = roles[counter] else {
            return None;
        };
        if step < 1 || !(step as u64).is_power_of_two() {
            return None;
        }
        let strides = strides(&graph, &roles, counter, below);
        let types = &graph.types;
        let mut check = Check {
            target,
            nodes: &graph.nodes,
            types,
            strides: &strides,
            loads: &body.loads,
            seen: FxHashSet::default(),
            streams: Vec::new(),
            ramps: Vec::new(),
            narrowest: u32::MAX,
            widest: 0,
            cost: 0,
            choices: 0,
            comparing: false,
        };
        let mut widening = false;
        for role in &roles {
            match *role {
                Role::Step(_) => {}
                // Extended by the sum itself; see `Emit::addends`.
                Role::Sum(addend) => match extended(&graph.nodes, addend) {
                    Some((_, narrow))
                        if types[addend] == Type::I64 && types[narrow] == Type::I32
                            || target == VectorTarget::Aarch64Neon =>
                    {
                        widening |= types[narrow].bytes() < Type::I32.bytes();
                        check.data(narrow)?;
                    }
                    _ => check.data(addend)?,
                },
                Role::Extreme(_, value) => {
                    // SSE2 has no 64-bit ordered comparison.
                    if types[value] == Type::I64 && target == VectorTarget::X86Sse2 {
                        return None;
                    }
                    check.data(value)?;
                }
            }
        }
        if let Some([addr, value]) = body.store {
            check.data(value)?;
            check.stream(addr, types[value])?;
        }
        let (narrowest, widest) = (check.narrowest, check.widest);
        if check.streams.is_empty() || check.streams.len() > MAX_STREAMS || widest > 2 * narrowest {
            return None;
        }
        // `run_candidates` has a recipe for each other straight-line loop that
        // is worth vectorizing.
        let extreme = roles.iter().any(|role| matches!(role, Role::Extreme(..)));
        let ramps = check.ramps;
        if !(extreme
            || widening
            || !ramps.is_empty()
            || if stores {
                check.choices > 0
            } else {
                blocks.len() > 2
            })
        {
            return None;
        }
        let unrolls =
            || keel_ir::FunctionPolicy::resolve(&f.attrs).is_ok_and(|p| p.unroll != Some(false));
        let chunks = if stores && (ramps.is_empty() || check.choices > 0 || !unrolls()) {
            1
        } else if check.cost <= 12 && target == VectorTarget::Aarch64Neon {
            4
        } else {
            2
        };
        let streams = check.streams;
        let plan = Self {
            body: blocks[1..].to_vec(),
            header,
            pre,
            roles,
            counter,
            bound,
            below,
            store: body.store,
            next: body.next,
            held,
            streams,
            ramps,
            align: graph.align,
            lanes: 16 / narrowest,
            chunks,
            nodes: graph.nodes,
            types: graph.types,
        };
        (!plan.known_short(f, entry)).then_some(plan)
    }

    /// Scalar iterations per vector iteration.
    fn group(&self) -> i64 {
        i64::from(self.lanes * self.chunks)
    }

    fn known_short(&self, f: &Function, entry: &[Value]) -> bool {
        let Role::Step(step) = self.roles[self.counter] else {
            unreachable!("the counter steps")
        };
        let (Some(start), Some(bound)) =
            (int_const(f, entry[self.counter]), int_const(f, self.bound))
        else {
            return false;
        };
        let empty = match self.below {
            Some(true) => bound <= start,
            Some(false) => bound as u64 <= start as u64,
            None => false,
        };
        empty || bound.wrapping_sub(start) as u64 / (step as u64) < 2 * self.group() as u64
    }
}

/// Decides whether vectors can compute the loop's data.
struct Check<'a> {
    target: VectorTarget,
    nodes: &'a [Node],
    types: &'a [Type],
    strides: &'a [Option<i64>],
    loads: &'a [Id],
    seen: FxHashSet<Id>,
    streams: Vec<(Id, u32)>,
    ramps: Vec<(Id, i64)>,
    narrowest: u32,
    widest: u32,
    cost: usize,
    choices: usize,
    comparing: bool,
}

impl Check<'_> {
    /// Whether `Emit::widen` supports lanes of type `ty`.
    fn widens_to(&self, ty: Type) -> bool {
        self.target == VectorTarget::Aarch64Neon || ty == Type::I64
    }

    fn data(&mut self, id: Id) -> Option<()> {
        if !self.seen.insert(id) {
            return Some(());
        }
        let ty = self.types[id];
        let bytes = bits(ty)? / 8;
        let stride = self.strides[id].filter(|&stride| stride != 0);
        if let Some(stride) = stride.filter(|_| self.target == VectorTarget::Aarch64Neon) {
            self.ramps.push((id, stride));
            self.narrowest = self.narrowest.min(bytes);
            self.widest = self.widest.max(bytes);
            self.cost += 1;
            return Some(());
        }
        match self.nodes[id] {
            Node::Param(_) | Node::Icmp(..) => return None,
            // These count towards the width too: a vector iteration must cover a
            // whole vector of every type.
            Node::Outside(_) | Node::Const(..) => {}
            Node::Load(_, addr) => {
                if !self.loads.contains(&id) {
                    return None;
                }
                self.stream(addr, ty)?;
            }
            Node::Binary(op, args) => {
                // SSE2 multiplies 32-bit lanes in two halves, which still
                // beats a multiplication and a branch for each element.
                let divides = self.comparing && (op, ty) == (B::Imul, Type::I32);
                if self.target.binary(op, ty).is_none() && !divides {
                    return None;
                }
                self.data(args[0])?;
                if matches!(op, B::Shl | B::Ushr | B::Sshr) {
                    if !matches!(self.nodes[args[1]], Node::Const(..)) {
                        return None;
                    }
                } else {
                    self.data(args[1])?;
                }
            }
            Node::Convert(ConvertOp::Uext | ConvertOp::Sext, _, arg) => {
                if self.types[arg].bytes()? * 2 != bytes || !self.widens_to(ty) {
                    return None;
                }
                self.data(arg)?;
            }
            Node::Convert(..) => return None,
            Node::Select([cond, yes, no]) => {
                let Node::Icmp(cc, [a, b]) = self.nodes[cond] else {
                    return None;
                };
                let compared = bits(self.types[a])? / 8;
                // Masks widen like any other value.
                if compared != bytes && !(compared * 2 == bytes && self.widens_to(ty))
                    || compared == 8
                        && self.target == VectorTarget::X86Sse2
                        && !matches!(cc, IntCC::Eq | IntCC::Ne)
                {
                    return None;
                }
                let outer = std::mem::replace(&mut self.comparing, true);
                self.data(a)?;
                self.data(b)?;
                self.comparing = outer;
                self.data(yes)?;
                self.data(no)?;
                self.cost += 1;
                self.choices += 1;
            }
        }
        self.narrowest = self.narrowest.min(bytes);
        self.widest = self.widest.max(bytes);
        self.cost += 1;
        Some(())
    }

    fn stream(&mut self, addr: Id, ty: Type) -> Option<()> {
        let bytes = ty.bytes()?;
        if self.strides[addr] != Some(i64::from(bytes)) {
            return None;
        }
        self.narrowest = self.narrowest.min(bytes);
        self.widest = self.widest.max(bytes);
        if !self.streams.contains(&(addr, bytes)) {
            self.streams.push((addr, bytes));
        }
        Some(())
    }
}

/// How far each node moves in one iteration, modulo its width. `None` when it
/// does not move by a constant.
fn strides(
    graph: &Graph<'_>,
    roles: &[Role],
    counter: usize,
    below: Option<bool>,
) -> Vec<Option<i64>> {
    let mut strides: Vec<Option<i64>> = Vec::with_capacity(graph.nodes.len());
    let stride = |strides: &[Option<i64>], id: Id| match graph.nodes[id] {
        Node::Outside(_) | Node::Const(..) => Some(0),
        Node::Param(index) => match roles[index] {
            Role::Step(step) => Some(step),
            _ => None,
        },
        Node::Binary(op, [a, b]) => {
            let (x, y) = (strides[a]?, strides[b]?);
            match op {
                B::Iadd | B::Ptradd => Some(x.wrapping_add(y)),
                B::Isub => Some(x.wrapping_sub(y)),
                B::Imul if x == 0 => Some(y.wrapping_mul(graph.constant(a)?)),
                B::Imul if y == 0 => Some(x.wrapping_mul(graph.constant(b)?)),
                B::Shl => {
                    let width = bits(graph.types[id])?;
                    Some(x << (graph.constant(b)? as u32 & (width - 1)))
                }
                _ => None,
            }
        }
        Node::Convert(ConvertOp::Trunc, _, arg) => strides[arg],
        // Only the counter is known not to wrap before the exit, and only in
        // the comparison's own signedness.
        Node::Convert(op, _, arg) => {
            let exact = graph.nodes[arg] == Node::Param(counter)
                && match op {
                    ConvertOp::Sext => below == Some(true),
                    ConvertOp::Uext => below == Some(false),
                    _ => false,
                };
            strides[arg].filter(|&stride| stride == 0 || exact)
        }
        _ => None,
    };
    for id in 0..graph.nodes.len() {
        strides.push(stride(&strides, id));
    }
    strides
}

struct Emit<'a> {
    f: &'a mut Function,
    plan: &'a Plan,
    target: VectorTarget,
    setup: Block,
    vector: Block,
    /// The parameters entering the loop.
    splats: FxHashMap<(Id, Type), Value>,
    pointers: FxHashMap<Id, Value>,
    /// The first lanes of each ramp in the current iteration.
    ramps: FxHashMap<Id, Value>,
}

impl Emit<'_> {
    fn splat(&mut self, id: Id, ty: Type) -> Value {
        if let Some(&splat) = self.splats.get(&(id, ty)) {
            return splat;
        }
        // A shift's count may have another type than the lanes it shifts.
        let arg = match self.plan.nodes[id] {
            Node::Const(_, n) => iconst(self.f, self.setup, ty, canonical(ty, n)),
            Node::Outside(v) => v,
            _ => unreachable!("only invariants are splat"),
        };
        let splat = self.splat_value(arg);
        self.splats.insert((id, ty), splat);
        splat
    }

    fn splat_value(&mut self, arg: Value) -> Value {
        let ty = Type::Vector(VectorType::for_lane(self.f.value_type(arg), 16).unwrap());
        emit(self.f, self.setup, D::VectorSplat { ty, arg })
    }

    fn unary(&mut self, op: ConvertOp, ty: Type, arg: Value) -> Value {
        let ty = Type::Vector(VectorType::for_lane(ty, 16).unwrap());
        emit(self.f, self.vector, D::Convert { op, ty, arg })
    }

    fn packed(&mut self, op: V, a: Value, b: Value) -> Value {
        emit(self.f, self.vector, D::VectorBinary { op, args: [a, b] })
    }

    /// Both halves of `arg` in lanes twice as wide.
    fn widen(&mut self, signed: bool, ty: Type, arg: Value) -> [Value; 2] {
        let (low, high) = if signed {
            (ConvertOp::SwidenLow, ConvertOp::SwidenHigh)
        } else {
            (ConvertOp::UwidenLow, ConvertOp::UwidenHigh)
        };
        let first = self.unary(low, ty, arg);
        let second = if self.target == VectorTarget::Aarch64Neon {
            self.unary(high, ty, arg)
        } else {
            let upper = emit(
                self.f,
                self.vector,
                D::VectorShuffle {
                    args: [arg, arg],
                    lanes: vec![2, 3, 2, 3],
                },
            );
            self.unary(low, ty, upper)
        };
        [first, second]
    }

    /// The lanes `0, stride, 2 * stride, ...`.
    fn steps(&mut self, ty: Type, stride: i64) -> Value {
        let width = bits(ty).expect("ramps are integers");
        let [low, high] = [0, 64 / width].map(|first| {
            (0..64 / width).fold(0, |half, lane| {
                let value = stride.wrapping_mul(i64::from(first + lane)) as u64;
                half | (value & (u64::MAX >> (64 - width))) << (lane * width)
            })
        });
        let [low, high] =
            [low, high].map(|half| iconst(self.f, self.setup, Type::I64, half as i64));
        let low = self.splat_value(low);
        let args = [low, high];
        let both = emit(self.f, self.setup, D::VectorInsert { args, lane: 1 });
        let to = Type::Vector(VectorType::for_lane(ty, 16).unwrap());
        if self.f.value_type(both) == to {
            return both;
        }
        let op = ConvertOp::Bitcast;
        emit(
            self.f,
            self.setup,
            D::Convert {
                op,
                ty: to,
                arg: both,
            },
        )
    }

    /// The ramp's lanes `iterations` after `lanes`.
    fn advance(&mut self, lanes: Value, stride: i64, iterations: u32) -> Value {
        if iterations == 0 {
            return lanes;
        }
        let ty = self.f.value_type(lanes).vector().unwrap().lane_type();
        let distance = canonical(ty, stride.wrapping_mul(i64::from(iterations)));
        let distance = iconst(self.f, self.setup, ty, distance);
        let distance = self.splat_value(distance);
        self.packed(V::Iadd, lanes, distance)
    }

    /// The vectors that hold `id` for one chunk of iterations.
    fn data(&mut self, id: Id, chunk: u32, done: &mut FxHashMap<Id, Vec<Value>>) -> Vec<Value> {
        if let Some(values) = done.get(&id) {
            return values.clone();
        }
        let ty = self.plan.types[id];
        let count = (self.plan.lanes * ty.bytes().unwrap() / 16) as usize;
        if let Some(&(_, stride)) = self.plan.ramps.iter().find(|&&(ramp, _)| ramp == id) {
            let lanes = self.plan.lanes / count as u32;
            let values: Vec<_> = (0..count as u32)
                .map(|part| {
                    let before = (chunk * count as u32 + part) * lanes;
                    self.advance(self.ramps[&id], stride, before)
                })
                .collect();
            done.insert(id, values.clone());
            return values;
        }
        let values = match self.plan.nodes[id] {
            Node::Outside(_) | Node::Const(..) => vec![self.splat(id, ty); count],
            Node::Load(_, addr) => (0..count as u32)
                .map(|part| {
                    let addr = self.address(addr, (chunk * count as u32 + part) * 16);
                    emit(
                        self.f,
                        self.vector,
                        D::Load {
                            ty: Type::Vector(VectorType::for_lane(ty, 16).unwrap()),
                            flags: self.flags(),
                            addr,
                        },
                    )
                })
                .collect(),
            Node::Binary(op, [a, b]) => {
                let a = self.data(a, chunk, done);
                let b = if matches!(op, B::Shl | B::Ushr | B::Sshr) {
                    vec![self.splat(b, ty); count]
                } else {
                    self.data(b, chunk, done)
                };
                let op = V::from_scalar(op).unwrap();
                a.into_iter()
                    .zip(b)
                    .map(|(a, b)| self.packed(op, a, b))
                    .collect()
            }
            Node::Convert(op, _, arg) => self
                .data(arg, chunk, done)
                .into_iter()
                .flat_map(|arg| self.widen(op == ConvertOp::Sext, ty, arg))
                .collect(),
            Node::Select([cond, yes, no]) => {
                let Node::Icmp(mut cond, [a, b]) = self.plan.nodes[cond] else {
                    unreachable!("Check::data accepted the condition")
                };
                // A mask is all ones or all zeros, so it can select zero by
                // itself.
                let zero = |id: Id| matches!(self.plan.nodes[id], Node::Const(_, 0));
                let (mut kept, masked) = (yes, zero(yes) || zero(no));
                if zero(yes) {
                    cond = cond.inverted();
                    kept = no;
                }
                let compared = self.plan.types[a];
                let a = self.data(a, chunk, done);
                let b = self.data(b, chunk, done);
                let mut masks: Vec<_> = a
                    .into_iter()
                    .zip(b)
                    .map(|(a, b)| emit(self.f, self.vector, D::VectorIcmp { cond, args: [a, b] }))
                    .collect();
                if compared != ty {
                    masks = masks
                        .into_iter()
                        .flat_map(|mask| self.widen(true, ty, mask))
                        .collect();
                }
                if masked {
                    let kept = self.data(kept, chunk, done);
                    let values: Vec<_> = masks
                        .into_iter()
                        .zip(kept)
                        .map(|(mask, value)| self.packed(V::And, mask, value))
                        .collect();
                    done.insert(id, values.clone());
                    return values;
                }
                let yes = self.data(yes, chunk, done);
                let no = self.data(no, chunk, done);
                masks
                    .into_iter()
                    .zip(yes.into_iter().zip(no))
                    .map(|(mask, (yes, no))| {
                        emit(
                            self.f,
                            self.vector,
                            D::VectorSelect {
                                args: [mask, yes, no],
                            },
                        )
                    })
                    .collect()
            }
            Node::Param(_) | Node::Icmp(..) => unreachable!("Check::data rejected the loop"),
        };
        done.insert(id, values.clone());
        values
    }

    fn flags(&self) -> MemoryFlags {
        MemoryFlags {
            align: self.plan.align,
            trap_ub: true,
            ..Default::default()
        }
    }

    fn address(&mut self, stream: Id, offset: u32) -> Value {
        let pointer = self.pointers[&stream];
        if offset == 0 {
            return pointer;
        }
        let offset = iconst(self.f, self.vector, Type::I64, i64::from(offset));
        bin(self.f, self.vector, B::Ptradd, pointer, offset)
    }

    /// What an iteration adds to a sum that extends its elements, in as few
    /// vectors as possible.
    fn addends(
        &mut self,
        addend: Id,
        chunks: &mut [FxHashMap<Id, Vec<Value>>],
    ) -> Option<Vec<Value>> {
        let (op, id) = extended(&self.plan.nodes, addend)
            .filter(|_| self.target == VectorTarget::Aarch64Neon)?;
        let mut values = Vec::new();
        for (chunk, done) in (0..).zip(chunks) {
            values.extend(self.data(id, chunk, done));
        }
        let signed = op == ConvertOp::Sext;
        let pairwise = if signed {
            ConvertOp::SpairwiseAddLong
        } else {
            ConvertOp::UpairwiseAddLong
        };
        // Each lane lies in 0..=most, or in -most..=most when signed.
        let mut most = self.most(id, signed);
        let mut ty = self.plan.types[id];
        while ty != self.plan.types[addend] {
            let width = bits(ty).expect("sums are integers") - u32::from(signed);
            // Add up the narrow lanes as long as their sums fit.
            while values.len() > 1 && 2 * most < 1 << width {
                values = values
                    .chunks(2)
                    .map(|pair| match *pair {
                        [a, b] => self.packed(V::Iadd, a, b),
                        _ => pair[0],
                    })
                    .collect();
                most *= 2;
            }
            ty = match ty {
                Type::I8 => Type::I16,
                Type::I16 => Type::I32,
                _ => Type::I64,
            };
            values = values
                .into_iter()
                .map(|arg| self.unary(pairwise, ty, arg))
                .collect();
            most *= 2;
        }
        Some(values)
    }

    /// The largest magnitude of `id`, read as signed or unsigned.
    fn most(&self, id: Id, signed: bool) -> u64 {
        // Operands come first, and selects may share theirs many times.
        let mut most: Vec<u64> = Vec::with_capacity(id + 1);
        for (node, &ty) in self.plan.nodes.iter().zip(&self.plan.types).take(id + 1) {
            let all = u64::MAX >> (64 - bits(ty).unwrap_or(64));
            most.push(match *node {
                Node::Const(_, n) if signed => n.unsigned_abs(),
                Node::Const(_, n) => n as u64 & all,
                Node::Select([_, yes, no]) => most[yes].max(most[no]),
                _ if signed => all / 2 + 1,
                _ => all,
            });
        }
        most[id]
    }

    /// Adds or chooses between two vectors of a reduction.
    fn combine(&mut self, block: Block, role: Role, a: Value, b: Value) -> Value {
        let args = [a, b];
        let Role::Extreme(cond, _) = role else {
            let op = V::Iadd;
            return emit(self.f, block, D::VectorBinary { op, args });
        };
        let mask = emit(self.f, block, D::VectorIcmp { cond, args });
        emit(self.f, block, D::VectorSelect { args: [mask, a, b] })
    }
}

/// Converts a count of iterations, known to fit, to another integer type.
fn resize(f: &mut Function, block: Block, value: Value, ty: Type) -> Value {
    let from = f.value_type(value);
    if from == ty {
        return value;
    }
    let op = if from.bytes() < ty.bytes() {
        ConvertOp::Uext
    } else {
        ConvertOp::Trunc
    };
    emit(f, block, D::Convert { op, ty, arg: value })
}

/// Enters `setup` with the number of iterations that whole groups cover, unless
/// the loop is too short for one.
fn guard(f: &mut Function, plan: &Plan, entry: &[Value], guard: Block, setup: Block) -> Value {
    let Role::Step(step) = plan.roles[plan.counter] else {
        unreachable!("the counter steps")
    };
    // The bound may be a literal in the header.
    let bound = match int_const(f, plan.bound) {
        Some(n) => iconst(f, guard, f.value_type(plan.bound), n),
        None => plan.bound,
    };
    let start = f.resolve(entry[plan.counter]);
    let [first, last] = [start, bound].map(|v| {
        if f.value_type(v) == Type::Ptr {
            ptr_bits(f, guard, v)
        } else {
            v
        }
    });
    let ty = f.value_type(last);
    // The scalar loop runs at least distance/step iterations, since the counter
    // cannot meet or pass the bound sooner. If it steps over the bound, the
    // scalar loop carries on from there.
    let mut trips = bin(f, guard, B::Isub, last, first);
    if step > 1 {
        let shift = iconst(f, guard, ty, i64::from(step.trailing_zeros()));
        trips = bin(f, guard, B::Ushr, trips, shift);
    }
    let group = iconst(f, guard, ty, plan.group());
    let mut enough = cmp(f, guard, IntCC::Uge, trips, group);
    // From zero, enough unsigned trips also mean that the bound is above.
    if let Some(signed) = plan.below
        && (signed || int_const(f, start) != Some(0))
    {
        let cond = if signed { IntCC::Slt } else { IntCC::Ult };
        let runs = cmp(f, guard, cond, first, last);
        enough = bin(f, guard, B::And, enough, runs);
    }
    branch(f, guard, enough, setup, vec![], plan.header, entry.to_vec());
    let mask = iconst(f, setup, ty, -plan.group());
    bin(f, setup, B::And, trips, mask)
}

/// Whether the stored stream overlaps no other stream, unless they are equal:
/// each iteration loads before it stores. `ranges` holds `[start_bits, end_bits]`
/// for every stream after overflow and wraparound checks have been emitted.
fn streams_apart(
    f: &mut Function,
    plan: &Plan,
    setup: Block,
    ranges: &[[Value; 2]],
) -> Option<Value> {
    let [addr, _] = plan.store?;
    let store = plan.streams.iter().position(|&(s, _)| s == addr)?;
    let mut safe = None;
    for (index, &(_, bytes)) in plan.streams.iter().enumerate() {
        if index == store {
            continue;
        }
        let written = ranges[store];
        let read = ranges[index];
        let mut apart = ranges_disjoint(f, setup, written, read);
        if bytes == plan.streams[store].1 {
            let same = cmp(f, setup, IntCC::Eq, written[0], read[0]);
            apart = bin(f, setup, B::Or, apart, same);
        }
        safe = Some(match safe {
            Some(safe) => bin(f, setup, B::And, safe, apart),
            None => apart,
        });
    }
    safe
}

fn transform(f: &mut Function, plan: &Plan, target: VectorTarget) {
    let pre_jump = *f.block_insts(plan.pre).last().unwrap();
    let D::Jump { dest } = f.inst_data(pre_jump).clone() else {
        unreachable!("a preheader jumps to its header")
    };
    let entry = dest.args;
    let guard_block = f.create_block();
    let mut setup = f.create_block();
    let vector = f.create_block();
    let finish = f.create_block();
    let done = guard(f, plan, &entry, guard_block, setup);
    *f.inst_data_mut(pre_jump) = D::Jump {
        dest: BlockCall {
            cold: false,
            block: guard_block,
            args: vec![],
        },
    };

    let mut e = Emit {
        f,
        plan,
        target,
        setup,
        vector,
        splats: FxHashMap::default(),
        pointers: FxHashMap::default(),
        ramps: FxHashMap::default(),
    };
    let count = resize(e.f, setup, done, Type::I64);
    let mut scalar = Scalar {
        nodes: &plan.nodes,
        params: &entry,
        flags: e.flags(),
        done: FxHashMap::default(),
    };
    let mut safe: Option<Value> = None;
    let mut require = |f: &mut Function, cond: Value| {
        safe = Some(match safe {
            Some(prev) => bin(f, setup, B::And, prev, cond),
            None => cond,
        });
    };
    let mut ranges = Vec::with_capacity(plan.streams.len());
    let mut range_bits = Vec::with_capacity(plan.streams.len());
    for &(stream, bytes) in &plan.streams {
        let start = scalar.emit(e.f, setup, stream);
        let shift_bits = i64::from(bytes.trailing_zeros());
        let shift = iconst(e.f, setup, Type::I64, shift_bits);
        let length = bin(e.f, setup, B::Shl, count, shift);
        if shift_bits != 0 {
            let unshifted = bin(e.f, setup, B::Ushr, length, shift);
            let no_overflow = cmp(e.f, setup, IntCC::Eq, unshifted, count);
            require(e.f, no_overflow);
        }
        let end = bin(e.f, setup, B::Ptradd, start, length);
        let start_bits = ptr_bits(e.f, setup, start);
        let end_bits = ptr_bits(e.f, setup, end);
        let no_wrap = cmp(e.f, setup, IntCC::Uge, end_bits, start_bits);
        require(e.f, no_wrap);
        ranges.push([start, end]);
        range_bits.push([start_bits, end_bits]);
    }
    if let Some(apart) = streams_apart(e.f, plan, setup, &range_bits) {
        require(e.f, apart);
    }
    if let Some(safe) = safe {
        let next = e.f.create_block();
        branch(e.f, setup, safe, next, vec![], plan.header, entry.clone());
        setup = next;
        e.setup = next;
    }
    let mut args = Vec::new();
    for (&(stream, _), &[start, _]) in plan.streams.iter().zip(&ranges) {
        let pointer = e.f.append_block_param(vector, Type::Ptr);
        e.pointers.insert(stream, pointer);
        args.push(start);
    }
    for &(ramp, stride) in &plan.ramps {
        let start = scalar.emit(e.f, setup, ramp);
        let start = e.splat_value(start);
        let steps = e.steps(plan.types[ramp], stride);
        let op = V::Iadd;
        let first = emit(
            e.f,
            setup,
            D::VectorBinary {
                op,
                args: [start, steps],
            },
        );
        let lanes = e.f.append_block_param(vector, e.f.value_type(first));
        e.ramps.insert(ramp, lanes);
        args.push(first);
    }
    let mut chunks: Vec<_> = (0..plan.chunks).map(|_| FxHashMap::default()).collect();
    // Each reduction's parameter and the next values of its accumulators.
    let mut reductions: Vec<(usize, Vec<Value>)> = Vec::new();
    for (index, role) in plan.roles.iter().enumerate() {
        let initial = match *role {
            Role::Step(_) => continue,
            Role::Sum(_) => iconst(e.f, setup, e.f.value_type(entry[index]), 0),
            Role::Extreme(..) => entry[index],
        };
        let initial = e.splat_value(initial);
        let mut next = Vec::new();
        let mut accumulate = |e: &mut Emit, values: Vec<Value>| {
            for value in values {
                let accumulator = e.f.append_block_param(vector, e.f.value_type(value));
                args.push(initial);
                next.push(e.combine(vector, *role, accumulator, value));
            }
        };
        let (Role::Sum(id) | Role::Extreme(_, id)) = *role else {
            unreachable!("skipped above")
        };
        if let Role::Sum(addend) = *role
            && let Some(values) = e.addends(addend, &mut chunks)
        {
            accumulate(&mut e, values);
        } else {
            for (chunk, done) in (0..).zip(&mut chunks) {
                let values = e.data(id, chunk, done);
                accumulate(&mut e, values);
            }
        }
        reductions.push((index, next));
    }
    if let Some([addr, value]) = plan.store {
        for (chunk, done) in (0..).zip(&mut chunks) {
            let values = e.data(value, chunk, done);
            let count = values.len() as u32;
            for (part, value) in (0..).zip(values) {
                let addr = e.address(addr, (chunk * count + part) * 16);
                let flags = e.flags();
                e.f.append_inst(vector, D::Store { flags, value, addr });
            }
        }
    }
    let ramps: Vec<_> = plan
        .ramps
        .iter()
        .map(|&(ramp, stride)| e.advance(e.ramps[&ramp], stride, plan.group() as u32))
        .collect();
    jump(e.f, setup, vector, args);

    // The first stream's end stops the loop.
    let mut args: Vec<_> = plan
        .streams
        .iter()
        .map(|&(stream, bytes)| e.address(stream, plan.group() as u32 * bytes))
        .collect();
    let more = cmp(e.f, vector, IntCC::Ne, args[0], ranges[0][1]);
    args.extend(ramps);
    args.extend(reductions.iter().flat_map(|(_, next)| next));
    branch(e.f, vector, more, vector, args, finish, vec![]);

    let mut finals = entry.clone();
    for (index, role) in plan.roles.iter().enumerate() {
        let Role::Step(step) = *role else { continue };
        let ty = e.f.value_type(finals[index]);
        let (ty, op) = if ty == Type::Ptr {
            (Type::I64, B::Ptradd)
        } else {
            (ty, B::Iadd)
        };
        let done = resize(e.f, finish, done, ty);
        let step = iconst(e.f, finish, ty, step);
        let offset = bin(e.f, finish, B::Imul, done, step);
        finals[index] = bin(e.f, finish, op, finals[index], offset);
    }
    for (index, next) in reductions {
        let role = plan.roles[index];
        let all = next
            .into_iter()
            .reduce(|a, b| e.combine(finish, role, a, b))
            .expect("every chunk has an accumulator");
        let op = match role {
            Role::Extreme(IntCC::Slt, _) => VectorReduceOp::Smin,
            Role::Extreme(IntCC::Sgt, _) => VectorReduceOp::Smax,
            Role::Extreme(IntCC::Ult, _) => VectorReduceOp::Umin,
            Role::Extreme(..) => VectorReduceOp::Umax,
            _ => VectorReduceOp::Add,
        };
        let all = emit(e.f, finish, D::VectorReduce { op, arg: all });
        finals[index] = match role {
            // The accumulators started from the first value.
            Role::Extreme(..) => all,
            _ => bin(e.f, finish, B::Iadd, finals[index], all),
        };
    }
    jump(e.f, finish, plan.header, finals);
}

/// Vectorizes the loop, and again with single vectors for what large groups
/// leave.
fn vectorize(f: &mut Function, mut plan: Plan, target: VectorTarget) {
    if plan.chunks > 1 && (plan.store.is_some() || plan.group() > 16) {
        let rest = f.create_block();
        let args = f.block_params(plan.header).to_vec();
        let args = args
            .into_iter()
            .map(|param| f.append_block_param(rest, f.value_type(param)))
            .collect();
        jump(f, rest, plan.header, args);
        let &entry = f.block_insts(plan.pre).last().expect("a preheader jumps");
        f.inst_data_mut(entry).branch_dests_mut()[0].block = rest;
        let header = std::mem::replace(&mut plan.header, rest);
        transform(f, &plan, target);
        plan.header = header;
        plan.pre = rest;
        plan.chunks = 1;
    }
    transform(f, &plan, target);
}

/// Vectorizes loops that store once per iteration, or those that only reduce.
pub(super) fn run(f: &mut Function, target: VectorTarget, stores: bool) -> bool {
    let mut facts = Facts::default();
    let mut changed = false;
    for header in f.blocks().collect::<Vec<_>>() {
        if f.is_block_inserted(header) && run_loop(f, &mut facts, header, target, stores) {
            changed = true;
        }
    }
    changed
}

/// Vectorizes the loop at `header` if it can.
pub(super) fn run_loop(
    f: &mut Function,
    facts: &mut Facts,
    header: Block,
    target: VectorTarget,
    stores: bool,
) -> bool {
    if target == VectorTarget::Portable {
        return false;
    }
    let Some(mut plan) = Plan::find(f, facts, header, None, target, stores) else {
        return false;
    };
    split_entry(f, &mut plan);
    if let Some(held) = plan.held.take() {
        let body = keep_value(f, &plan, &held);
        facts.invalidate();
        let rebuilt = Some([plan.pre, body]);
        let Some(next) = Plan::find(f, facts, header, rebuilt, target, stores) else {
            return true;
        };
        plan = next;
    }
    vectorize(f, plan, target);
    facts.invalidate();
    true
}
