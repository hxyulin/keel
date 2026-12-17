//! Runs four iterations of an outer loop in one pass over its inner loop.
//!
//! ```text
//! for k in 0..m { let x = a[k]; for j in 0..n { c[j] = c[j] + x * b[k][j] } }
//! ```
//!
//! reads and writes every `c[j]` once for each `k`. Here it is read and written
//! once for four of them:
//!
//! ```text
//! c[j] = (((c[j] + x0 * b0[j]) + x1 * b1[j]) + x2 * b2[j]) + x3 * b3[j]
//! ```
//!
//! Each element sees the same operations in the same order, so floating point
//! results do not change. Only the order between elements does.
//!
//! A new loop in front of the original evaluates what four outer iterations do
//! before their inner loops: the outer test, bounds checks, loads and row
//! addresses. It falls back to the original loop, with nothing stored yet, when
//! one of them leaves the common path, when the inner loops differ in their
//! range or output, or when the output overlaps anything that is read. Each test
//! comes before what relies on it, so a load in front of the inner loop has the
//! address and the value that it has in the original. The original loop also runs
//! the last iterations.
use crate::VectorTarget;
use crate::analysis::Analysis;
use crate::counted_loop::{CountedLoop, TwoBlockLoop, invariant};
use crate::ir_match::{binary_args, int_const, uses_outside};
use crate::loop_ir::{
    bin, branch_to, cmp, edge, has_debug, iconst, integer, jump, ptr_bits, ranges_disjoint, remap,
    remapped,
};
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{
    BinaryOp as B, Block, BlockCall, Function, Inst, InstData as D, IntCC, MemoryEffects, Type,
    Value,
};

/// Outer iterations that share one pass over the inner loop.
const WIDTH: usize = 4;
/// Below this, the checks cost more than the accesses they save.
const MIN_TRIPS: i64 = 16;
const MAX_PATH_BLOCKS: usize = 12;
/// Instructions of one outer iteration outside the inner loop. The new loop
/// holds `WIDTH` copies of them.
const MAX_PATH_INSTS: usize = 64;
const MAX_PATH_LOADS: usize = 4;
const MAX_BODY_INSTS: usize = 16;

pub(crate) static LOOP_JAM: crate::BuiltinPass = crate::BuiltinPass::serial(
    "loop-jam",
    "run four iterations of an outer loop in one pass over an inner loop that updates memory",
    |f, context| context.target == VectorTarget::Aarch64Neon && run(f),
    crate::PassFamily::Unroll,
);

/// An access of the inner loop to `base + (iv << shift)`.
#[derive(Clone, Copy)]
struct Stream {
    base: Value,
    shift: i64,
}

struct Nest {
    /// The outer header, with the edge of each block that the common path takes,
    /// up to the preheader of the inner loop.
    path: Vec<(Block, usize)>,
    /// What an outer iteration does after its inner loop.
    tail: Vec<Block>,
    /// The edge that leaves the inner loop.
    exit: BlockCall,
    /// The edges that enter the outer loop.
    entry: Inst,
    header: Block,
    inner: CountedLoop,
    /// The address that the inner loop updates, and where it lies.
    updated: Value,
    output: Stream,
    /// The other stream that the inner loop reads.
    input: Option<Stream>,
}

fn run(f: &mut Function) -> bool {
    // An outer loop needs two back edges in the function, and the cheapest test
    // of those is the number of branches to an earlier block.
    let backward = f
        .blocks()
        .filter(|&b| {
            f.block_insts(b).last().is_some_and(|&term| {
                f.inst_data(term)
                    .branch_dests()
                    .iter()
                    .any(|dest| dest.block <= b)
            })
        })
        .take(2)
        .count();
    if backward < 2 || has_debug(f) || !f.debug_scopes.is_empty() {
        return false;
    }
    let headers: Vec<_> = f.blocks().collect();
    let mut changed = false;
    for header in headers {
        if f.block_params(header).len() != 1 {
            continue;
        }
        if let Some(nest) = analyze(f, header) {
            transform(f, &nest);
            changed = true;
        }
    }
    changed
}

/// An instruction that can run again, or earlier, without anyone noticing.
fn pure(data: &D) -> bool {
    !data.is_terminator()
        && !data.is_pinned()
        && !data.may_trap()
        && data.memory_effects() == MemoryEffects::None
}

/// A read that the program also makes in the original order, so that only a
/// fault could show the difference. `notrap` and `trap_ub` rule that out.
fn plain_load(data: &D) -> bool {
    matches!(data, D::Load { flags, .. } if !flags.volatile && (flags.notrap || flags.trap_ub))
}

fn analyze(f: &Function, header: Block) -> Option<Nest> {
    let mut analysis = None;
    let inner = CountedLoop::find(f, &mut analysis, header)?;
    let analysis = analysis.expect("CountedLoop::find computed the analyses");
    let TwoBlockLoop {
        body,
        pre,
        body_edge,
        entry,
        ..
    } = inner.shape;
    if f.value_type(inner.iv) != Type::I64 {
        return None;
    }
    let D::Jump { dest } = f.inst_data(entry) else {
        unreachable!("TwoBlockLoop::find checked the entry")
    };
    if let (Some(start), Some(bound)) = (int_const(f, dest.args[0]), int_const(f, inner.bound))
        && bound.checked_sub(start).is_none_or(|n| n < MIN_TRIPS)
    {
        return None;
    }
    let (updated, output, input) = body_streams(f, &analysis, &inner)?;
    let path = outer_path(f, &analysis, pre, header)?;
    let outer = path[0].0;
    let outer_loop = analysis.loops(f).loop_at(outer)?;
    let &branch = f.block_insts(header).last()?;
    let exit = f.inst_data(branch).branch_dests()[1 - body_edge].clone();
    let tail = outer_tail(f, &analysis, header, &exit, outer)?;

    // One entry into the outer loop. A loop this pass left behind has more: the
    // edges on which the new loop gives up.
    let mut entries = analysis
        .cfg
        .preds(outer)
        .iter()
        .copied()
        .filter(|b| !outer_loop.blocks.contains(b));
    let (Some(before), None) = (entries.next(), entries.next()) else {
        return None;
    };
    let &entry = f.block_insts(before).last()?;
    if !matches!(f.inst_data(entry), D::Jump { .. } | D::Brif { .. }) {
        return None;
    }
    if f.inst_data(entry)
        .branch_dests()
        .iter()
        .filter(|dest| dest.block == outer)
        .count()
        != 1
    {
        return None;
    }

    let (mut insts, mut loads) = (0, 0);
    for &block in path.iter().map(|(b, _)| b).chain(&tail) {
        let (_, rest) = f.block_insts(block).split_last()?;
        insts += rest.len();
        for &inst in rest {
            let data = f.inst_data(inst);
            if f.inst_loc(inst).is_some() || f.inst_results(inst).len() != 1 {
                return None;
            }
            if plain_load(data) && !tail.contains(&block) {
                loads += 1;
            } else if !pure(data) {
                return None;
            }
        }
    }
    if insts > MAX_PATH_INSTS || loads > MAX_PATH_LOADS {
        return None;
    }
    // The new loop has no counterpart for a value of the inner loop that is used
    // after it, apart from the literals.
    let local: FxHashSet<Value> = [body, header]
        .iter()
        .flat_map(|&b| f.block_insts(b))
        .filter(|&&i| !matches!(f.inst_data(i), D::Iconst { .. }))
        .flat_map(|&i| f.inst_results(i))
        .copied()
        .chain([inner.iv])
        .collect();
    if exit.args.iter().any(|&v| local.contains(&f.resolve(v)))
        || uses_outside(f, |b| b == body || b == header, |v| local.contains(&v))
    {
        return None;
    }
    Some(Nest {
        path,
        tail,
        exit,
        entry,
        header,
        updated,
        output,
        input,
        inner,
    })
}

/// The one address that the inner loop reads and then writes, and its other
/// input.
fn body_streams(
    f: &Function,
    analysis: &Analysis,
    inner: &CountedLoop,
) -> Option<(Value, Stream, Option<Stream>)> {
    let insts = f.block_insts(inner.shape.body);
    let (_, insts) = insts.split_last()?;
    if insts.len() > MAX_BODY_INSTS {
        return None;
    }
    let mut stores = insts.iter().copied().filter_map(|i| match f.inst_data(i) {
        D::Store { flags, value, addr } => Some((i, *flags, *value, f.resolve(*addr))),
        _ => None,
    });
    let (store, flags, value, updated) = stores.next()?;
    if stores.next().is_some() || flags.volatile || !(flags.notrap || flags.trap_ub) {
        return None;
    }
    let ty = f.value_type(f.resolve(value));
    let output = stream(f, analysis, inner, updated, ty)?;
    let mut reads_output = false;
    let mut input = None;
    let mut stored = false;
    for &inst in insts {
        if f.inst_loc(inst).is_some() {
            return None;
        }
        if inst == store {
            stored = true;
            continue;
        }
        if f.inst_results(inst).len() != 1 {
            return None;
        }
        let data = f.inst_data(inst);
        if let D::Load {
            ty: loaded, addr, ..
        } = *data
        {
            if !plain_load(data) {
                return None;
            }
            if f.resolve(addr) == updated {
                // A read after the write would have to see this copy's value.
                if loaded != ty || stored {
                    return None;
                }
                reads_output = true;
            } else if input
                .replace(stream(f, analysis, inner, f.resolve(addr), loaded)?)
                .is_some()
            {
                return None;
            }
        } else if !pure(data) {
            return None;
        }
    }
    reads_output.then_some((updated, output, input))
}

/// `addr` as consecutive elements of `ty` behind a base that the inner loop does
/// not change.
fn stream(
    f: &Function,
    analysis: &Analysis,
    inner: &CountedLoop,
    addr: Value,
    ty: Type,
) -> Option<Stream> {
    let bytes = i64::from(ty.bytes()?);
    if !(ty.is_int() || ty.is_float()) || !matches!(bytes, 1 | 2 | 4 | 8) {
        return None;
    }
    let shift = i64::from(bytes.trailing_zeros());
    let (_, [base, offset]) = binary_args(f, addr, B::Ptradd)?;
    let scaled = offset == inner.iv && shift == 0
        || binary_args(f, offset, B::Shl)
            .is_some_and(|(_, [index, by])| index == inner.iv && int_const(f, by) == Some(shift))
        || binary_args(f, offset, B::Imul)
            .is_some_and(|(_, [index, by])| index == inner.iv && int_const(f, by) == Some(bytes));
    (scaled && invariant(f, &analysis.dom, inner.shape.pre, base)).then_some(Stream { base, shift })
}

/// The blocks from the header of the loop around `inner` to its preheader `pre`,
/// each entered only from the one before it.
fn outer_path(
    f: &Function,
    analysis: &Analysis,
    pre: Block,
    inner: Block,
) -> Option<Vec<(Block, usize)>> {
    let mut path = vec![(pre, 0)];
    let mut block = pre;
    loop {
        if let Some(outer) = analysis.loops(f).loop_at(block) {
            path.reverse();
            return outer.blocks.contains(&inner).then_some(path);
        }
        let &[pred] = analysis.cfg.preds(block) else {
            return None;
        };
        if path.len() == MAX_PATH_BLOCKS {
            return None;
        }
        let data = f.inst_data(*f.block_insts(pred).last()?);
        let dests = match data {
            D::Jump { .. } | D::Brif { .. } => data.branch_dests(),
            _ => return None,
        };
        let edge = dests.iter().position(|dest| dest.block == block)?;
        if dests.iter().filter(|dest| dest.block == block).count() != 1 {
            return None;
        }
        path.push((pred, edge));
        block = pred;
    }
}

/// The blocks from the exit of the inner loop back to the outer header, which
/// run without a test.
fn outer_tail(
    f: &Function,
    analysis: &Analysis,
    inner: Block,
    exit: &BlockCall,
    outer: Block,
) -> Option<Vec<Block>> {
    let mut tail = Vec::new();
    let (mut from, mut to) = (inner, exit.block);
    while to != outer {
        if analysis.cfg.preds(to) != [from] || tail.len() == MAX_PATH_BLOCKS {
            return None;
        }
        let D::Jump { dest } = f.inst_data(*f.block_insts(to).last()?) else {
            return None;
        };
        tail.push(to);
        (from, to) = (to, dest.block);
    }
    Some(tail)
}

/// The instructions of `block` that its terminator depends on.
fn before_terminator(f: &Function, block: Block) -> (Vec<Inst>, Inst) {
    let (&term, insts) = f.block_insts(block).split_last().expect("a terminator");
    (insts.to_vec(), term)
}

fn clone(f: &mut Function, to: Block, inst: Inst, map: &mut FxHashMap<Value, Value>) {
    let data = remapped(f, inst, map);
    let new = f.append_inst(to, data);
    map.insert(f.first_result(inst), f.first_result(new));
}

fn bind(f: &Function, map: &mut FxHashMap<Value, Value>, dest: &BlockCall) {
    let args: Vec<_> = dest.args.iter().map(|&v| remap(f, map, v)).collect();
    map.extend(f.block_params(dest.block).iter().copied().zip(args));
}

fn transform(f: &mut Function, nest: &Nest) {
    let outer = nest.path[0].0;
    let types: Vec<_> = f
        .block_params(outer)
        .iter()
        .map(|&v| f.value_type(v))
        .collect();
    let first = f.create_block();
    let entry: Vec<_> = types
        .iter()
        .map(|&ty| f.append_block_param(first, ty))
        .collect();
    for dest in f.inst_data_mut(nest.entry).branch_dests_mut() {
        if dest.block == outer {
            dest.block = first;
        }
    }
    let give_up = edge(outer, &entry);

    // What each of the outer iterations does around its inner loop.
    let mut at = first;
    let mut next = entry;
    let mut copies: Vec<FxHashMap<Value, Value>> = Vec::with_capacity(WIDTH);
    let mut written = None;
    for _ in 0..WIDTH {
        let mut map: FxHashMap<Value, Value> =
            f.block_params(outer).iter().copied().zip(next).collect();
        for &(block, taken) in &nest.path {
            let (insts, term) = before_terminator(f, block);
            for inst in insts {
                if let D::Load { ty, addr, .. } = *f.inst_data(inst)
                    && let Some(written) = written
                {
                    // The stores of the copies before this one come later now.
                    let from = remap(f, &map, addr);
                    let from = ptr_bits(f, at, from);
                    // Pointers of the only target have eight bytes.
                    let bytes = integer(f, at, ty.bytes().unwrap_or(8).into());
                    let to = bin(f, at, B::Iadd, from, bytes);
                    let apart = ranges_disjoint(f, at, written, [from, to]);
                    at = require(f, at, apart, &give_up);
                }
                clone(f, at, inst, &mut map);
            }
            match f.inst_data(term).clone() {
                D::Jump { dest } => bind(f, &mut map, &dest),
                D::Brif { cond, dests } => {
                    let cond = remap(f, &map, cond);
                    let stay = f.create_block();
                    let mut edges = [give_up.clone(), give_up.clone()];
                    edges[taken] = edge(stay, &[]);
                    let [yes, no] = edges;
                    branch_to(f, at, cond, yes, no);
                    at = stay;
                    bind(f, &mut map, &dests[taken]);
                }
                _ => unreachable!("outer_path accepts jumps and branches"),
            }
        }
        // `bind` gave the inner counter its start. The bound and the exit can
        // use literals of the inner header, which holds nothing else but the test.
        for literal in before_terminator(f, nest.header).0 {
            if matches!(f.inst_data(literal), D::Iconst { .. }) {
                clone(f, at, literal, &mut map);
            }
        }
        let mut dest = nest.exit.clone();
        for &block in &nest.tail {
            bind(f, &mut map, &dest);
            let (insts, term) = before_terminator(f, block);
            for inst in insts {
                clone(f, at, inst, &mut map);
            }
            dest = f.inst_data(term).branch_dests()[0].clone();
        }
        next = dest.args.iter().map(|&v| remap(f, &map, v)).collect();
        if let Some(first) = copies.first() {
            if let Some(same) = same_output(f, at, nest, first, &map) {
                at = require(f, at, same, &give_up);
            }
        } else {
            // The other copies only pay off in front of a long inner loop.
            let long = long_enough(f, at, nest, &map);
            at = require(f, at, long, &give_up);
            written = Some(range(f, at, nest, &map, nest.output));
        }
        copies.push(map);
    }

    if let Some(input) = nest.input {
        let written = written.expect("the first copy set the range");
        let mut safe = iconst(f, at, Type::I8, 1);
        for copy in &copies {
            let read = range(f, at, nest, copy, input);
            let apart = ranges_disjoint(f, at, written, read);
            safe = bin(f, at, B::And, safe, apart);
        }
        at = require(f, at, safe, &give_up);
    }

    let header = f.create_block();
    let body = f.create_block();
    let after = f.create_block();
    let iv = f.append_block_param(header, Type::I64);
    let start = copies[0][&nest.inner.iv];
    let bound = remap(f, &copies[0], nest.inner.bound);
    jump(f, at, header, vec![start]);
    let below = if nest.inner.signed {
        IntCC::Slt
    } else {
        IntCC::Ult
    };
    let more = cmp(f, header, below, iv, bound);
    branch_to(f, header, more, edge(body, &[]), edge(after, &[]));
    update(f, nest, &mut copies, (header, body), iv);
    jump(f, after, first, next);
}

/// Whether the first copy's inner loop runs at least `MIN_TRIPS` times.
fn long_enough(f: &mut Function, at: Block, nest: &Nest, map: &FxHashMap<Value, Value>) -> Value {
    let (start, bound) = (map[&nest.inner.iv], remap(f, map, nest.inner.bound));
    let trips = bin(f, at, B::Isub, bound, start);
    let min = integer(f, at, MIN_TRIPS);
    let long = cmp(f, at, IntCC::Uge, trips, min);
    // The difference of an empty range is a large unsigned number.
    let cond = if nest.inner.signed {
        IntCC::Sge
    } else {
        IntCC::Uge
    };
    let ordered = cmp(f, at, cond, bound, start);
    bin(f, at, B::And, long, ordered)
}

/// Continues in a new block if `test` holds.
fn require(f: &mut Function, at: Block, test: Value, give_up: &BlockCall) -> Block {
    let stay = f.create_block();
    branch_to(f, at, test, edge(stay, &[]), give_up.clone());
    stay
}

/// Whether a later copy's inner loop updates the same elements as the first
/// one's. `None` if that is certain.
fn same_output(
    f: &mut Function,
    at: Block,
    nest: &Nest,
    first: &FxHashMap<Value, Value>,
    copy: &FxHashMap<Value, Value>,
) -> Option<Value> {
    let mut same = None;
    for value in [nest.inner.iv, nest.inner.bound, nest.output.base] {
        let (a, b) = (remap(f, first, value), remap(f, copy, value));
        if a != b {
            let equal = cmp(f, at, IntCC::Eq, a, b);
            same = Some(same.map_or(equal, |same| bin(f, at, B::And, same, equal)));
        }
    }
    same
}

/// The addresses from the first to behind the last element of `stream` that a
/// copy's inner loop touches. It touches all of them, so one of its accesses
/// faults if this range wraps, which `notrap` and `trap_ub` rule out.
fn range(
    f: &mut Function,
    at: Block,
    nest: &Nest,
    map: &FxHashMap<Value, Value>,
    stream: Stream,
) -> [Value; 2] {
    let base = remap(f, map, stream.base);
    let base = ptr_bits(f, at, base);
    let shift = integer(f, at, stream.shift);
    [nest.inner.iv, nest.inner.bound].map(|index| {
        let index = remap(f, map, index);
        let offset = bin(f, at, B::Shl, index, shift);
        bin(f, at, B::Iadd, base, offset)
    })
}

/// The inner loop's body for every copy, with one read and one write of the
/// output.
fn update(
    f: &mut Function,
    nest: &Nest,
    copies: &mut [FxHashMap<Value, Value>],
    (header, body): (Block, Block),
    iv: Value,
) {
    let (insts, _) = before_terminator(f, nest.inner.shape.body);
    // The later copies only need what their stored value depends on.
    let mut needed = FxHashSet::default();
    for &inst in insts.iter().rev() {
        match f.inst_data(inst) {
            D::Store { value, .. } => {
                needed.insert(f.resolve(*value));
            }
            D::Load { addr, .. } if f.resolve(*addr) == nest.updated => {}
            data if needed.contains(&f.first_result(inst)) => data.for_each_operand(|v| {
                needed.insert(f.resolve(v));
            }),
            _ => {}
        }
    }
    let mut current = None;
    for (copy, map) in copies.iter_mut().enumerate() {
        map.insert(nest.inner.iv, iv);
        for &inst in &insts {
            match *f.inst_data(inst) {
                D::Store { value, .. } => current = Some(remap(f, map, value)),
                D::Load { addr, .. } if copy > 0 && f.resolve(addr) == nest.updated => {
                    let value = current.expect("the first copy stored a value");
                    map.insert(f.first_result(inst), value);
                }
                _ if copy == 0 || needed.contains(&f.first_result(inst)) => {
                    clone(f, body, inst, map);
                }
                _ => {}
            }
        }
    }
    let store = insts
        .iter()
        .find(|&&i| matches!(f.inst_data(i), D::Store { .. }))
        .expect("body_streams found the store");
    let D::Store { flags, .. } = *f.inst_data(*store) else {
        unreachable!()
    };
    let store = D::Store {
        flags,
        value: current.expect("every copy stored a value"),
        addr: copies[0][&nest.updated],
    };
    f.append_inst(body, store);
    let next = copies[0][&f.first_result(nest.inner.step)];
    jump(f, body, header, vec![next]);
}
