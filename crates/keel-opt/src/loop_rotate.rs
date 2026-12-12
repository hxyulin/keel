//! Bounded guarded rotation. Header tests are copied to the latch; the original
//! entry guard remains, so no body access executes on an empty loop.
use crate::VectorTarget;
use crate::loop_ir::{clone_inst, has_debug, remapped};
use crate::scratch::Scratch;
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{Block, EntityRef, Function, InstData as D, Value};

const MAX_FORWARD_BLOCKS: usize = 12;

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
    let dests = dests.clone();
    if dests[0].block == dests[1].block || dests.iter().any(|dest| dest.block == h) {
        return false;
    }
    let analysis = crate::analysis::get(f);
    let (cfg, dom) = (&analysis.cfg, &analysis.dom);
    let preds = cfg.preds(h);
    // Every external predecessor still goes through the original guard.
    if !matches!(mode, Rotation::BatchedTail) && !(2..=3).contains(&preds.len()) {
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
    // Find the natural loop from its unique backedge. Early returns and the
    // common tail are exits, rather than extra blocks to absorb into the loop.
    let mut backedges = preds.iter().copied().filter(|&b| dom.dominates(h, b));
    let Some(latch) = backedges.next() else {
        return false;
    };
    if latch == h || backedges.next().is_some() {
        return false;
    }
    let Some(&back) = f.block_insts(latch).last() else {
        return false;
    };
    if !matches!(f.inst_data(back), D::Jump { dest } if dest.block == h) {
        return false;
    }
    let mut region = FxHashSet::default();
    let mut work = vec![latch];
    while let Some(b) = work.pop() {
        if b == h || !region.insert(b) {
            continue;
        }
        if region.len() > 4 || !dom.dominates(h, b) || f.block_insts(b).len() > 32 {
            return false;
        }
        work.extend(cfg.preds(b).iter().copied());
    }
    // Either target can enter the body: `while !done()` exits on true.
    let [first, second] = &*dests;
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
    for b in region.iter().copied().chain([h]) {
        let Some(&term) = f.block_insts(b).last() else {
            return false;
        };
        if !matches!(f.inst_data(term), D::Jump { .. } | D::Brif { .. }) {
            return false;
        }
        // Calls and source locations in the loop retain their original graph.
        if f.block_insts(b).iter().any(|&i| {
            f.inst_loc(i).is_some()
                || matches!(f.inst_data(i), D::Call { .. } | D::CallIndirect { .. })
        }) {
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
    // Testing each block's dominance would walk the whole dominator chain.
    let mut dominated = Scratch::filled(f.num_blocks(), false);
    dominated[h.index()] = true;
    for &b in dom.rpo() {
        if let Some(idom) = dom.idom(b) {
            dominated[b.index()] |= dominated[idom.index()];
        }
    }
    for b in f.blocks() {
        // The verifier enforces dominance for reachable uses. Keep scanning
        // unreachable blocks, whose uses can still rule out rotation.
        if b == h || (dom.is_reachable(b) && !dominated[b.index()]) {
            continue;
        }
        let mut uses_header = false;
        for &i in f.block_insts(b) {
            f.inst_data(i).for_each_operand(|v| {
                let value = f.resolve(v);
                if let Some(index) = carried.iter().position(|&candidate| candidate == value) {
                    used |= 1 << index;
                    uses_header = true;
                }
            });
        }
        if uses_header && !region.contains(&b) {
            work.push(b);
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
    let tests = tests.to_vec();
    if body == latch
        && matches!(
            mode,
            Rotation::Balanced(VectorTarget::X86Sse2) | Rotation::Full(VectorTarget::X86Sse2)
        )
        && let Some(cursor) =
            crate::loop_strength_reduce::wide_stream(f, h, body, matches!(mode, Rotation::Full(_)))
    {
        carried.push(cursor);
    }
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
