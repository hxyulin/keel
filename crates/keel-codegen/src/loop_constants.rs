//! Place loop-invariant constants that the target considers expensive to materialize.

use std::borrow::Cow;

use keel_ir::dominators::{ControlFlowGraph, DominatorTree};
use keel_ir::fxhash::FxHashMap;
use keel_ir::loops::LoopInfo;
use keel_ir::{Block, Function, FunctionOptLevel, InsertPoint, Inst, InstData, Type};

/// The most constants that can wait in one block for the loops after it. More
/// than the registers hold would spill, and their live ranges would cross every
/// loop in between.
pub(crate) const LIMIT: usize = 64;

/// Computes each long constant that every iteration of a call-free loop needs
/// before the loop. A target may also speculate a bounded group from a
/// guarded loop body. Equal constants of one block share a value.
pub(crate) fn hoist(
    func: Cow<'_, Function>,
    enabled: bool,
    max_loop_blocks: usize,
    guarded_limit: usize,
    long_constant: impl Fn(&InstData) -> Option<(Type, u64)>,
) -> Cow<'_, Function> {
    if !enabled
        || func.num_blocks() < 2
        || func.sig.returns_twice
        || keel_ir::FunctionPolicy::resolve(&func.attrs).map_or(true, |policy| {
            matches!(
                policy.level,
                Some(FunctionOptLevel::None | FunctionOptLevel::Fast | FunctionOptLevel::Size)
            )
        })
    {
        return func;
    }
    let mut constants: FxHashMap<Block, Vec<Inst>> = FxHashMap::default();
    let debug = func.debug_loc.is_some() || !func.debug_vars.is_empty();
    for block in func.blocks() {
        let insts = func.block_insts(block);
        for (i, &inst) in insts.iter().enumerate() {
            if long_constant(func.inst_data(inst)).is_none() {
                continue;
            }
            // Only move the interior of a source location. Its first and
            // last instructions keep the original stop and lexical scope.
            if let Some(loc) = func.inst_loc(inst) {
                if loc.line == 0
                    || loc.col == 0
                    || i == 0
                    || i + 1 == insts.len()
                    || func.inst_loc(insts[i - 1]) != Some(loc)
                    || func.inst_loc(insts[i + 1]) != Some(loc)
                {
                    continue;
                }
            } else if debug {
                continue;
            }
            constants.entry(block).or_default().push(inst);
        }
    }
    // The entry has no dominator to hoist to. Its constants are useful
    // only when a loop in a later block needs an equal value.
    if constants.keys().all(|&b| Some(b) == func.entry_block()) {
        return func;
    }
    let cfg = ControlFlowGraph::compute(&func);
    let dom = DominatorTree::compute(&func, &cfg);
    let loops = LoopInfo::compute(&func, &cfg, &dom);
    let mut targets = Vec::new();
    // Inner loops first, so that a constant can leave a whole nest.
    for natural in loops.loops().collect::<Vec<_>>().into_iter().rev() {
        if natural.blocks.len() > max_loop_blocks {
            continue;
        }
        // The dominator can be in an earlier loop of the same depth.
        let depth = loops.depth(natural.header);
        let outside = std::iter::successors(dom.idom(natural.header), |&b| dom.idom(b))
            .find(|&b| loops.depth(b) < depth);
        let Some(outside) = outside else {
            continue;
        };
        // An early continue can bypass the main computation. Speculate
        // only in a dedicated preheader, and only from the one block
        // containing more instructions than the rest of the loop combined.
        let mut loop_size = None;
        let profitable = |&block: &Block| {
            let Some(group) = constants.get(&block) else {
                return false;
            };
            if natural.latches.iter().all(|&l| dom.dominates(block, l)) {
                return true;
            }
            // A long integer can take four moves. Keep speculative
            // setup to at most half the body's IR instruction count.
            let body = func.block_insts(block).len();
            if natural.preheader != Some(outside)
                || !(2..=guarded_limit.min(body / 8)).contains(&group.len())
                || !group
                    .iter()
                    .all(|&inst| matches!(func.inst_data(inst), InstData::Iconst { .. }))
            {
                return false;
            }
            let size = loop_size.get_or_insert_with(|| {
                natural
                    .blocks
                    .iter()
                    .map(|&b| func.block_insts(b).len())
                    .sum::<usize>()
            });
            body > *size / 2
        };
        let from: Vec<Block> = natural.blocks.iter().copied().filter(profitable).collect();
        // Across a call, the constant takes a callee-saved register or a
        // spill slot, which costs as much as it saves.
        if from.is_empty()
            || constants.get(&outside).map_or(0, Vec::len) >= LIMIT
            || natural.blocks.iter().any(|&b| has_call(&func, b))
        {
            continue;
        }
        for block in from {
            let moved = constants.remove(&block).expect("filtered above");
            constants.entry(outside).or_default().extend(moved);
        }
        targets.push(outside);
    }
    if targets.is_empty() {
        return func;
    }
    let mut output = func.into_owned();
    for block in targets {
        let Some(moved) = constants.remove(&block) else {
            continue;
        };
        let at = before_branch(&output, block);
        let mut seen = FxHashMap::default();
        for inst in moved {
            let key = long_constant(output.inst_data(inst)).expect("collected above");
            let value = output.first_result(inst);
            if output.inst_block(inst) == block {
                seen.insert(key, value);
            } else if let Some(&earlier) = seen.get(&key) {
                output.replace_all_uses(value, earlier);
                output.remove_inst(inst);
            } else {
                // Materialization is compiler work. Do not introduce a
                // breakpoint for the loop body before the first iteration.
                output.set_inst_loc(inst, None);
                output.move_inst(inst, InsertPoint::Before(at));
                seen.insert(key, value);
            }
        }
    }
    Cow::Owned(output)
}

fn has_call(func: &Function, block: Block) -> bool {
    func.block_insts(block)
        .iter()
        .any(|&inst| func.inst_data(inst).call_args().is_some())
}

/// The terminator of `block`, or the first of the instructions before it that
/// selection can fuse with it.
fn before_branch(func: &Function, block: Block) -> Inst {
    let insts = func.block_insts(block);
    let mut at = insts.len() - 1;
    while at > 0 {
        let previous = insts[at - 1];
        let [result] = *func.inst_results(previous) else {
            break;
        };
        let mut used = false;
        func.inst_data(insts[at])
            .for_each_operand(|v| used |= func.resolve(v) == result);
        if !used || func.inst_data(previous).is_pinned() {
            break;
        }
        at -= 1;
    }
    insts[at]
}
