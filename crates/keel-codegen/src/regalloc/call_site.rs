//! Price explicit caller saves against whole-value spilling.
//! AArch64 can also offer its argument bank, with scratch-sequence clobbers
//! and stack staging for operands consumed after ABI register setup.
use super::*;
use keel_ir::Inst;

struct Clobber {
    inst: Inst,
    point: u32,
    split: bool,
    scratch: bool,
    is_call: bool,
    preserved: u64,
}

fn scan(
    input: &AllocationInput<'_>,
    tier: AllocationTier,
    order: &[Block],
    weights: &[u32],
    intervals: &[Interval],
    callee_first: bool,
    costs: &weighted::SpillCosts,
) -> Allocation {
    weighted::allocate_with_costs(
        input,
        order.to_vec(),
        intervals,
        weights,
        weighted::ScanOptions {
            callee_first,
            compact_homes: tier == AllocationTier::Compact,
            length_penalty: if tier == AllocationTier::Compact
                && input.selection.compact_spill_repair
                && input.selection.large_dispatch_allocation
            {
                weighted::LengthPenalty::SquareRoot
            } else {
                weighted::LengthPenalty::Linear
            },
            pass_through_homes: tier == AllocationTier::Bounded,
        },
        costs,
    )
    .0
}

// Count memory transfers, including actual sparse overrides and edge copies.
// A loop weight is an estimate, not an execution-count or trip-count proof.
fn cost(input: &AllocationInput<'_>, allocation: &Allocation, weights: &[u32]) -> (u64, u64) {
    let frame =
        2 * (allocation.callee_saved_used.len() + allocation.float_callee_saved_used.len()) as u64;
    let mut result = (frame, frame);
    let memory = |loc| u64::from(matches!(loc, Loc::Stack(_)));
    let f = input.func;
    for &block in &allocation.order {
        let mut count = 0;
        for &inst in f.block_insts(block) {
            let index = allocation.edits.instruction_index(inst);
            input.for_each_operand(inst, |op| {
                count += allocation
                    .operand_loc(index, op.part, op.kind)
                    .map_or(0, memory);
            });
            if let Some(index) = index {
                let edit = allocation.edits.instruction(index);
                for &(dst, src) in edit.before.iter().chain(&edit.after) {
                    if dst != src {
                        count += memory(dst) + memory(src);
                    }
                }
            }
            let invoke = matches!(f.inst_data(inst), InstData::Invoke { .. });
            for (edge, dest) in f.inst_data(inst).branch_dests().iter().enumerate() {
                for (&param, &arg) in f.block_params(dest.block).iter().zip(&dest.args) {
                    for high in [false, true] {
                        if high && f.value_type(param) != Type::I128 {
                            continue;
                        }
                        let part = |value| ValuePart { value, high };
                        let src = allocation.edge_arg_loc(f, inst, index, part(f.resolve(arg)));
                        // Selected operands include edge arguments. Replace
                        // that read estimate with the actual parallel copy.
                        // An invoke's edge arguments are not operands.
                        if !invoke {
                            count = count.saturating_sub(src.map_or(0, memory));
                        }
                        let (Some(dst), Some(src)) =
                            (allocation.param_loc(dest.block, part(param)), src)
                        else {
                            continue;
                        };
                        if dst != src {
                            count += memory(dst) + memory(src);
                        }
                    }
                }
                for &(dst, src) in allocation.edits.edge(inst, edge) {
                    if dst != src {
                        count += memory(dst) + memory(src);
                    }
                }
            }
        }
        result.0 += count;
        result.1 += count * u64::from(weights[block.index()]);
    }
    result
}

pub(crate) fn allocate(
    input: &AllocationInput<'_>,
    tier: AllocationTier,
    bank: bool,
) -> Option<Allocation> {
    let f = input.func;
    // Loop weights count every handler of an interpreter alike. Saves around
    // calls in rare handlers would look cheap next to the spills of state that
    // the common ones use. The base tier has its own policy for dispatch.
    let dispatch =
        !bank && tier == AllocationTier::Bounded && input.selection.large_dispatch_allocation;
    if dispatch
        || input.pools.caller_saved.is_empty()
        || f.attrs.optnone
        || f.attrs.naked
        || f.attrs.interrupt
        || !input.may_repair_registers()
        || (!bank
            && !f.layout_insts().any(|(_, i)| {
                matches!(f.inst_data(i), InstData::Call { .. })
                    || (tier != AllocationTier::Compact
                        && matches!(f.inst_data(i), InstData::CallIndirect { .. }))
            }))
    {
        return None;
    }
    let cfg = ControlFlowGraph::compute(f);
    let (order, weights) = allocation_order(f, &cfg, AllocationTier::Full);
    let mut calls = Vec::new();
    let mut slot = 0;
    let mut headers = vec![0; f.num_blocks()];
    // Most functions never touch a register pair. The value table also
    // includes dead definitions, so a hit still needs the operand check.
    let has_pairs = bank && f.value_types().any(|ty| ty == Type::I128);
    let mut banned = vec![false; if bank { f.num_values() } else { 0 }];
    for &block in &order {
        headers[block.index()] = 2 * slot + 1;
        slot += 1;
        for &inst in f.block_insts(block) {
            let point = 2 * slot;
            slot += 1;
            let data = f.inst_data(inst);
            if input.selection.covered(inst) {
                continue;
            }
            let mut wide = false;
            if has_pairs {
                input.for_each_operand(inst, |op| wide |= op.ty == Type::I128);
            }
            let scratch = bank
                && (wide
                    || (!input.selection.inline_atomics
                        && matches!(
                            data,
                            InstData::AtomicLoad { .. }
                                | InstData::AtomicStore { .. }
                                | InstData::AtomicRmw { .. }
                                | InstData::AtomicCas { .. }
                        )));
            let is_call = (input.is_call)(data);
            if !is_call
                && !scratch
                && !(bank
                    && matches!(
                        data,
                        InstData::ReturnCall { .. } | InstData::ReturnCallIndirect { .. }
                    ))
            {
                continue;
            }
            if scratch {
                for &value in f.inst_results(inst) {
                    banned[value.index()] = true;
                }
            }
            // An unwind edge has no place to restore a register, so nothing is
            // saved around an invoke.
            let split = match data {
                InstData::Call { func, .. } => {
                    !f.callee(*func).attrs.noreturn && !f.callee(*func).sig.returns_twice
                }
                InstData::CallIndirect { sig, .. } => !f.signature(*sig).returns_twice,
                _ => scratch,
            };
            let preserved = if scratch && !is_call {
                !0xff
            } else {
                input
                    .selection
                    .preserved_call_gprs
                    .get(&inst)
                    .copied()
                    .unwrap_or(0)
            };
            calls.push(Clobber {
                inst,
                point,
                split,
                scratch,
                is_call,
                preserved: preserved & if bank { !0xff } else { u64::MAX },
            });
        }
    }
    if calls.is_empty() {
        return None;
    }
    let mut intervals = input.intervals(&cfg, &order);
    if bank {
        let opaque: Vec<_> = calls
            .iter()
            .filter(|c| c.scratch)
            .map(|c| c.point)
            .collect();
        for iv in &mut intervals {
            if iv.float {
                continue;
            }
            let crosses_scratch = iv.ranges.iter().any(|&(from, to)| {
                let first = opaque.partition_point(|&point| point <= from);
                opaque.get(first).is_some_and(|&point| point < to)
            });
            iv.crosses_call |=
                crosses_scratch || banned[iv.value.index()] || f.value_type(iv.value) == Type::I128;
        }
    }
    constrain(&mut intervals, &calls, input, false, bank, &banned);
    let costs = weighted::SpillCosts::default();
    let mut baseline = scan(input, tier, &order, &weights, &intervals, false, &costs);
    if bank {
        protect(
            input,
            &mut baseline,
            &intervals,
            &calls,
            &headers,
            false,
            bank,
        );
    }
    let mut reserved: Vec<_> = calls
        .iter()
        .filter(|c| c.scratch)
        .map(|c| f.inst_block(c.inst))
        .collect();
    reserved.sort_unstable();
    reserved.dedup();
    let repair = tier == AllocationTier::Bounded
        || tier == AllocationTier::Compact && input.selection.compact_spill_repair;
    if repair && baseline.spill_slots != 0 {
        if tier == AllocationTier::Bounded {
            loop_cache::repair(input, &mut baseline, &intervals, &cfg, &weights, &reserved);
        }
        baseline = region::repair_free_with_reserved(input, baseline, &intervals, &reserved);
    }
    if baseline.spill_slots == 0 || !calls.iter().any(|call| call.split) {
        return Some(baseline);
    }
    let before = cost(input, &baseline, &weights);
    constrain(&mut intervals, &calls, input, true, bank, &banned);
    offer_float_registers(input, &mut intervals, &calls, &order, &weights, &costs);
    let mut allocation = scan(input, tier, &order, &weights, &intervals, true, &costs);
    drop(costs);
    protect(
        input,
        &mut allocation,
        &intervals,
        &calls,
        &headers,
        true,
        bank,
    );
    if repair && allocation.spill_slots != 0 {
        if tier == AllocationTier::Bounded {
            loop_cache::repair(
                input,
                &mut allocation,
                &intervals,
                &cfg,
                &weights,
                &reserved,
            );
        }
        allocation = region::repair_free_with_reserved(input, allocation, &intervals, &reserved);
    }
    let after = cost(input, &allocation, &weights);
    let accept = after.0 < before.0 && after.1 < before.1;
    Some(if accept { allocation } else { baseline })
}

fn constrain(
    intervals: &mut [Interval],
    calls: &[Clobber],
    input: &AllocationInput<'_>,
    split: bool,
    bank: bool,
    banned: &[bool],
) {
    // GPRs with identical clobbers have the same blockers. Refine a whole
    // group at once, avoiding one allocation and one call walk per register.
    let mut pending = input.pools.caller_saved.iter().fold(0u64, |bits, &r| {
        bits | 1u64.checked_shl(r.into()).unwrap_or(0)
    });
    let mut blockers = Vec::new();
    while pending != 0 {
        let representative = pending.isolate_lowest_one();
        let mut group = pending;
        let mut points = Vec::new();
        for call in calls {
            if split && call.split {
                continue;
            }
            if call.preserved & representative == 0 {
                group &= !call.preserved;
                points.push(call.point);
            } else {
                group &= call.preserved;
            }
        }
        pending &= !group;
        blockers.push((group, points));
    }
    for iv in intervals {
        if iv.float || !iv.crosses_call {
            continue;
        }
        iv.preserved_gprs = 0;
        for (bit, points) in &blockers {
            let blocked = iv.ranges.iter().any(|&(from, to)| {
                let first = points.partition_point(|&point| point <= from);
                points.get(first).is_some_and(|&point| point < to)
            });
            if !blocked {
                iv.preserved_gprs |= bit;
            }
        }
        if bank && (banned[iv.value.index()] || input.func.value_type(iv.value) == Type::I128) {
            iv.preserved_gprs &= !0xff;
        }
    }
}

/// Without callee-saved FP registers, a scalar live across a call has no
/// register unless the call saves one. Offer caller-saved registers to those
/// with more operand traffic than the saves and restores would add.
fn offer_float_registers(
    input: &AllocationInput<'_>,
    intervals: &mut [Interval],
    calls: &[Clobber],
    order: &[Block],
    weights: &[u32],
    scores: &weighted::SpillCosts,
) {
    let eligible = |iv: &Interval| iv.float && !iv.vector && iv.crosses_call;
    if !input.pools.float_callee_saved.is_empty() || !intervals.iter().any(eligible) {
        return;
    }
    let computed;
    let costs = if let Some((costs, _)) = scores.get() {
        costs
    } else {
        computed =
            weighted::spill_costs_with_weights(input.func, input.selection, order, &[], weights).0;
        &computed
    };
    // The transfers and the fixed calls before each call. Many values can
    // cross many calls, so each range takes a difference instead of a walk.
    let mut totals = vec![(0, 0)];
    for call in calls {
        let (traffic, fixed) = totals[totals.len() - 1];
        if call.is_call {
            let weight = weights[input.func.inst_block(call.inst).index()];
            totals.push((
                traffic + 2 * u64::from(weight),
                fixed + u32::from(!call.split),
            ));
        } else {
            totals.push((traffic, fixed));
        }
    }
    for iv in intervals.iter_mut().filter(|iv| eligible(iv)) {
        let mut traffic = 0;
        let mut fixed = 0;
        for &range in iv.ranges.iter() {
            let calls = crossed(calls, range);
            traffic += totals[calls.end].0 - totals[calls.start].0;
            fixed += totals[calls.end].1 - totals[calls.start].1;
        }
        iv.crosses_call = fixed != 0 || costs[iv.value.index()] <= traffic;
    }
}

/// The indices of the calls within a live range.
fn crossed(calls: &[Clobber], (from, to): (u32, u32)) -> std::ops::Range<usize> {
    let start = calls.partition_point(|call| call.point <= from);
    let end = calls.partition_point(|call| call.point < to);
    start..end.max(start)
}

fn protect(
    input: &AllocationInput<'_>,
    allocation: &mut Allocation,
    intervals: &[Interval],
    calls: &[Clobber],
    headers: &[u32],
    split: bool,
    bank: bool,
) {
    let mut homes = [None; 256];
    let mut float_homes = [None; 256];
    if !split {
        if bank {
            stage_arguments(input, allocation, calls, &mut homes);
        }
        return;
    }
    let mut live = vec![Vec::new(); calls.len()];
    for (iv_index, iv) in intervals.iter().enumerate() {
        let Some(register) = allocation.locs[iv.half][iv.value.index()] else {
            continue;
        };
        let (bit, is_float) = match register {
            Loc::Reg(r) if input.pools.caller_saved.contains(&r) => {
                (1u64.checked_shl(r.into()).unwrap_or(0), false)
            }
            // Scratch sequences preserve floating-point registers, and only
            // `offer_float_registers` lets a value in one cross a call.
            Loc::FReg(r)
                if input.pools.float_callee_saved.is_empty()
                    && input.pools.float_caller_saved.contains(&r) =>
            {
                (0, true)
            }
            _ => continue,
        };
        for index in iv.ranges.iter().flat_map(|&range| crossed(calls, range)) {
            let call = &calls[index];
            if split && call.split && (!is_float || call.is_call) && call.preserved & bit == 0 {
                live[index].push((register, iv_index));
            }
        }
    }
    for (call, values) in calls.iter().zip(&live) {
        for &(register, iv_index) in values {
            let homes = match register {
                Loc::FReg(_) => &mut float_homes,
                _ => &mut homes,
            };
            let home = *homes[register_number(register) as usize].get_or_insert_with(|| {
                let slot = allocation.spill_slots;
                allocation.spill_slots += 1;
                slot
            });
            allocation
                .edits
                .instruction_mut(call.inst)
                .before
                .push((Loc::Stack(home), register));
            let dests = input.func.inst_data(call.inst).branch_dests();
            if dests.is_empty() && !input.func.inst_data(call.inst).is_terminator() {
                allocation
                    .edits
                    .instruction_mut(call.inst)
                    .after
                    .push((register, Loc::Stack(home)));
            } else {
                let iv = &intervals[iv_index];
                for (edge, dest) in dests.iter().enumerate() {
                    if matches!(input.func.value_def(iv.value), ValueDef::Param(block, _) if block == dest.block)
                    {
                        continue;
                    }
                    let header = headers[dest.block.index()];
                    if iv
                        .ranges
                        .iter()
                        .any(|&(from, to)| from <= header && header <= to)
                    {
                        allocation
                            .edits
                            .edge_mut(call.inst, edge)
                            .push((register, Loc::Stack(home)));
                    }
                }
            }
        }
    }
    if bank {
        stage_arguments(input, allocation, calls, &mut homes);
    }
}

// ABI lowering can reuse x0-x7 before every input has been consumed. Present
// those inputs as ordinary spilled operands, whose lowering is already supported.
fn stage_arguments(
    input: &AllocationInput<'_>,
    allocation: &mut Allocation,
    calls: &[Clobber],
    homes: &mut [Option<u32>; 256],
) {
    for call in calls {
        let mut late = Vec::new();
        let mut add_arguments = |args: &keel_ir::CallArgs, params: &[keel_ir::AbiParam]| {
            for (i, &arg) in args.iter().enumerate() {
                if args
                    .abi(i)
                    .or_else(|| params.get(i))
                    .is_some_and(|p| p.layout().is_some())
                {
                    late.push(input.func.resolve(arg));
                }
            }
        };
        let only_late = !call.scratch
            && match input.func.inst_data(call.inst) {
                InstData::Call { func, args }
                | InstData::Invoke { func, args, .. }
                | InstData::ReturnCall { func, args } => {
                    add_arguments(args, &input.func.callee(*func).sig.params);
                    true
                }
                InstData::CallIndirect { sig, callee, args }
                | InstData::ReturnCallIndirect { sig, callee, args } => {
                    add_arguments(args, &input.func.signature(*sig).params);
                    late.push(input.func.resolve(*callee));
                    true
                }
                InstData::Intrinsic {
                    id:
                        keel_ir::Intrinsic::Memcpy
                        | keel_ir::Intrinsic::Memmove
                        | keel_ir::Intrinsic::Memset
                        | keel_ir::Intrinsic::Memcmp,
                    ..
                }
                // Its operands are never in a register that it names.
                | InstData::InlineAsm { .. } => true,
                _ => false,
            };
        let mut stored = [false; 8];
        if let Some(index) = allocation.edits.instruction_index(call.inst) {
            for &(dst, src) in &allocation.edits.instruction(index).before {
                if let (Loc::Stack(_), Loc::Reg(r)) = (dst, src)
                    && r < 8
                {
                    stored[r as usize] = true;
                }
            }
        }
        input.for_each_operand(call.inst, |op| {
            if op.kind != OperandKind::Use || (only_late && !late.contains(&op.part.value)) {
                return;
            }
            let Some(Loc::Reg(register)) =
                allocation.locs[usize::from(op.part.high)][op.part.value.index()]
            else {
                return;
            };
            if register >= 8
                || input
                    .selection
                    .call_argument_gprs
                    .get(&call.inst)
                    .is_some_and(|mask| mask & (1 << register) == 0)
            {
                return;
            }
            let home = *homes[register as usize].get_or_insert_with(|| {
                let slot = allocation.spill_slots;
                allocation.spill_slots += 1;
                slot
            });
            let edit = allocation.edits.instruction_mut(call.inst);
            if !stored[register as usize] {
                edit.before.push((Loc::Stack(home), Loc::Reg(register)));
                stored[register as usize] = true;
            }
            if !edit.uses.iter().any(|&(part, _)| part == op.part) {
                edit.uses.push((op.part, Loc::Stack(home)));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Returns where the first value lives.
    fn check(source: &str) -> Loc {
        let module = keel_ir::parse(source).unwrap();
        let f = &module.functions[0];
        let selection = crate::select::Selection::default();
        let pools = Pools {
            caller_saved: &[9, 10, 11, 12],
            callee_saved: &[],
            float_caller_saved: &[16, 17],
            float_callee_saved: &[],
        };
        let input = AllocationInput {
            func: f,
            pools: &pools,
            selection: &selection,
            is_call: &|data| matches!(data, InstData::Call { .. } | InstData::CallIndirect { .. }),
            returns_twice: &|_| false,
        };
        let allocation = CallSiteAllocator {
            base: AllocationTier::Full,
        }
        .allocate(&input);
        allocation.validate(&input).unwrap();
        let call = f.block_insts(f.entry_block().unwrap())[0];
        let edit = allocation
            .edits
            .instruction_index(call)
            .expect("profitable caller saves");
        assert!(!allocation.edits.instruction(edit).before.is_empty());
        for seed in 0..16 {
            super::super::transfer_tests::check(&input, &allocation, seed);
        }
        allocation.loc(Value::new(0)).unwrap()
    }
    #[test]
    fn caller_saves_preserve_live_inputs_without_overwriting_call_results() {
        check(
            "decl @h(i64) -> i64\nfunc @f(i64,i64) -> i64 {\nblock0(v0:i64,v1:i64):\n v2=call @h(v0)\n v3=iadd v2,v1\n v4=xor v3,v1\n v5=iadd v4,v1\n v6=xor v5,v1\n v7=iadd v6,v1\n return v7\n}",
        );
    }
    #[test]
    fn indirect_only_functions_preserve_live_inputs_and_results() {
        check(
            "func @f(ptr,i64,i64) -> i64 {
block0(v0:ptr,v1:i64,v2:i64):
 v3=call_indirect v0(v1) : (i64) -> i64
 v4=iadd v3,v2
 v5=xor v4,v2
 v6=iadd v5,v2
 v7=xor v6,v2
 v8=iadd v7,v2
 return v8
}",
        );
    }
    #[test]
    fn some_tiers_decline_functions_without_the_argument_bank() {
        let module = keel_ir::parse(
            "func @f(ptr,i64) -> i64 {
block0(v0:ptr,v1:i64):
 v2=call_indirect v0(v1) : (i64) -> i64
 v3=iadd v2,v1
 return v3
}",
        )
        .unwrap();
        let f = &module.functions[0];
        let pools = Pools {
            caller_saved: &[9, 10],
            callee_saved: &[],
            float_caller_saved: &[],
            float_callee_saved: &[],
        };
        let selection = crate::select::Selection::default();
        let input = AllocationInput {
            func: f,
            pools: &pools,
            selection: &selection,
            is_call: &|d| matches!(d, InstData::CallIndirect { .. }),
            returns_twice: &|_| false,
        };
        assert!(allocate(&input, AllocationTier::Compact, false).is_none());
        assert!(allocate(&input, AllocationTier::Bounded, false).is_some());
        let mut dispatch = crate::select::Selection::default();
        dispatch.large_dispatch_allocation = true;
        let input = AllocationInput {
            selection: &dispatch,
            ..input
        };
        assert!(allocate(&input, AllocationTier::Bounded, false).is_none());
        assert!(allocate(&input, AllocationTier::Bounded, true).is_some());
    }

    #[test]
    fn calls_save_floating_values_that_are_read_often() {
        let once = check(
            "decl @h(i64) -> i64\nfunc @f(f64,i64) -> i64 {\nblock0(v0:f64,v1:i64):\n v2=call @h(v1)\n v3=bitcast.i64 v0\n v4=iadd v2,v1\n v5=xor v4,v1\n v6=iadd v5,v1\n v7=xor v6,v1\n v8=iadd v7,v1\n v9=xor v8,v3\n return v9\n}",
        );
        assert!(matches!(once, Loc::Stack(_)));
        let often = check(
            "decl @h()
func @f(f64) -> f64 {
block0(v0:f64):
 call @h()
 v1=fmul v0,v0
 v2=fadd v1,v0
 v3=fmul v2,v0
 v4=fadd v3,v0
 return v4
}",
        );
        assert_eq!(often, Loc::FReg(16));
    }
    #[test]
    fn scratch_sequences_preserve_floating_registers() {
        let module = keel_ir::parse(
            "decl @h()
func @f(i64,ptr,f32x4) -> f32x4 {
block0(v0:i64,v1:ptr,v2:f32x4):
 call @h()
 v3=fadd v2,v2
 v4=atomic_rmw.add seq_cst v1, v0
 v5=iadd v0,v0
 v6=iadd v5,v0
 v7=iadd v6,v0
 store v7, v1
 v8=fmul v3,v3
 return v8
}",
        )
        .unwrap();
        let f = &module.functions[0];
        let pools = Pools {
            caller_saved: &[9, 10, 11, 0, 1, 2, 3],
            callee_saved: &[],
            float_caller_saved: &[16, 17],
            float_callee_saved: &[8, 9],
        };
        let selection = crate::select::Selection::default();
        let input = AllocationInput {
            func: f,
            pools: &pools,
            selection: &selection,
            is_call: &|d| matches!(d, InstData::Call { .. }),
            returns_twice: &|_| false,
        };
        let allocation = allocate(&input, AllocationTier::Full, true).unwrap();
        let insts = f.block_insts(f.entry_block().unwrap());
        let saved = |inst| {
            let index = allocation.edits.instruction_index(inst);
            index.map_or(&[][..], |i| &allocation.edits.instruction(i).before)
        };
        assert!(!saved(insts[0]).is_empty(), "profitable caller saves");
        let float = |(_, source): &(Loc, Loc)| matches!(source, Loc::FReg(_));
        assert!(!saved(insts[2]).iter().any(float));
    }
    #[test]
    fn both_i128_halves_survive_call_clobbers() {
        check(
            "decl @h()\nfunc @f(i128) -> i128 {\nblock0(v0:i128):\n call @h()\n v1=iadd v0,v0\n v2=xor v1,v0\n v3=iadd v2,v0\n v4=xor v3,v0\n v5=iadd v4,v0\n return v5\n}",
        );
    }
    #[test]
    fn selected_corpus_preserves_transfer_dataflow() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/programs");
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "keel") {
                continue;
            }
            let module = keel_ir::parse(&std::fs::read_to_string(path).unwrap()).unwrap();
            for f in &module.functions {
                for target in [crate::select::Target::Aarch64, crate::select::Target::X86] {
                    let mut selection = crate::select::Selection::compute(f, target);
                    selection.fuse_compares(
                        f,
                        |_| vec![],
                        &crate::fold::use_counts(f),
                        crate::fold::CompareSpan::Adjacent,
                    );
                    for bank in [false, true] {
                        if bank && !matches!(target, crate::select::Target::Aarch64) {
                            continue;
                        }
                        let pools = Pools {
                            caller_saved: if bank {
                                &[9, 10, 0, 1, 2, 3, 4, 5, 6, 7]
                            } else {
                                &[9, 10]
                            },
                            callee_saved: &[19, 20],
                            float_caller_saved: &[16, 17],
                            float_callee_saved: match target {
                                crate::select::Target::Aarch64 => &[8, 9],
                                crate::select::Target::X86 => &[],
                            },
                        };
                        let input = AllocationInput {
                            func: f,
                            pools: &pools,
                            selection: &selection,
                            is_call: &|d| {
                                matches!(
                                    d,
                                    InstData::Call { .. }
                                        | InstData::CallIndirect { .. }
                                        | InstData::Invoke { .. }
                                )
                            },
                            returns_twice: &|d| match d {
                                InstData::Call { func, .. } | InstData::Invoke { func, .. } => {
                                    f.callee(*func).sig.returns_twice
                                }
                                InstData::CallIndirect { sig, .. } => {
                                    f.signature(*sig).returns_twice
                                }
                                _ => false,
                            },
                        };
                        for tier in [
                            AllocationTier::Full,
                            AllocationTier::Compact,
                            AllocationTier::Bounded,
                        ] {
                            if let Some(allocation) = allocate(&input, tier, bank) {
                                allocation.validate(&input).unwrap();
                                for seed in 0..16 {
                                    super::super::transfer_tests::check_with_clobbers(
                                        &input,
                                        &allocation,
                                        seed,
                                        |inst, emit| {
                                            if !bank {
                                                return;
                                            }
                                            let mut wide = false;
                                            input.for_each_operand(inst, |op| {
                                                wide |= op.ty == Type::I128
                                            });
                                            if wide
                                                || matches!(
                                                    f.inst_data(inst),
                                                    InstData::AtomicLoad { .. }
                                                        | InstData::AtomicStore { .. }
                                                        | InstData::AtomicRmw { .. }
                                                        | InstData::AtomicCas { .. }
                                                )
                                            {
                                                for r in 0..8 {
                                                    emit(Loc::Reg(r));
                                                }
                                            }
                                        },
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn scratch_sequences_do_not_save_fp_registers_and_cost_does_not_underflow() {
        // Scratch (i128) non-call sequence with float_callee_saved empty:
        // a live float value across an i128 op must NOT get saved/restored.
        let module = keel_ir::parse(
            "func @f(f64, i128, i128) -> f64 {
block0(v0: f64, v1: i128, v2: i128):
 v3 = iadd v1, v2
 v4 = fadd v0, v0
 return v4
}",
        )
        .unwrap();
        let func = &module.functions[0];
        let pools = Pools {
            caller_saved: &[0, 1, 2, 3, 9, 10],
            callee_saved: &[19, 20],
            float_caller_saved: &[0, 1, 2],
            float_callee_saved: &[],
        };
        let selection = crate::select::Selection::default();
        let input = AllocationInput {
            func,
            pools: &pools,
            selection: &selection,
            is_call: &|d| matches!(d, InstData::Call { .. }),
            returns_twice: &|_| false,
        };
        let alloc = allocate(&input, AllocationTier::Bounded, true).expect("i128 scratch plan");
        alloc.validate(&input).unwrap();
        let i128_add = func.block_insts(func.entry_block().unwrap())[0];
        if let Some(index) = alloc.edits.instruction_index(i128_add) {
            let edit = alloc.edits.instruction(index);
            assert!(
                edit.before
                    .iter()
                    .chain(&edit.after)
                    .all(|&(d, s)| !matches!(d, Loc::FReg(_)) && !matches!(s, Loc::FReg(_))),
                "non-call scratch sequence should not save/restore FP registers: {edit:?}"
            );
        }

        // Duplicate edge arguments whose operand list was overridden (or shorter
        // than branch_dests args) must not underflow `cost()`.
        let edge_mod = keel_ir::parse(
            "func @g(i64) -> i64 {
block0(v0: i64):
 jump block1(v0, v0)
block1(v1: i64, v2: i64):
 v3 = iadd v1, v2
 return v3
}",
        )
        .unwrap();
        let ef = &edge_mod.functions[0];
        let b0 = ef.entry_block().unwrap();
        let jmp = ef.block_insts(b0)[0];
        let mut esel = crate::select::Selection::default();
        esel.set_operands(jmp, vec![]);
        let einput = AllocationInput {
            func: ef,
            pools: &pools,
            selection: &esel,
            is_call: &|_| false,
            returns_twice: &|_| false,
        };
        let ealloc = Allocation {
            order: ef.blocks().collect(),
            locs: [
                vec![
                    Some(Loc::Stack(0)),
                    Some(Loc::Reg(9)),
                    Some(Loc::Reg(10)),
                    Some(Loc::Reg(9)),
                ],
                vec![None; 4],
            ],
            spill_slots: 1,
            callee_saved_used: Vec::new(),
            float_callee_saved_used: Vec::new(),
            edits: AllocationEdits::default(),
        };
        let _ = cost(&einput, &ealloc, &[1, 1]);
    }
}
