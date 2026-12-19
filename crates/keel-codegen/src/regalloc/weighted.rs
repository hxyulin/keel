//! Full's spill priority: operand traffic per live program point, with each
//! use and definition weighted by its block's loop depth (x8 per loop, capped
//! at 4096). The scan keeps the denser of two values in a register.
use super::*;
use keel_ir::dominators::DominatorTree;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum LengthPenalty {
    #[default]
    Linear,
    SquareRoot,
}

#[derive(Default)]
pub(super) struct ScanOptions {
    pub compact_homes: bool,
    pub callee_first: bool,
    pub length_penalty: LengthPenalty,
    /// Move pass-through block parameters into a partner's spill home.
    pub pass_through_homes: bool,
}

pub(super) fn block_weights(func: &Function, cfg: &ControlFlowGraph, order: &[Block]) -> Vec<u32> {
    let mut weights = vec![1u32; func.num_blocks()];
    let mut positions = vec![usize::MAX; func.num_blocks()];
    for (i, &b) in order.iter().enumerate() {
        positions[b.index()] = i;
    }
    if !order.iter().any(|&b| {
        cfg.succs(b)
            .iter()
            .any(|s| positions[s.index()] <= positions[b.index()])
    }) {
        return weights;
    }
    let dom = DominatorTree::compute(func, cfg);
    let mut members = vec![0usize; func.num_blocks()];
    let mut touched = Vec::new();
    let mut stack = Vec::new();
    // Union all latches for a header before adding its nesting weight. A loop
    // with two continue edges is still one loop, not two nested loops.
    for &header in order {
        let stamp = header.index() + 1;
        members[header.index()] = stamp;
        touched.clear();
        touched.push(header);
        for &latch in cfg.preds(header) {
            if latch != header
                && positions[latch.index()] >= positions[header.index()]
                && dom.dominates(header, latch)
            {
                members[latch.index()] = stamp;
                touched.push(latch);
                stack.push(latch);
            }
        }
        let self_edge = cfg.succs(header).contains(&header);
        if stack.is_empty() && !self_edge {
            continue;
        }
        while let Some(block) = stack.pop() {
            for &pred in cfg.preds(block) {
                if dom.is_reachable(pred) && members[pred.index()] != stamp {
                    members[pred.index()] = stamp;
                    touched.push(pred);
                    stack.push(pred);
                }
            }
        }
        for &block in &touched {
            let w = &mut weights[block.index()];
            *w = (*w * 8).min(4096);
        }
    }
    weights
}

pub(super) fn allocate<'a>(
    input: &AllocationInput<'_>,
    order: Vec<Block>,
    intervals: &'a [Interval],
    weights: &[u32],
    options: ScanOptions,
) -> (Allocation, Vec<&'a Interval>) {
    allocate_with_costs(
        input,
        order,
        intervals,
        weights,
        options,
        &SpillCosts::default(),
    )
}

// Only the caller-save search repeats a scan with the same ranges, operands,
// weights and length penalty. Keep its lazy scores local to that search.
pub(super) type SpillCosts = std::cell::OnceCell<(Vec<u64>, Vec<u64>)>;

pub(super) fn allocate_with_costs<'a>(
    input: &AllocationInput<'_>,
    order: Vec<Block>,
    intervals: &'a [Interval],
    weights: &[u32],
    options: ScanOptions,
    costs: &SpillCosts,
) -> (Allocation, Vec<&'a Interval>) {
    let (func, pools, selection) = (input.func, input.pools, input.selection);
    let mut locs = [vec![None; func.num_values()], vec![None; func.num_values()]];
    // Reuse layout loop weights. Build operand costs only when the scan
    // must choose between spilling two values.
    let mut spills = linear_scan_with_preferences(
        intervals,
        pools,
        &mut locs,
        &selection.hints,
        |a, b| {
            let (costs, lengths) = costs.get_or_init(|| {
                let (costs, mut lengths) =
                    spill_costs_with_weights(func, selection, &order, intervals, weights);
                if options.length_penalty == LengthPenalty::SquareRoot {
                    for length in &mut lengths {
                        *length = length.isqrt();
                    }
                }
                (costs, lengths)
            });
            // Products can exceed u64 for very large functions. Keep comparisons
            // exact and deterministic without floating point or truncating ratios.
            let score_a = u128::from(costs[a.value.index()]) * u128::from(lengths[b.value.index()]);
            let score_b = u128::from(costs[b.value.index()]) * u128::from(lengths[a.value.index()]);
            score_a.cmp(&score_b).then_with(|| b.end().cmp(&a.end()))
        },
        options.callee_first,
    );
    if selection.dispatch_spill_optimizations && !spills.is_empty() {
        recover_dispatch_spills(func, pools, intervals, &mut locs, &mut spills);
    }
    let slots = if options.compact_homes {
        assign_compact_spill_slots(func, &mut spills, &mut locs, &selection.hints)
    } else {
        assign_spill_slots(&mut spills, &mut locs)
    };
    if options.pass_through_homes && !spills.is_empty() {
        pass_through_homes(
            func, selection, &order, intervals, &spills, weights, &mut locs,
        );
    }
    (baseline_allocation(order, locs, slots, pools), spills)
}

/// Eviction releases a register over the victim's entire lifetime, including
/// points the scan already passed. Retry earlier spills against the final
/// assignments before choosing stack homes. Only x86 dispatch requests this.
fn recover_dispatch_spills(
    func: &Function,
    pools: &Pools<'_>,
    intervals: &[Interval],
    locs: &mut [Vec<Option<Loc>>; 2],
    spills: &mut Vec<&Interval>,
) {
    fn mask(pool: &[u8]) -> u16 {
        pool.iter()
            .fold(0, |bits, &r| bits | 1u16.checked_shl(r.into()).unwrap_or(0))
    }
    fn mark(occupied: &mut [u16], iv: &Interval, bit: u16) {
        for &(from, to) in &*iv.ranges {
            for point in &mut occupied[from as usize..=to as usize] {
                *point |= bit;
            }
        }
    }

    let last = intervals.iter().map(Interval::end).max().unwrap_or(0);
    let mut occupied = vec![0; last as usize + 1];
    let mut used = 0;
    for iv in intervals {
        if let Some(Loc::Reg(r @ 0..16)) = locs[iv.half][iv.value.index()] {
            used |= 1 << r;
            mark(&mut occupied, iv, 1 << r);
        }
    }
    // Never add a prologue save. An interval crossing a call may also
    // use a caller register preserved by every call it crosses.
    let saved = used & mask(pools.callee_saved);
    let callers = mask(pools.caller_saved);
    // Assigned ranges for each GPR are disjoint. Bound the cost of probing
    // overlapping spills by the same number of register-points.
    let mut budget = occupied.len() * 16;
    spills.retain(|iv| {
        if budget == 0 || !matches!(func.value_type(iv.value), Type::I32 | Type::I64 | Type::Ptr) {
            return true;
        }
        let preserved = if iv.crosses_call {
            iv.preserved_gprs as u16
        } else {
            u16::MAX
        };
        let mut free = (saved | (callers & preserved)) & !iv.forbidden_gprs;
        for &(from, to) in &*iv.ranges {
            for &busy in &occupied[from as usize..=to as usize] {
                free &= !busy;
                budget -= 1;
                if free == 0 || budget == 0 {
                    return true;
                }
            }
        }
        let Some(&r) = pools
            .caller_saved
            .iter()
            .chain(pools.callee_saved)
            .find(|&&r| r < 16 && free & (1 << r) != 0)
        else {
            return true;
        };
        locs[0][iv.value.index()] = Some(Loc::Reg(r));
        mark(&mut occupied, iv, 1 << r);
        false
    });
}

/// Rounds for a chain of pass-through parameters to follow one another.
const ROUNDS: usize = 4;

/// Weighted cost of one edge transfer: a register move, a load or store,
/// or a load and store through a scratch register.
fn transfer_cost(dst: Loc, src: Loc) -> u64 {
    match (dst, src) {
        _ if dst == src => 0,
        (Loc::Stack(_), Loc::Stack(_)) => 3,
        (Loc::Stack(_), _) | (_, Loc::Stack(_)) => 2,
        _ => 1,
    }
}

/// A block parameter in a register whose only uses are block-call
/// arguments only carries a value between edges. When its incoming
/// arguments or the parameters it feeds are spilled, keeping it in a
/// register costs a load on the way in and a store on the way out. Give it
/// a partner's spill home instead when no owner of that home is live at
/// the same time and loop-weighted copy cost falls on one side and holds
/// or falls on the other. For an unconditional jump in an x86 dispatch,
/// price both copies together if one input can stay in its home.
fn pass_through_homes(
    func: &Function,
    selection: &crate::select::Selection,
    order: &[Block],
    intervals: &[Interval],
    spills: &[&Interval],
    weights: &[u32],
    locs: &mut [Vec<Option<Loc>>; 2],
) {
    let n = func.num_values();
    // Block-call edges as (weight, parameter, argument). Only terminators
    // branch, so the scan stays off ordinary instructions.
    let mut edges = Vec::new();
    let mut invoke_edges = Vec::new();
    for &block in order {
        let Some(&last) = func.block_insts(block).last() else {
            continue;
        };
        let data = func.inst_data(last);
        let weight = u64::from(weights[block.index()]);
        for dest in data.branch_dests() {
            let edge = weight.min(u64::from(weights[dest.block.index()]));
            for (&param, &arg) in func.block_params(dest.block).iter().zip(&dest.args) {
                let arg = func.resolve(arg);
                if matches!(data, InstData::Invoke { .. }) {
                    invoke_edges.push((param, arg));
                }
                edges.push((edge, param, arg));
            }
        }
    }
    // Candidates: parameters in registers with a spilled partner.
    let spilled = |v: Value| matches!(locs[0][v.index()], Some(Loc::Stack(_)));
    let in_register = |v: Value| matches!(locs[0][v.index()], Some(Loc::Reg(_) | Loc::FReg(_)));
    let is_param = |v: Value| matches!(func.value_def(v), keel_ir::ValueDef::Param(..));
    let mut candidate = vec![false; n];
    let mut any = false;
    for &(_, param, arg) in &edges {
        if in_register(param) && spilled(arg) {
            candidate[param.index()] = true;
            any = true;
        }
        if in_register(arg) && spilled(param) && is_param(arg) {
            candidate[arg.index()] = true;
            any = true;
        }
    }
    if !any {
        return;
    }
    // A parameter next to a candidate can follow it into memory.
    for _ in 1..ROUNDS {
        let mut grown = false;
        for &(_, param, arg) in &edges {
            for (a, b) in [(param, arg), (arg, param)] {
                if candidate[b.index()] && !candidate[a.index()] && in_register(a) && is_param(a) {
                    candidate[a.index()] = true;
                    grown = true;
                }
            }
        }
        if !grown {
            break;
        }
    }
    for (param, arg) in invoke_edges {
        candidate[param.index()] = false;
        candidate[arg.index()] = false;
    }
    // A candidate used only as block arguments carries a value between edges.
    let mut uses = vec![0u32; n];
    for &block in order {
        for &inst in func.block_insts(block) {
            selection.for_each_operand(func, inst, |v| {
                if candidate[v.index()] {
                    uses[v.index()] += 1;
                }
            });
        }
    }
    for &(_, _, arg) in &edges {
        // Wrapping keeps a selection that drops an argument operand from
        // qualifying: its count no longer reaches zero.
        if candidate[arg.index()] {
            uses[arg.index()] = uses[arg.index()].wrapping_sub(1);
        }
    }
    // (edge weight, partner), sorted by candidate: incoming arguments per
    // parameter and the parameters each candidate feeds.
    let mut incoming: Vec<(Value, u64, Value)> = Vec::new();
    let mut outgoing: Vec<(Value, u64, Value)> = Vec::new();
    for &(weight, param, arg) in &edges {
        if candidate[param.index()] {
            incoming.push((param, weight, arg));
        }
        if candidate[arg.index()] {
            outgoing.push((arg, weight, param));
        }
    }
    incoming.sort_unstable_by_key(|e| e.0);
    outgoing.sort_unstable_by_key(|e| e.0);
    let slice = |list: &'_ [(Value, u64, Value)], v: Value| {
        let start = list.partition_point(|e| e.0 < v);
        let end = list.partition_point(|e| e.0 <= v);
        list[start..end]
            .iter()
            .map(|&(_, w, partner)| (w, partner))
            .collect::<Vec<_>>()
    };
    let mut by_value = vec![usize::MAX; n];
    for (i, iv) in intervals.iter().enumerate() {
        if iv.half == 0 {
            by_value[iv.value.index()] = i;
        }
    }
    // Every interval that owns each spill home.
    let mut owners: std::collections::HashMap<u32, Vec<&Interval>> = Default::default();
    for &iv in spills {
        if let Some(Loc::Stack(slot)) = locs[iv.half][iv.value.index()] {
            owners.entry(slot).or_default().push(iv);
        }
    }
    // Weighted transfer cost into the parameter and out of it, kept apart:
    // loop depth cannot tell a hot edge from a cold one at the same depth, so
    // a new home must not make either side more expensive.
    let cost = |locs: &[Vec<Option<Loc>>; 2],
                into_edges: &[(u64, Value)],
                out_edges: &[(u64, Value)],
                home: Loc|
     -> Option<(u64, u64)> {
        let mut into = 0;
        for &(weight, arg) in into_edges {
            into += weight * transfer_cost(home, locs[0][arg.index()]?);
        }
        let mut out = 0;
        for &(weight, param) in out_edges {
            out += weight * transfer_cost(locs[0][param.index()]?, home);
        }
        Some((into, out))
    };
    // A chain of pass-through blocks moves one link per round.
    for _ in 0..ROUNDS {
        let mut changed = false;
        for &block in order {
            let jumps = selection.dispatch_spill_optimizations
                && func
                    .block_insts(block)
                    .last()
                    .is_some_and(|&inst| matches!(func.inst_data(inst), InstData::Jump { .. }));
            for &param in func.block_params(block) {
                let p = param.index();
                let Some(current @ (Loc::Reg(_) | Loc::FReg(_))) = locs[0][p] else {
                    continue;
                };
                if !candidate[p]
                    || uses[p] != 0
                    || func.value_type(param) == Type::I128
                    || by_value[p] == usize::MAX
                {
                    continue;
                }
                let into_edges = slice(&incoming, param);
                let out_edges = slice(&outgoing, param);
                if into_edges.is_empty() {
                    continue;
                }
                let interval = &intervals[by_value[p]];
                let Some(before) = cost(locs, &into_edges, &out_edges, current) else {
                    continue;
                };
                let forward = jumps && out_edges.len() == 1;
                let mut best = None;
                for &(_, partner) in into_edges.iter().chain(&out_edges) {
                    let Some(home @ Loc::Stack(slot)) = locs[0][partner.index()] else {
                        continue;
                    };
                    if best.is_some_and(|(_, h, _)| h == home) {
                        continue;
                    }
                    let same_width = by_value[partner.index()] != usize::MAX
                        && intervals[by_value[partner.index()]].spill_units == interval.spill_units;
                    if !same_width
                        || owners
                            .get(&slot)
                            .is_some_and(|o| o.iter().any(|owner| owner.intersects(interval)))
                    {
                        continue;
                    }
                    let Some(after) = cost(locs, &into_edges, &out_edges, home) else {
                        continue;
                    };
                    if forward
                        && after.1 == 0
                        && into_edges
                            .iter()
                            .any(|&(_, arg)| locs[0][arg.index()] == Some(home))
                    {
                        // Every entry pays the outgoing copy. With the join in
                        // the destination's home, each entry copies there
                        // directly and entries already in that home do no work.
                        best = Some((after.0, home, slot));
                        break;
                    }
                    let total = after.0 + after.1;
                    if after.0 <= before.0
                        && after.1 <= before.1
                        && total < before.0 + before.1
                        && best.is_none_or(|(c, _, _)| total < c)
                    {
                        best = Some((total, home, slot));
                    }
                }
                if let Some((_, home, slot)) = best {
                    locs[0][p] = Some(home);
                    owners.entry(slot).or_default().push(interval);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
}

#[cfg(test)]
pub(super) fn spill_costs(
    func: &Function,
    selection: &crate::select::Selection,
    cfg: &ControlFlowGraph,
    order: &[Block],
    intervals: &[Interval],
) -> (Vec<u64>, Vec<u64>) {
    let weights = block_weights(func, cfg, order);
    spill_costs_with_weights(func, selection, order, intervals, &weights)
}

pub(super) fn spill_costs_with_weights(
    func: &Function,
    selection: &crate::select::Selection,
    order: &[Block],
    intervals: &[Interval],
    weights: &[u32],
) -> (Vec<u64>, Vec<u64>) {
    let mut costs = vec![0u64; func.num_values()];
    for &block in order {
        let weight = u64::from(weights[block.index()]);
        for &param in func.block_params(block) {
            costs[param.index()] += weight;
        }
        for &inst in func.block_insts(block) {
            if selection.covered(inst) {
                continue;
            }
            selection.for_each_operand(func, inst, |v| costs[v.index()] += weight);
            for &v in func.inst_results(inst) {
                costs[v.index()] += weight;
            }
        }
    }
    let mut lengths = vec![1u64; func.num_values()];
    for iv in intervals {
        lengths[iv.value.index()] = iv.ranges.iter().map(|&(a, b)| u64::from(b - a) + 1).sum();
    }
    (costs, lengths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_respects_holes_both_halves_and_call_clobbers() {
        let module = keel_ir::parse(
            "func @f(i128, i64, i64, i64, i64, i64) {
block0(v0: i128, v1: i64, v2: i64, v3: i64, v4: i64, v5: i64):
    return
}",
        )
        .unwrap();
        let f = &module.functions[0];
        let pools = Pools {
            caller_saved: &[0, 1],
            callee_saved: &[3],
            float_caller_saved: &[],
            float_callee_saved: &[],
        };
        let mut iv = Vec::new();
        let mut add = |i, ranges: &[(u32, u32)], call, preserved, forbidden| {
            let v = Value::new(i);
            push_intervals(
                &mut iv,
                v,
                f.value_type(v),
                Ranges::from(ranges),
                call,
                preserved,
                forbidden,
            );
        };
        add(0, &[(0, 2), (8, 10)], false, 0, 0);
        add(1, &[(2, 3)], false, 0, 0); // Both halves own point 2.
        add(2, &[(3, 6)], false, 0, 1); // Only r1 is free and legal.
        add(3, &[(4, 5)], true, 2, 0); // r1 now holds v2.
        add(4, &[(5, 7)], true, 1, 0); // The call preserves r0.
        add(5, &[(7, 7)], true, 0, 0); // Do not start saving r3.
        let mut locs = [vec![None; 6], vec![None; 6]];
        locs[0][0] = Some(Loc::Reg(0));
        locs[1][0] = Some(Loc::Reg(1));
        let mut spills = iv[2..].iter().collect();
        recover_dispatch_spills(f, &pools, &iv, &mut locs, &mut spills);
        assert_eq!(locs[0][2], Some(Loc::Reg(1)));
        assert_eq!(locs[0][4], Some(Loc::Reg(0)));
        assert_eq!(
            spills.iter().map(|iv| iv.value.index()).collect::<Vec<_>>(),
            [1, 3, 5]
        );
    }

    #[test]
    fn nesting_multiple_latches_and_unreachable_cycles() {
        let module = keel_ir::parse(
            "func @loops(i8) -> i64 {
block0(v0: i8):
    jump block1
block1:
    brif v0, block2, block6
block2:
    brif v0, block3, block4
block3:
    brif v0, block3, block5
block4:
    jump block1
block5:
    jump block1
block6:
    v1 = iconst.i64 0
    return v1
block7:
    jump block7
}",
        )
        .unwrap();
        let f = &module.functions[0];
        let cfg = ControlFlowGraph::compute(f);
        let weights = block_weights(f, &cfg, &cfg.reverse_postorder(f));
        assert_eq!(weights, [1, 8, 8, 64, 8, 8, 1, 1]);
    }
}
