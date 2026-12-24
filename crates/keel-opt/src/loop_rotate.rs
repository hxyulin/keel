//! Bounded guarded rotation. Header tests are copied to the latch; the original
//! entry guard remains, so no body access executes on an empty loop.
use crate::VectorTarget;
use crate::loop_ir::{clone_inst, has_debug, remapped};
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{BinaryOp, Block, Function, InsertPoint, Inst, InstData as D, Value};

const MAX_FORWARD_BLOCKS: usize = 12;
/// Body blocks of a rotated loop. Rotation only copies the header test, so the
/// bound limits the scans and not the growth. Of the loops over four blocks
/// that pass every other check in the application corpus, 156 of 163 have at
/// most 16; the largest has 35.
const MAX_REGION_BLOCKS: usize = 16;
/// The largest body, with one latch, that may carry a header result. A carried
/// sum such as the `i + 4` of `i + 4 <= n` becomes a second induction variable
/// with its own move on the back edge. Small loops rotated with that cost
/// before the larger shapes were admitted, and keep doing so.
const MAX_CARRY_REGION_BLOCKS: usize = 4;

pub(crate) static LOOP_ROTATE: crate::BuiltinPass = crate::BuiltinPass::serial(
    "loop-rotate",
    "rotate small loops with early exits while retaining their entry guard",
    |f, ctx| run(f, Rotation::Full(ctx.target)),
    crate::PassFamily::Other,
);

/// A rotated loop can become a single block, where `load-reuse` keeps a
/// repeatedly stored field in a register. Other functions skip the cleanup.
pub(crate) static LOOP_ROTATE_REUSE: crate::BuiltinPass = crate::BuiltinPass::new(
    "loop-rotate-reuse",
    "rotate loops, then reuse loads in the functions that changed",
    |f, ctx| {
        if !run(f, Rotation::Balanced(ctx.target)) {
            return false;
        }
        crate::simplify_cfg::run(f);
        crate::load_reuse::run_with_gvn(f);
        crate::phi_simplify::run(f);
        crate::dce::run(f);
        true
    },
);

#[derive(Clone, Copy)]
enum Rotation {
    Balanced(VectorTarget),
    Full(VectorTarget),
    BatchedTail,
}

fn run(f: &mut Function, mode: Rotation) -> bool {
    if has_debug(f) {
        return false;
    }
    let headers: Vec<_> = f.blocks().collect();
    let mut changed = false;
    for h in headers {
        changed |= rotate(f, h, mode);
    }
    changed
}

/// Versioned batching creates several guarded entries to its original tail.
/// Keep that admission local rather than changing ordinary loop rotation.
pub(crate) fn rotate_batched_tail(f: &mut Function, h: Block) -> bool {
    rotate(f, h, Rotation::BatchedTail)
}
fn rotate(f: &mut Function, h: Block, mode: Rotation) -> bool {
    let Some((&branch, tests)) = f.block_insts(h).split_last() else {
        return false;
    };
    if !(1..=4).contains(&tests.len()) || f.block_params(h).len() > 4 {
        return false;
    }
    let D::Brif { dests, .. } = f.inst_data(branch) else {
        return false;
    };
    if dests[0].block == dests[1].block || dests.iter().any(|dest| dest.block == h) {
        return false;
    }
    // Only cheap total tests may be duplicated. In particular never duplicate a
    // load, divide, overflow check, call, or debugger location.
    for &i in tests {
        if !matches!(
            f.inst_data(i),
            D::Iconst { .. }
                | D::Icmp { .. }
                | D::Binary {
                    op: keel_ir::BinaryOp::Iadd | keel_ir::BinaryOp::Isub,
                    ..
                }
        ) || f.inst_results(i).len() != 1
            || f.resolve(f.first_result(i)) != f.first_result(i)
        {
            return false;
        }
    }
    let analysis = crate::analysis::get(f);
    let (cfg, dom) = (&analysis.cfg, &analysis.dom);
    let preds = cfg.preds(h);
    // Find the natural loop from its back edges. Early returns and the common
    // tail are exits, rather than extra blocks to absorb into the loop.
    let mut latches: Vec<Block> = Vec::new();
    let mut back_edges = 0;
    for &b in preds {
        if dom.dominates(h, b) {
            back_edges += 1;
            if !latches.contains(&b) {
                latches.push(b);
            }
        }
    }
    // Every external predecessor still goes through the original guard.
    if !matches!(mode, Rotation::BatchedTail) && !(1..=2).contains(&(preds.len() - back_edges)) {
        return false;
    }
    // A scan can advance one byte here, or consume a variable-length
    // sequence and restart with a different slice. Rotate just the direct
    // edge. The restart still goes through the original guard.
    let scan = if matches!(mode, Rotation::Full(_)) && latches.len() == 2 && back_edges == 2 {
        dests.iter().find_map(|d| {
            let b = d.block;
            let restart = match latches[..] {
                [x, y] if x == b => y,
                [x, y] if y == b => x,
                _ => return None,
            };
            if !dom.dominates(b, restart) || cfg.preds(b) != [h] {
                return None;
            }
            scan_address(f, h, b, restart).map(|addr| (b, addr))
        })
    } else {
        None
    };
    if let Some((body, _)) = scan {
        latches.retain(|&b| b == body);
        back_edges = 1;
    }
    let jumps_back = |b: Block| {
        f.block_insts(b)
            .last()
            .is_some_and(|&i| matches!(f.inst_data(i), D::Jump { dest } if dest.block == h))
    };
    // The copied test replaces the jump of one latch. Any other set of back
    // edges first meets in a new latch, which pays when it takes the place of
    // a jump: one that a latch already ends in, or the one that follows the
    // moves of a conditional back edge. That second case is decided below.
    let jumps = latches.iter().any(|&b| jumps_back(b));
    let merge = match latches[..] {
        [] => return false,
        [_] if jumps => false,
        _ if matches!(mode, Rotation::BatchedTail) => return false,
        _ => true,
    };
    // What a new latch passes on for each header parameter: the value every
    // back edge passes, or none when they differ and the latch must merge them.
    let passed = if merge {
        back_edge_values(f, h, &latches)
    } else {
        Vec::new()
    };
    let mut region = FxHashSet::default();
    let mut work = latches.clone();
    while let Some(b) = work.pop() {
        if b == h || !region.insert(b) {
            continue;
        }
        if region.len() > MAX_REGION_BLOCKS || !dom.dominates(h, b) || f.block_insts(b).len() > 32 {
            return false;
        }
        work.extend(cfg.preds(b).iter().copied());
    }
    // Either target can enter the body: `while !done()` exits on true.
    let [first, second] = &**dests;
    let entry = match (
        region.contains(&first.block),
        region.contains(&second.block),
    ) {
        (true, false) => first,
        (false, true) => second,
        _ => return false,
    };
    let body = entry.block;
    if !entry.args.is_empty() || !f.block_params(body).is_empty() || cfg.preds(body) != [h] {
        return false;
    }
    let mut calls = FxHashSet::default();
    for b in region.iter().copied().chain([h]) {
        let Some(&term) = f.block_insts(b).last() else {
            return false;
        };
        if !matches!(f.inst_data(term), D::Jump { .. } | D::Brif { .. }) {
            return false;
        }
        for &i in f.block_insts(b) {
            // Source locations in the loop retain their original graph.
            if f.inst_loc(i).is_some() {
                return false;
            }
            if matches!(f.inst_data(i), D::Call { .. } | D::CallIndirect { .. }) {
                calls.insert(b);
            }
        }
    }
    // An iteration that calls spends far more than the jump rotation removes,
    // so a loop with calls rotates only when some path from the top of the
    // body to a back edge makes none, as when the call handles a rare input.
    if !calls.is_empty() {
        let mut seen = FxHashSet::default();
        let mut work = vec![body];
        let mut quiet = false;
        while let Some(b) = work.pop() {
            if calls.contains(&b) || !seen.insert(b) {
                continue;
            }
            for &succ in cfg.succs(b) {
                quiet |= succ == h;
                if region.contains(&succ) {
                    work.push(succ);
                }
            }
        }
        if !quiet {
            return false;
        }
        // A value that a new latch merges lives only in that latch, so it
        // gets a register that calls clobber, while the header parameter it
        // feeds crosses the call in one that they preserve. Every back edge
        // then moves, and a conditional one also jumps. Around a call the
        // back edges therefore meet only when the latch merges nothing.
        if passed.iter().any(Option::is_none) {
            return false;
        }
    }
    // A bounded topological elimination also rejects irreducible body cycles.
    let mut pending = region.clone();
    while !pending.is_empty() {
        let ready: Vec<_> = pending
            .iter()
            .copied()
            .filter(|&b| cfg.preds(b).iter().all(|p| !pending.contains(p)))
            .collect();
        if ready.is_empty() {
            return false;
        }
        for b in ready {
            pending.remove(&b);
        }
    }
    if scan.is_some() {
        // The restart path sees the current index too. Only the direct
        // edge joins the latch, so its other successor need not be acyclic.
        for b in f.blocks().filter(|&b| dom.dominates(body, b)) {
            if f.block_insts(b).iter().any(|&i| f.inst_loc(i).is_some()) {
                return false;
            }
            region.insert(b);
        }
    }
    // Forward only values used beyond the old header. Forwarding a test result
    // used only by its branch would force compare materialization in codegen.
    let mut carried = f.block_params(h).to_vec();
    carried.extend(tests.iter().map(|&i| f.first_result(i)));
    if f.block_params(h).iter().any(|&v| f.resolve(v) != v) {
        return false;
    }
    // At most four parameters and four header results can be carried. Record
    // only their uses, rather than hashing every value used in the function.
    // A candidate used outside the header is necessarily retained, so this
    // same scan also discovers blocks needing forwarded values.
    let mut used = 0u16;
    let mut work = Vec::new();
    let mut reads: Vec<(Block, u16)> = Vec::new();
    // A sum that every back edge passes and nothing else reads can move into
    // the new latch. There the parameter it replaces ends, so the two share a
    // register even when an exit reads the parameter after the sum's old
    // place. Count the uses of each such sum in the same scan.
    let mut sums: Vec<Option<(Value, Inst, usize)>> = passed
        .iter()
        .map(|&value| {
            let keel_ir::ValueDef::Result(inst, 0) = f.value_def(value?) else {
                return None;
            };
            let movable = matches!(
                f.inst_data(inst),
                D::Binary {
                    op: keel_ir::BinaryOp::Iadd
                        | keel_ir::BinaryOp::Isub
                        | keel_ir::BinaryOp::Ptradd,
                    ..
                }
            ) && f.inst_results(inst).len() == 1
                && region.contains(&f.inst_block(inst));
            movable.then_some((value?, inst, 0))
        })
        .collect();
    let mut restart_use = None;
    let shared = scan.map(|(_, addr)| f.first_result(addr));
    let mut address_uses = 0;
    for b in analysis.possible_users(f, h) {
        let mut uses = 0u16;
        for &i in f.block_insts(b) {
            f.inst_data(i).for_each_operand(|v| {
                let value = f.resolve(v);
                if shared == Some(value) {
                    address_uses += 1;
                    if b != body {
                        restart_use = Some(i);
                    }
                }
                if let Some(index) = carried.iter().position(|&candidate| candidate == value) {
                    uses |= 1 << index;
                }
                for (sum, _, count) in sums.iter_mut().flatten() {
                    *count += usize::from(*sum == value);
                }
            });
        }
        if uses != 0 {
            used |= uses;
            reads.push((b, uses));
            if !region.contains(&b) {
                work.push(b);
            }
        }
    }
    // Walk backward through exit paths to carry the current values to their
    // uses. An external predecessor must also have the header in scope.
    let mut forwarded = FxHashSet::default();
    while let Some(b) = work.pop() {
        if b == h || region.contains(&b) || !forwarded.insert(b) {
            continue;
        }
        if forwarded.len() > MAX_FORWARD_BLOCKS || !dom.dominates(h, b) {
            return false;
        }
        for &pred in cfg.preds(b) {
            let Some(&term) = f.block_insts(pred).last() else {
                return false;
            };
            if !matches!(
                f.inst_data(term),
                D::Jump { .. } | D::Brif { .. } | D::Switch { .. }
            ) {
                return false;
            }
            work.push(pred);
        }
    }
    let mut index = 0;
    carried.retain(|_| {
        let keep = used & (1 << index) != 0;
        index += 1;
        keep
    });
    // Only the back edges may read a sum that moves.
    for sum in &mut sums {
        sum.take_if(|&mut (_, _, count)| count != back_edges);
    }
    if merge && !jumps {
        // The new latch pays only if it ends every move, which takes the sum
        // of each moved parameter being computed there.
        let moved = conditional_latch_moves(f, cfg, h, &latches, reads);
        if moved == 0 || (0..sums.len()).any(|k| moved & (1 << k) != 0 && sums[k].is_none()) {
            return false;
        }
    }
    if (merge || region.len() > MAX_CARRY_REGION_BLOCKS)
        && carried.iter().any(|v| !f.block_params(h).contains(v))
    {
        return false;
    }
    if scan.is_some() && (address_uses != 2 || restart_use.is_none()) {
        return false;
    }
    let tests = tests.to_vec();
    if latches == [body]
        && matches!(
            mode,
            Rotation::Balanced(VectorTarget::X86Sse2) | Rotation::Full(VectorTarget::X86Sse2)
        )
        && let Some(cursor) =
            crate::loop_strength_reduce::wide_stream(f, h, body, matches!(mode, Rotation::Full(_)))
    {
        carried.push(cursor);
    }
    let latch = if merge {
        let sums: Vec<_> = sums.iter().flatten().map(|&(_, inst, _)| inst).collect();
        merge_latches(f, h, &latches, &passed, &sums)
    } else {
        latches[0]
    };
    region.insert(latch);
    let body_map: FxHashMap<_, _> = carried
        .iter()
        .map(|&v| (v, f.append_block_param(body, f.value_type(v))))
        .collect();
    let exit_maps: FxHashMap<_, FxHashMap<_, _>> = forwarded
        .iter()
        .map(|&b| {
            (
                b,
                carried
                    .iter()
                    .map(|&v| (v, f.append_block_param(b, f.value_type(v))))
                    .collect(),
            )
        })
        .collect();
    for b in region.iter().copied().chain(forwarded.iter().copied()) {
        let map = exit_maps.get(&b).unwrap_or(&body_map);
        for i in f.block_insts(b).to_vec() {
            *f.inst_data_mut(i) = remapped(f, i, map);
        }
    }
    if let (Some((_, addr)), Some(user)) = (scan, restart_use) {
        // Recompute the address where the restart consumes it. Its only
        // remaining use in the scan can fold into an indexed load.
        let mut map = FxHashMap::default();
        clone_inst(f, InsertPoint::Before(user), addr, &mut map);
        *f.inst_data_mut(user) = remapped(f, user, &map);
    }
    let back = *f.block_insts(latch).last().unwrap();
    let args = f.inst_data(back).branch_dests()[0].args.clone();
    let mut next: FxHashMap<Value, Value> = f.block_params(h).iter().copied().zip(args).collect();
    for i in tests {
        clone_inst(f, keel_ir::InsertPoint::Before(back), i, &mut next);
    }
    *f.inst_data_mut(back) = remapped(f, branch, &next);
    // Existing exit arguments precede the new forwarding arguments.
    for b in region
        .iter()
        .copied()
        .chain([h])
        .chain(forwarded.iter().copied())
    {
        let term = *f.block_insts(b).last().unwrap();
        for dest in f.inst_data_mut(term).branch_dests_mut() {
            if dest.block == body || forwarded.contains(&dest.block) {
                let map = if b == h {
                    None
                } else if b == latch {
                    Some(&next)
                } else if region.contains(&b) {
                    Some(&body_map)
                } else {
                    Some(&exit_maps[&b])
                };
                dest.args
                    .extend(carried.iter().map(|v| map.map_or(*v, |m| m[v])));
            }
        }
    }
    true
}

/// Find a byte load indexed by the header parameter that advances on
/// the direct edge. Other parameters must stay fixed until the restart.
fn scan_address(f: &Function, h: Block, body: Block, restart: Block) -> Option<Inst> {
    use crate::ir_match::{binary_args, int_const};
    let D::Jump { dest } = f.inst_data(*f.block_insts(restart).last()?) else {
        return None;
    };
    let (&term, insts) = f.block_insts(body).split_last()?;
    let D::Brif { dests, .. } = f.inst_data(term) else {
        return None;
    };
    let back = dests.iter().find(|d| d.block == h)?;
    if insts.len() > 32 {
        return None;
    }
    let mut changed = f
        .block_params(h)
        .iter()
        .zip(&back.args)
        .filter(|&(p, a)| *p != f.resolve(*a));
    let (&index, &next) = changed.next()?;
    let (step, [from, by]) = binary_args(f, next, BinaryOp::Iadd)?;
    if changed.next().is_some()
        || f.inst_block(step) != body
        || from != index
        || int_const(f, by) != Some(1)
    {
        return None;
    }
    insts.iter().find_map(|&i| {
        let D::Load {
            ty: keel_ir::Type::I8,
            addr,
            ..
        } = *f.inst_data(i)
        else {
            return None;
        };
        let (address, [base, offset]) = binary_args(f, addr, BinaryOp::Ptradd)?;
        let slot = f.block_params(h).iter().position(|&p| p == base)?;
        let (_, [cursor, _]) = binary_args(f, dest.args[slot], BinaryOp::Ptradd)?;
        (offset == index && f.inst_block(address) == body && cursor == f.resolve(addr))
            .then_some(address)
    })
}

/// The header parameters of `h` for which a conditional back edge passes a
/// new value while the branch's other successor still reads the parameter.
/// The two values are then live together, so the edge needs a move and, being
/// critical, a block of its own that ends in a jump to the header. `reads`
/// lists, for every other block that reads header parameters, which ones it
/// reads.
fn conditional_latch_moves(
    f: &Function,
    cfg: &keel_ir::dominators::ControlFlowGraph,
    h: Block,
    latches: &[Block],
    reads: Vec<(Block, u16)>,
) -> u16 {
    let params = f.block_params(h);
    // A parameter is live into every block from which a read is reachable
    // without passing the header. The callers bound those blocks: they are the
    // loop's body and the exit blocks that receive forwarded values.
    let mut live: FxHashMap<Block, u16> = FxHashMap::default();
    let mut work = reads;
    while let Some((b, mask)) = work.pop() {
        if b == h {
            continue;
        }
        let mask = mask & ((1 << params.len()) - 1);
        let known = live.entry(b).or_default();
        if mask & !*known == 0 {
            continue;
        }
        *known |= mask;
        work.extend(cfg.preds(b).iter().map(|&pred| (pred, mask)));
    }
    let mut moved = 0;
    for &latch in latches {
        let Some(D::Brif { dests, .. }) = f.block_insts(latch).last().map(|&i| f.inst_data(i))
        else {
            continue;
        };
        let (back, other) = match (dests[0].block == h, dests[1].block == h) {
            (true, false) => (&dests[0], &dests[1]),
            (false, true) => (&dests[1], &dests[0]),
            _ => continue,
        };
        let live = live.get(&other.block).copied().unwrap_or(0);
        for (index, (&param, &arg)) in params.iter().zip(&back.args).enumerate() {
            if live & (1 << index) != 0 && f.resolve(arg) != param {
                moved |= 1 << index;
            }
        }
    }
    moved
}

/// For each parameter of `h`, the value that every back edge passes, if they
/// all pass the same one.
fn back_edge_values(f: &Function, h: Block, latches: &[Block]) -> Vec<Option<Value>> {
    let mut edges = latches
        .iter()
        .flat_map(|&latch| {
            f.inst_data(*f.block_insts(latch).last().unwrap())
                .branch_dests()
        })
        .filter(|dest| dest.block == h);
    let Some(first) = edges.next() else {
        return Vec::new();
    };
    let mut values: Vec<_> = first.args.iter().map(|&v| Some(f.resolve(v))).collect();
    for edge in edges {
        for (value, &arg) in values.iter_mut().zip(&edge.args) {
            value.take_if(|v| *v != f.resolve(arg));
        }
    }
    values
}

/// Send every back edge of `h` through one new block, and return it. The
/// block takes a parameter for each header parameter that has no value in
/// `passed`, and computes `sums` itself.
fn merge_latches(
    f: &mut Function,
    h: Block,
    latches: &[Block],
    passed: &[Option<Value>],
    sums: &[Inst],
) -> Block {
    let latch = f.create_block();
    let args = f
        .block_params(h)
        .to_vec()
        .into_iter()
        .zip(passed)
        .map(|(param, &value)| {
            value.unwrap_or_else(|| f.append_block_param(latch, f.value_type(param)))
        })
        .collect();
    for &b in latches {
        let back = *f.block_insts(b).last().unwrap();
        for dest in f.inst_data_mut(back).branch_dests_mut() {
            if dest.block == h {
                dest.block = latch;
                let mut merged = passed.iter().map(Option::is_none);
                dest.args.retain(|_| merged.next().unwrap());
            }
        }
    }
    let dest = keel_ir::BlockCall {
        cold: false,
        block: h,
        args,
    };
    let back = f.append_inst(latch, D::Jump { dest });
    for &sum in sums {
        f.move_inst(sum, keel_ir::InsertPoint::Before(back));
    }
    latch
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batched_tail_never_gets_a_new_latch() {
        // Two back edges, one of them a jump: ordinary rotation sends both
        // through a new latch. `loop-batch` only rotates tails with one
        // latch, so nothing reaches this through a pass.
        let source = "func @evens(i64) -> i64 {
        block0(v0: i64):
            v1 = iconst.i64 0
            jump block1(v1, v1)
        block1(v2: i64, v3: i64):
            v4 = icmp.ne v2, v0
            brif v4, block2, block3
        block2:
            v5 = iconst.i64 1
            v6 = iadd v2, v5
            v7 = and v2, v5
            brif v7, block1(v6, v3), block4
        block3:
            return v3
        block4:
            v8 = iadd v3, v2
            jump block1(v6, v8)
        }";
        let module = keel_ir::parse(source).unwrap();
        let original = &module.functions[0];
        let header = original.blocks().nth(1).unwrap();
        let mut tail = original.clone();
        assert!(!rotate_batched_tail(&mut tail, header));
        assert_eq!(tail.to_string(), original.to_string());
        let mut ordinary = original.clone();
        assert!(rotate(
            &mut ordinary,
            header,
            Rotation::Full(VectorTarget::Portable)
        ));
    }
}
