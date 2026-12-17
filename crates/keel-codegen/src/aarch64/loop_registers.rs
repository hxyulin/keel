//! Builds the constants and global addresses of a loop once, on the edge
//! into the loop, in registers that the loop leaves free.
//!
//! The optimizer gives each block its own copy of a constant, and the
//! allocator gives that copy a register for a few instructions. This pass runs
//! after allocation, when the registers that hold nothing anywhere in a loop
//! are known. It moves a value into one of them, so it evicts nothing, and it
//! takes no register that the prologue does not save already.
//!
//! The values that only some iterations read cost at most `LIMIT`
//! instructions at each entry: the JSON string loop of a parser starts once
//! for each string and rarely reads its ten instructions of UTF-8 masks.
//!
//! A loop that loads or stores a vector keeps its instructions. On the Apple
//! M5 the time of such a loop depends on its exact length: `a[i] += a[i - 16]`
//! over 16-byte elements takes 1.1 cycles per iteration in 9 or 10
//! instructions and 1.4 to 1.7 in 8. Loops of scalar accesses get no slower
//! when they get shorter.
use super::*;
use crate::regalloc::occupancy::Occupancy;
use crate::regalloc::{AllocationInput, ValuePart};
use keel_ir::dominators::{ControlFlowGraph, DominatorTree};
use keel_ir::loops::{Loop, LoopInfo};

/// Instructions that an entry to a loop may spend on values that an iteration
/// can finish without.
const LIMIT: u32 = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Content {
    /// The bits of the constant, and whether it fills an X register.
    Constant(u64, bool),
    Symbol(keel_ir::Symbol),
}

struct Candidate {
    value: Value,
    inst: Inst,
    block: Block,
    content: Content,
    /// Instructions that build it.
    cost: u32,
    /// The blocks that read it.
    readers: Vec<Block>,
    /// It has its register, or stays where it is.
    placed: bool,
    /// It has its register.
    moved: bool,
}

/// The candidates of a loop with the same content.
struct Group {
    /// How much an iteration saves: instructions, weighted by the loops
    /// inside this one and by whether every iteration runs them.
    score: u64,
    /// Every iteration reads it.
    always: bool,
    members: Vec<usize>,
}

pub(super) fn place(
    input: &AllocationInput<'_>,
    folded: &fold::ValueSet,
    thread_local: impl Fn(keel_ir::Symbol) -> bool,
    argument_registers: bool,
    alloc: &mut Allocation,
) -> Vec<u32> {
    let func = input.func;
    let Some(spans) = loop_spans(func, &alloc.order) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    let mut index: HashMap<Value, usize> = HashMap::default();
    for (&block, _) in (alloc.order.iter().zip(&spans)).filter(|&(_, &inside)| inside) {
        for &inst in func.block_insts(block) {
            let (content, cost) = match *func.inst_data(inst) {
                InstData::Iconst { ty, imm } if ty != Type::I128 => {
                    let bits = extended_constant(ty, imm, false) as u64;
                    let plan = constant_plan::Plan::new(bits, !fits_w(ty));
                    let cost = 1 + plan.patches().count() as u32;
                    (Content::Constant(bits, !fits_w(ty)), cost)
                }
                InstData::SymbolAddr { symbol } if !thread_local(symbol) => {
                    (Content::Symbol(symbol), 2)
                }
                _ => continue,
            };
            let value = func.first_result(inst);
            if input.selection.is_free(inst)
                && matches!(alloc.loc(value), Some(Loc::Reg(_)))
                && alloc.edits.instruction_index(inst).is_none()
                && !folded.contains(&value)
            {
                index.insert(value, candidates.len());
                candidates.push(Candidate {
                    value,
                    inst,
                    block,
                    content,
                    cost,
                    readers: Vec::new(),
                    placed: false,
                    moved: false,
                });
            }
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    let mut is_candidate = vec![false; func.num_values()];
    for candidate in &candidates {
        is_candidate[candidate.value.index()] = true;
    }
    for (block, inst) in func.layout_insts() {
        input.selection.for_each_operand(func, inst, |value| {
            if is_candidate[value.index()]
                && let Some(&k) = index.get(&value)
                && candidates[k].readers.last() != Some(&block)
            {
                candidates[k].readers.push(block);
            }
        });
        // A block parameter often takes the constant in its own register,
        // where a hoisted one needs a copy and an edge to put it on.
        for dest in func.inst_data(inst).branch_dests() {
            for &arg in &dest.args {
                if let Some(&k) = index.get(&func.resolve(arg)) {
                    candidates[k].placed = true;
                }
            }
        }
    }
    alloc.edits.for_each_binding(|part, _| {
        if let Some(&k) = index.get(&part.value) {
            candidates[k].placed = true;
        }
    });
    if candidates.iter().all(|candidate| candidate.placed) {
        return Vec::new();
    }

    let cfg = ControlFlowGraph::compute(func);
    let dom = DominatorTree::compute(func, &cfg);
    let loops = LoopInfo::compute(func, &cfg, &dom);
    let mut used = None;
    let mut occupancy = None;
    let mut registers = vec![None; func.num_blocks()];
    let mut inside = vec![0u32; func.num_blocks()];
    // The registers that an outer loop keeps a value in.
    let mut reserved = vec![0u32; func.num_blocks()];
    // Outer loops come first, so a value leaves a whole nest if it can.
    for (stamp, natural) in (1..).zip(loops.loops()) {
        for &block in natural.blocks {
            inside[block.index()] = stamp;
        }
        let within = |block: Block| inside[block.index()] == stamp;
        let depth = loops.depth(natural.header);
        let mut groups: Vec<Group> = Vec::new();
        for (k, candidate) in candidates.iter().enumerate() {
            if candidate.placed
                || !within(candidate.block)
                || !candidate.readers.iter().all(|&b| within(b))
            {
                continue;
            }
            let always =
                (natural.latches.iter()).all(|&latch| dom.dominates(candidate.block, latch));
            let inner = loops.depth(candidate.block) - depth;
            let score =
                (u64::from(candidate.cost) << (3 * inner.min(4))) * if always { 4 } else { 1 };
            match groups
                .iter_mut()
                .find(|group| candidates[group.members[0]].content == candidate.content)
            {
                Some(group) => {
                    group.score += score;
                    group.always |= always;
                    group.members.push(k);
                }
                None => groups.push(Group {
                    score,
                    always,
                    members: vec![k],
                }),
            }
        }
        if groups.is_empty() {
            continue;
        }
        let Some((entry, edge)) = entry_edge(func, &cfg, &alloc.order, &natural, within) else {
            continue;
        };
        let Some(mut taken) =
            named_registers(input, alloc, &is_candidate, &natural, &mut registers)
        else {
            continue;
        };
        taken |= reserved[natural.header.index()];
        for &(dst, _) in alloc.edits.edge(entry, edge) {
            taken |= register_bit(dst);
        }
        if has_i128(input, &natural) {
            // Nothing names the x0-x7 that its arithmetic works in, and the
            // pool of the call-site allocator has them.
            taken |= 0xff;
        }
        let pool: Vec<u8> = (input.pools.caller_saved.iter().copied())
            .chain((0..8).filter(|_| argument_registers))
            .chain(alloc.callee_saved_used.iter().copied())
            .filter(|&register| taken & (1 << register) == 0)
            .collect();
        if pool.is_empty() {
            continue;
        }
        let used = *used.get_or_insert_with(|| {
            (alloc.locs.iter().flatten().flatten()).fold(0, |used, &loc| used | register_bit(loc))
        });
        groups.sort_by_key(|group| (std::cmp::Reverse(group.score), group.members[0]));
        let mut spent = 0;
        for group in groups {
            let first = &candidates[group.members[0]];
            let (source, cost) = (Loc::Remat(first.value), first.cost);
            if !group.always && spent + cost > LIMIT {
                continue;
            }
            // A value that has moved left its first register.
            let moved = |value: Value| {
                is_candidate[value.index()]
                    && (index.get(&value))
                        .is_some_and(|k| group.members.contains(k) || candidates[*k].moved)
            };
            let mut open = pool.iter().copied().filter(|&r| taken & (1 << r) == 0);
            // A register that the function leaves alone needs no live ranges.
            let register = open.clone().find(|&r| used & (1 << r) == 0).or_else(|| {
                let occupancy = occupancy.get_or_insert_with(|| Occupancy::new(input, &cfg, alloc));
                let points = occupancy.points(natural.blocks);
                open.find(|&r| occupancy.is_free(r, &points, moved))
            });
            let Some(register) = register else {
                continue;
            };
            taken |= 1 << register;
            for &block in natural.blocks {
                reserved[block.index()] |= 1 << register;
            }
            if !group.always {
                spent += cost;
            }
            (alloc.edits.edge_mut(entry, edge)).push((Loc::Reg(register), source));
            for k in group.members {
                let candidate = &mut candidates[k];
                candidate.placed = true;
                candidate.moved = true;
                alloc.locs[0][candidate.value.index()] = Some(Loc::Reg(register));
                // The definition inside the loop emits nothing.
                (alloc.edits.instruction_mut(candidate.inst).defs)
                    .push((ValuePart::low(candidate.value), Loc::Remat(candidate.value)));
            }
        }
    }
    reserved
}

/// For each position of `order`, whether a jump backwards spans it. `None`
/// when nothing jumps backwards.
fn loop_spans(func: &Function, order: &[Block]) -> Option<Vec<bool>> {
    let mut position = vec![u32::MAX; func.num_blocks()];
    for (at, &block) in (0..).zip(order) {
        position[block.index()] = at;
    }
    let mut last = vec![0; order.len()];
    let mut any = false;
    for (at, &block) in (0..).zip(order) {
        let term = *func.block_insts(block).last()?;
        for dest in func.inst_data(term).branch_dests() {
            let to = position[dest.block.index()];
            if to <= at {
                any = true;
                last[to as usize] = at + 1;
            }
        }
    }
    let mut until = 0;
    any.then(|| {
        (0..)
            .zip(last)
            .map(|(at, last)| {
                until = until.max(last);
                at < until
            })
            .collect()
    })
}

/// The only edge into the loop, if copies on it need no jump of their own.
fn entry_edge(
    func: &Function,
    cfg: &ControlFlowGraph,
    order: &[Block],
    natural: &Loop<'_>,
    within: impl Fn(Block) -> bool,
) -> Option<(Inst, usize)> {
    let header = natural.header;
    let mut outside = (cfg.preds(header).iter().copied()).filter(|&pred| !within(pred));
    let (Some(pred), None) = (outside.next(), outside.next()) else {
        return None;
    };
    let term = *func.block_insts(pred).last()?;
    let dests = match func.inst_data(term) {
        data @ (InstData::Jump { .. } | InstData::Brif { .. }) => data.branch_dests(),
        _ => return None,
    };
    let mut edges = (0..dests.len()).filter(|&edge| dests[edge].block == header);
    let (Some(edge), None) = (edges.next(), edges.next()) else {
        return None;
    };
    let falls_through = || {
        let at = order.iter().position(|&block| block == pred);
        at.is_some_and(|at| order.get(at + 1) == Some(&header))
    };
    (dests.len() == 1 || !dests[edge].args.is_empty() || falls_through()).then_some((term, edge))
}

fn register_bit(loc: Loc) -> u32 {
    match loc {
        Loc::Reg(register) => 1u32.checked_shl(register.into()).unwrap_or(0),
        _ => 0,
    }
}

/// The registers that the instructions and edits of a loop name, other than
/// for candidates. `None` if it accesses a vector, or has a call or another
/// sequence that writes registers of its own. `known` keeps the answers for
/// the blocks that a nest shares.
fn named_registers(
    input: &AllocationInput<'_>,
    alloc: &Allocation,
    is_candidate: &[bool],
    natural: &Loop<'_>,
    known: &mut [Option<Option<u32>>],
) -> Option<u32> {
    (natural.blocks.iter()).try_fold(0, |taken, &block| {
        let named = *known[block.index()]
            .get_or_insert_with(|| block_registers(input, alloc, is_candidate, block));
        Some(taken | named?)
    })
}

fn block_registers(
    input: &AllocationInput<'_>,
    alloc: &Allocation,
    is_candidate: &[bool],
    block: Block,
) -> Option<u32> {
    let func = input.func;
    let mut taken = (alloc.edits.block_gpr_reservations.get(&block)).map_or(0, |&mask| mask as u32);
    let mut take = |loc| taken |= register_bit(loc);
    for &inst in func.block_insts(block) {
        let vector = match *func.inst_data(inst) {
            InstData::Load { ty, .. } => ty.is_vector(),
            InstData::Store { value, .. } => func.value_type(func.resolve(value)).is_vector(),
            _ => false,
        };
        if vector || regalloc::opaque_sequence(input, inst) {
            return None;
        }
        for &result in func.inst_results(inst) {
            if !is_candidate[result.index()] {
                alloc.loc(result).map(&mut take);
            }
        }
        if alloc.edits.is_empty() {
            continue;
        }
        if let Some(index) = alloc.edits.instruction_index(inst) {
            let edit = alloc.edits.instruction(index);
            for &(_, loc) in edit.uses.iter().chain(&edit.defs) {
                take(loc);
            }
            for &(dst, src) in edit.before.iter().chain(&edit.after) {
                take(dst);
                take(src);
            }
        }
        for edge in 0..func.inst_data(inst).branch_dests().len() {
            for &(dst, src) in alloc.edits.edge(inst, edge) {
                take(dst);
                take(src);
            }
        }
    }
    Some(taken)
}

/// Whether the loop computes with an `i128`, which works in x0-x7.
fn has_i128(input: &AllocationInput<'_>, natural: &Loop<'_>) -> bool {
    let func = input.func;
    (natural.blocks.iter()).any(|&block| {
        func.block_insts(block).iter().any(|&inst| {
            let mut wide = (func.inst_results(inst).iter())
                .any(|&result| func.value_type(result) == Type::I128);
            (input.selection)
                .for_each_operand(func, inst, |v| wide |= func.value_type(v) == Type::I128);
            wide
        })
    })
}
