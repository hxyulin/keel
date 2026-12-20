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

// A dispatch flag tested by many handlers is live through alternatives
// that cannot all run on one trip through the switch. Estimate the length
// of one such path from the most frequently tested header parameter.
// Cap the penalty for all long-lived state together: boosting the flag
// alone can evict a more heavily used pointer from the same loop.
fn dispatch_length_cap(func: &Function, lengths: &[u64]) -> u64 {
    let mut tests = keel_ir::fxhash::FxHashMap::<(Block, Value), u32>::default();
    for block in func.blocks() {
        let Some(&last) = func.block_insts(block).last() else {
            continue;
        };
        if let InstData::Brif { cond, .. } = *func.inst_data(last) {
            let value = func.resolve(cond);
            if let ValueDef::Param(header, _) = func.value_def(value) {
                *tests.entry((header, value)).or_default() += 1;
            }
        }
    }
    let mut paths = 1;
    for ((header, _), count) in tests {
        if count > paths && crate::dispatch_tail::large_switch(func, header).is_some() {
            paths = count;
        }
    }
    let divisor = u64::from(paths.isqrt());
    if divisor == 1 {
        return u64::MAX;
    }
    let longest = lengths.iter().copied().max().unwrap_or(1);
    (longest.isqrt() / divisor).max(1)
}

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
                    let cap = if selection.dispatch_spill_optimizations {
                        dispatch_length_cap(func, &lengths)
                    } else {
                        u64::MAX
                    };
                    for length in &mut lengths {
                        *length = length.isqrt().min(cap);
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
    } else if selection.group_spill_homes && spills.len() >= MIN_SPILL_COPIES {
        group_spill_homes(func, &mut spills, &mut locs, weights)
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

// Skip the extra edge scan on light spills and the group search on sparse copies.
const MIN_SPILL_COPIES: usize = 8;

/// Give spilled block arguments and parameters a common home when their
/// lifetimes do not intersect. Merge the busiest edges first. A group can
/// include values on both sides of a loop, so check *all* members before
/// joining two groups, including endpoints and holes.
fn group_spill_homes(
    func: &Function,
    spills: &mut [&Interval],
    locs: &mut [Vec<Option<Loc>>; 2],
    weights: &[u32],
) -> u32 {
    spills.sort_unstable_by_key(|iv| (iv.start(), iv.value, iv.half));
    let mut owner = vec![usize::MAX; func.num_values()];
    for (i, iv) in spills.iter().enumerate() {
        if iv.half == 0 && matches!(func.value_type(iv.value), Type::I32 | Type::I64 | Type::Ptr) {
            owner[iv.value.index()] = i;
        }
    }
    let mut copies = Vec::new();
    for block in func.blocks() {
        let Some(&end) = func.block_insts(block).last() else {
            continue;
        };
        for edge in func.inst_data(end).branch_dests() {
            let weight = weights[block.index()].min(weights[edge.block.index()]);
            for (&param, &arg) in func.block_params(edge.block).iter().zip(&edge.args) {
                let a = owner[param.index()];
                let b = owner[func.resolve(arg).index()];
                if a != b && a != usize::MAX && b != usize::MAX {
                    copies.push((std::cmp::Reverse(weight), a.min(b), a.max(b)));
                }
            }
        }
    }
    if copies.len() < MIN_SPILL_COPIES {
        return assign_spill_slots(spills, locs);
    }
    copies.sort_unstable();
    let mut members: Vec<Vec<usize>> = (0..spills.len()).map(|i| vec![i]).collect();
    // Bound interference checks even for a long sequence of merges.
    let mut budget = 1_048_576usize;
    'pairs: for (_, a, b) in copies {
        let a = owner[spills[a].value.index()];
        let b = owner[spills[b].value.index()];
        if a == b {
            continue;
        }
        let (a, b) = (a.min(b), a.max(b));
        for &i in &members[a] {
            for &j in &members[b] {
                let (left, right) = (spills[i], spills[j]);
                let cost = left.ranges.len() + right.ranges.len();
                if cost > budget {
                    break 'pairs;
                }
                budget -= cost;
                if left.intersects(right) {
                    continue 'pairs;
                }
            }
        }
        for i in std::mem::take(&mut members[b]) {
            owner[spills[i].value.index()] = a;
            members[a].push(i);
        }
    }

    // The lowest index starts first. Reserve the slot through the last
    // member's end. Keep the ordinary width pools for ungrouped spills.
    let mut count = 0;
    for units in [1, 2, 4, 8] {
        let mut slots = SpillSlots::default();
        for group in &members {
            let Some(&first) = group.first() else {
                continue;
            };
            let iv = spills[first];
            if iv.spill_units != units {
                continue;
            }
            let end = group.iter().map(|&i| spills[i].end()).max().unwrap();
            let slot = count + units * slots.assign(iv.start(), end);
            for &i in group {
                let iv = spills[i];
                locs[iv.half][iv.value.index()] = Some(Loc::Stack(slot));
            }
        }
        count += units * slots.count;
    }
    count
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
    fn only_repeated_tests_of_dispatch_parameters_cap_the_penalty() {
        let cases = (0..64)
            .map(|i| format!("{i}: check{}", i % 4))
            .collect::<Vec<_>>()
            .join(", ");
        let mut source = format!(
            "func @dispatch(i32, i32) -> i32 {{
entry(v0: i32, v1: i32):
    jump header(v1)
header(v2: i32):
    switch v0, done, [{cases}]
done:
    return v2
"
        );
        for i in 0..4 {
            source.push_str(&format!("check{i}:\n    brif v2, done, header(v2)\n"));
        }
        source.push('}');
        let cap = |src: &str| {
            let module = keel_ir::parse(src).unwrap();
            keel_ir::verify_module(&module).unwrap();
            dispatch_length_cap(&module.functions[0], &[16, 4096, 64])
        };
        assert_eq!(cap(&source), 32);
        assert_eq!(cap(&source.replace("brif v2", "brif v1")), u64::MAX);
        assert_eq!(cap(&source.replace(&cases, "0: check0")), u64::MAX);
    }

    #[test]
    fn grouped_spills_check_all_members_and_prefer_the_hotter_edge() {
        let module = keel_ir::parse(
            "func @f(i64, i64, i64, i64, i128) {
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i128):
    jump block1(v0, v1, v2, v3)
block1(v5: i64, v6: i64, v7: i64, v8: i64):
    jump block2(v5, v6, v7, v8)
block2(v9: i64, v10: i64, v11: i64, v12: i64):
    return
}",
        )
        .unwrap();
        let f = &module.functions[0];
        let mut intervals = Vec::new();
        for i in 0..13 {
            let v = Value::new(i);
            let ranges: &[(u32, u32)] = match i {
                0 => &[(0, 1), (9, 12)],
                1..=3 => &[(0, 1)],
                4 => &[(0, 12)],
                5..=8 => &[(2, 6)],
                _ => &[(7, 9)],
            };
            push_intervals(
                &mut intervals,
                v,
                f.value_type(v),
                Ranges::from(ranges),
                false,
                0,
                0,
            );
        }
        for (weights, first) in [([8, 8, 1], true), ([1, 8, 8], false)] {
            let mut spills = intervals.iter().rev().collect::<Vec<_>>();
            let mut locs = [vec![None; 13], vec![None; 13]];
            group_spill_homes(f, &mut spills, &mut locs, &weights);
            let low = &locs[0];
            // v5 fits in v0's hole. Only one edge can coalesce because
            // v9 overlaps v0 at point 9.
            assert_eq!(low[0] == low[5], first);
            assert_eq!(low[5] == low[9], !first);
            assert_ne!(low[0], low[9]);
            for i in 1..4 {
                assert_eq!(low[i], low[i + 5]);
                assert_eq!(low[i], low[i + 9]);
            }
            // Both halves stay live and separate throughout both transfers.
            for (i, iv) in spills.iter().enumerate() {
                let home = locs[iv.half][iv.value.index()].unwrap();
                for other in &spills[..i] {
                    if iv.intersects(other) {
                        assert_ne!(Some(home), locs[other.half][other.value.index()]);
                    }
                }
            }
        }
    }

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
