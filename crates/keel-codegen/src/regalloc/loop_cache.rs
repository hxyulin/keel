//! Keep spilled invariants in free caller-saved registers across loop backedges.
use super::{
    Allocation, AllocationInput, Constraint, ControlFlowGraph, Interval, Loc, OperandKind,
    ValuePart,
};
use keel_ir::{
    Block, EntityRef, Inst, InstData, Type, Value, ValueDef, dominators::DominatorTree,
    fxhash::FxHashMap, loops::LoopInfo,
};

const MAX_LOOPS: usize = 8;
const MAX_LOOP_INSTRUCTIONS: usize = 128;
const MAX_REGISTERS: usize = 8;

pub(super) fn repair(
    input: &AllocationInput<'_>,
    alloc: &mut Allocation,
    intervals: &[Interval],
    cfg: &ControlFlowGraph,
    weights: &[u32],
    reserved: &[Block],
) {
    if !weights.iter().any(|&weight| weight > 1)
        || !input.may_repair_registers()
        || input.pools.caller_saved.is_empty()
    {
        return;
    }
    let f = input.func;
    let dom = DominatorTree::compute(f, cfg);
    let loops = LoopInfo::compute(f, cfg, &dom);
    let mut candidates: Vec<_> = loops
        .loops()
        .filter_map(|natural| {
            let preheader = natural.preheader?;
            let &entry = f.block_insts(preheader).last()?;
            if !matches!(f.inst_data(entry), InstData::Jump { .. })
                || weights[natural.header.index()] <= weights[preheader.index()]
                || natural.blocks.len() > MAX_LOOP_INSTRUCTIONS
            {
                return None;
            }
            let instructions: usize = natural.blocks.iter().map(|&b| f.block_insts(b).len()).sum();
            (instructions <= MAX_LOOP_INSTRUCTIONS).then_some((natural, preheader, entry))
        })
        .collect();
    if candidates.is_empty() {
        return;
    }
    // Try the hottest loops first and bound the number of interval scans.
    candidates.sort_by_key(|(natural, _, _)| std::cmp::Reverse(weights[natural.header.index()]));
    let mut bounds = vec![(0, 0); f.num_blocks()];
    let mut slot = 0;
    for &block in &alloc.order {
        let from = 2 * slot + 1;
        slot += 1 + f.block_insts(block).len() as u32;
        bounds[block.index()] = (from, 2 * slot - 1);
    }
    let caller_mask = input
        .pools
        .caller_saved
        .iter()
        .fold(input.selection.segment_gprs, |mask, &register| {
            mask | register_bit(register)
        });
    // Loop homes extend over control edges as well as instructions. Keep
    // registers with target-specific effects out of this repair until both
    // the edge and body writes participate in its region check.
    let caller_mask = caller_mask & !u64::from(input.selection.default_gpr_effect);
    for (natural, preheader, entry) in candidates.into_iter().take(MAX_LOOPS) {
        // Other edits may own registers independently of their intervals.
        if reserved.contains(&preheader)
            || alloc.has_block_edits(f, preheader)
            || natural
                .blocks
                .iter()
                .any(|&block| reserved.contains(&block) || alloc.has_block_edits(f, block))
        {
            continue;
        }
        let mut reads: FxHashMap<Value, Vec<Inst>> = FxHashMap::default();
        if !collect_reads(input, alloc, natural.blocks, |value, inst| {
            let def = match f.value_def(value) {
                ValueDef::Param(block, _) => block,
                ValueDef::Result(def, _)
                    if !input.selection.omitted_defs.contains(&value)
                        && !matches!(
                            f.inst_data(def),
                            InstData::Iconst { .. } | InstData::StackAddr { .. }
                        ) =>
                {
                    f.inst_block(def)
                }
                _ => return,
            };
            if dom.dominates(def, preheader) {
                let uses = reads.entry(value).or_default();
                if uses.last() != Some(&inst) {
                    uses.push(inst);
                }
            }
        }) || reads.is_empty()
        {
            continue;
        }
        let mut loop_ranges: Vec<_> = natural.blocks.iter().map(|b| bounds[b.index()]).collect();
        loop_ranges.sort_unstable();
        let mut free = caller_mask;
        for interval in intervals {
            let Some(Loc::Reg(register)) = alloc.locs[interval.half][interval.value.index()] else {
                continue;
            };
            let bit = register_bit(register);
            if free & bit != 0
                && loop_ranges.iter().any(|&(start, end)| {
                    let first = interval.ranges.partition_point(|&(_, to)| to < start);
                    interval
                        .ranges
                        .get(first)
                        .is_some_and(|&(from, _)| from <= end)
                })
            {
                free &= !bit;
                if free == 0 {
                    break;
                }
            }
        }
        if free == 0 {
            continue;
        }
        let mut reads: Vec<_> = reads.into_iter().collect();
        reads.sort_unstable_by_key(|(value, uses)| (std::cmp::Reverse(uses.len()), *value));
        let registers = (0..64).filter(|&register| free & register_bit(register) != 0);
        let mut live = 0;
        for ((value, uses), register) in reads.into_iter().zip(registers).take(MAX_REGISTERS) {
            let home = alloc.loc(value).expect("loop invariant has a spill home");
            live |= register_bit(register);
            let register = Loc::Reg(register);
            alloc.edits.edge_mut(entry, 0).push((register, home));
            for inst in uses {
                alloc
                    .edits
                    .instruction_mut(inst)
                    .uses
                    .push((ValuePart::low(value), register));
            }
        }
        // The stack homes remain current, so no restore is needed on any exit.
        // The other segment pass must leave these registers alone even in
        // blocks where the cached invariants are only live through.
        for &block in natural.blocks {
            alloc.edits.block_gpr_reservations.insert(block, live);
        }
    }
}

fn register_bit(register: u8) -> u64 {
    1u64.checked_shl(register.into()).unwrap_or(0)
}

fn collect_reads(
    input: &AllocationInput<'_>,
    alloc: &Allocation,
    blocks: &[Block],
    mut visit: impl FnMut(Value, Inst),
) -> bool {
    for &block in blocks {
        for &inst in input.func.block_insts(block) {
            if input.selection.covered(inst) {
                continue;
            }
            if opaque_sequence(input, inst) {
                return false;
            }
            let mut opaque = false;
            input.for_each_operand(inst, |op| {
                opaque |= op.constraint != Constraint::Any || op.ty == Type::I128;
                if op.kind == OperandKind::Use
                    && matches!(op.ty, Type::I32 | Type::I64 | Type::Ptr)
                    && matches!(alloc.loc(op.part.value), Some(Loc::Stack(_)))
                {
                    visit(op.part.value, inst);
                }
            });
            if opaque {
                return false;
            }
        }
    }
    true
}

pub(super) fn opaque_sequence(input: &AllocationInput<'_>, inst: Inst) -> bool {
    let data = input.func.inst_data(inst);
    (input.is_call)(data)
        || matches!(
            data,
            InstData::InlineAsm { .. }
                | InstData::Intrinsic { .. }
                | InstData::Invoke { .. }
                | InstData::LandingPad { .. }
                | InstData::X86RflagsRegion { .. }
                | InstData::VaArg { .. }
                | InstData::AggregateVaArg { .. }
                | InstData::AtomicLoad { .. }
                | InstData::AtomicStore { .. }
                | InstData::AtomicRmw { .. }
                | InstData::AtomicCas { .. }
                | InstData::ReturnCall { .. }
                | InstData::ReturnCallIndirect { .. }
        )
}
