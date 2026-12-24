//! Bounded scheduling of pure integer operations before target covers form.
//! Memory operations retain their order. Moving a ready reduction earlier can
//! shorten its inputs' live ranges across a load or call without moving either.
use std::borrow::Cow;

use keel_ir::dominators::{ControlFlowGraph, DominatorTree};
use keel_ir::loops::LoopInfo;
use keel_ir::{
    BinaryOp, Block, EntityRef, Function, FunctionOptLevel, InsertPoint, Inst, InstData, Value,
    ValueDef,
};

use crate::regalloc::SequenceMotion;

/// Bound each selection decision independently of basic block size.
const WINDOW: usize = 64;

pub(crate) fn prepare(func: &Function, enabled: bool) -> Cow<'_, Function> {
    if !enabled || !eligible(func) {
        return Cow::Borrowed(func);
    }
    // Both phases move instructions only within their block, so the counts
    // stay valid.
    let uses = Uses::new(func);
    let mut result = reduce(func, &uses);
    sink_steps(func.blocks(), &mut result, &uses);
    result
}

/// The second phase of [`prepare`] alone: steps sink below the last use of
/// their input, and nothing moves earlier.
pub(crate) fn sink(func: &Function) -> Cow<'_, Function> {
    if !eligible(func) {
        return Cow::Borrowed(func);
    }
    let mut result = Cow::Borrowed(func);
    sink_steps(func.blocks(), &mut result, &Uses::new(func));
    result
}

/// Each value's operand uses, and the block that holds all of them.
struct Uses {
    count: Vec<u32>,
    /// The block index, or `SPREAD` when uses are in several blocks.
    block: Vec<u32>,
}

impl Uses {
    const NONE: u32 = u32::MAX;
    const SPREAD: u32 = u32::MAX - 1;

    fn new(func: &Function) -> Self {
        let mut count = vec![0u32; func.num_values()];
        let mut blocks = vec![Self::NONE; func.num_values()];
        for block in func.blocks() {
            let here = block.index() as u32;
            for &inst in func.block_insts(block) {
                func.inst_data(inst).for_each_operand(|v| {
                    let i = func.resolve(v).index();
                    count[i] = count[i].saturating_add(1);
                    if blocks[i] != here {
                        blocks[i] = if blocks[i] == Self::NONE {
                            here
                        } else {
                            Self::SPREAD
                        };
                    }
                });
            }
        }
        Self {
            count,
            block: blocks,
        }
    }
}

/// The innermost loop of each block, and each loop's parent.
struct Loops {
    /// One more than the index of the block's innermost loop, or 0.
    innermost: Vec<u32>,
    /// The same for the loop around each loop.
    parent: Vec<u32>,
}

impl Loops {
    fn new(func: &Function) -> Self {
        let cfg = ControlFlowGraph::compute(func);
        let dom = DominatorTree::compute(func, &cfg);
        let info = LoopInfo::compute(func, &cfg, &dom);
        let mut innermost = vec![0; func.num_blocks()];
        let mut parent = Vec::new();
        // An outer loop comes before the loops nested in it.
        for (index, natural) in info.loops().enumerate() {
            parent.push(innermost[natural.header.index()]);
            for &block in natural.blocks {
                innermost[block.index()] = index as u32 + 1;
            }
        }
        Self { innermost, parent }
    }

    /// Whether a value defined in `def` is defined again on every path from
    /// the end of `block` back to `block`. Otherwise it stays live around a
    /// back edge after its last use in `block`.
    fn redefines(&self, block: Block, def: Block) -> bool {
        let target = self.innermost[block.index()];
        let mut at = self.innermost[def.index()];
        while at != target {
            if at == 0 {
                return false;
            }
            at = self.parent[at as usize - 1];
        }
        true
    }
}

/// The load or store among `later` that is the only user of the address
/// `inst` computes. Selection folds such an address into the access, which
/// then reads the operands of `inst` itself.
fn folding_access(func: &Function, uses: &Uses, inst: Inst, later: &[Inst]) -> Option<Inst> {
    let InstData::Binary {
        op: BinaryOp::Ptradd,
        ..
    } = func.inst_data(inst)
    else {
        return None;
    };
    let address = func.first_result(inst);
    if uses.count[address.index()] != 1 {
        return None;
    }
    later.iter().copied().find(|&access| {
        matches!(
            *func.inst_data(access),
            InstData::Load { addr, .. } | InstData::Store { addr, .. }
                if func.resolve(addr) == address
        )
    })
}

/// Move a ready reduction earlier when that lowers the number of live values.
fn reduce<'a>(func: &'a Function, uses: &Uses) -> Cow<'a, Function> {
    // Each value's uses in the instructions not yet passed.
    let mut remaining = uses.count.clone();
    let mut loops = None;
    // Address computations whose operands the access (first) still reads.
    let mut folded: Vec<(Inst, Inst)> = Vec::new();
    let mut result = Cow::Borrowed(func);
    // Positions are block-local and refreshed before each block. Definitions
    // outside the current block are already available on every reachable path.
    let mut positions = vec![usize::MAX; func.num_insts()];
    let mut order = Vec::new();
    for block in func.blocks() {
        order.clear();
        order.extend_from_slice(func.block_insts(block));
        for (position, &inst) in order.iter().enumerate() {
            positions[inst.index()] = position;
        }
        for at in 0..order.len() {
            let end = (at + WINDOW).min(order.len());
            let candidate = (at..end).find(|&i| {
                let inst = order[i];
                if SequenceMotion::of(func, inst) != SequenceMotion::Integer {
                    return false;
                }
                let mut operands = [Value::new(0); 2];
                let InstData::Binary { args, .. } = *func.inst_data(inst) else {
                    return false;
                };
                for (slot, arg) in operands.iter_mut().zip(args) {
                    *slot = func.resolve(arg);
                    if let ValueDef::Result(producer, _) = func.value_def(*slot)
                        && func.inst_block(producer) == block
                        && positions[producer.index()] >= at
                    {
                        return false;
                    }
                }
                // Require a strict decrease in live values, not just a shorter
                // first input at the expense of a newly live output. Duplicate
                // input occurrences consume one register, not two.
                let last_use = |v: &Value| {
                    remaining[v.index()] == if operands[0] == operands[1] { 2 } else { 1 }
                };
                let distinct = if operands[0] == operands[1] { 1 } else { 2 };
                let produced = usize::from(remaining[func.first_result(inst).index()] != 0);
                if operands[..distinct].iter().filter(|v| last_use(v)).count() <= produced {
                    return false;
                }
                // The last use in layout order does not end a value that a
                // back edge carries past it: one defined outside this
                // block's loop is still live in the next iteration.
                let mut dies = |v: &Value| {
                    let def = match func.value_def(*v) {
                        ValueDef::Result(producer, _) => func.inst_block(producer),
                        ValueDef::Param(def, _) => def,
                        ValueDef::Alias(_) => unreachable!("resolved above"),
                    };
                    def == block
                        || loops
                            .get_or_insert_with(|| Loops::new(func))
                            .redefines(block, def)
                };
                let killed = operands[..distinct]
                    .iter()
                    .filter(|v| last_use(v) && dies(v))
                    .count();
                killed > produced
            });
            if let Some(i) = candidate.filter(|&i| i > at) {
                let inst = order[i];
                // move_inst intentionally clears producer facts. Preserve them:
                // neither the operation nor its operands change here.
                let facts = func.inst_facts(inst).copied();
                let output = result.to_mut();
                output.move_inst(inst, InsertPoint::Before(order[at]));
                if let Some(facts) = facts {
                    output
                        .set_inst_facts(inst, facts)
                        .expect("unchanged scheduled instruction facts remain valid");
                }
                order[at..=i].rotate_right(1);
                for (position, &inst) in order.iter().enumerate().take(i + 1).skip(at) {
                    positions[inst.index()] = position;
                }
            }
            // A folded address leaves its operands in use until the access.
            let passed = order[at];
            let mut pass = |inst: Inst| {
                func.inst_data(inst).for_each_operand(|v| {
                    let count = &mut remaining[func.resolve(v).index()];
                    *count = count.saturating_sub(1);
                });
            };
            match folding_access(func, uses, passed, &order[at + 1..end]) {
                Some(access) => folded.push((access, passed)),
                None => pass(passed),
            }
            folded.retain(|&(access, address)| {
                if access == passed {
                    pass(address);
                }
                access != passed
            });
        }
    }
    result
}

/// Sink `d = a op constant` below the remaining uses of `a` in its block when
/// `a` dies there, so `d` can take `a`'s register. `i = *pc++` then loads
/// through `pc` and increments it in place, instead of keeping both pointers
/// live and copying the new one into the loop-carried register on every back
/// edge.
fn sink_steps(
    blocks: impl Iterator<Item = keel_ir::Block>,
    result: &mut Cow<'_, Function>,
    uses: &Uses,
) {
    let uses_value = |func: &Function, inst, value| {
        let mut found = 0u32;
        func.inst_data(inst).for_each_operand(|v| {
            if func.resolve(v) == value {
                found += 1;
            }
        });
        found
    };
    // The operand a step instruction adds a constant to, shifts or masks.
    let step_operand = |func: &Function, inst| {
        let InstData::Binary { op, args } = *func.inst_data(inst) else {
            return None;
        };
        if !matches!(
            op,
            BinaryOp::Iadd
                | BinaryOp::Isub
                | BinaryOp::Ptradd
                | BinaryOp::And
                | BinaryOp::Or
                | BinaryOp::Xor
                | BinaryOp::Shl
                | BinaryOp::Ushr
                | BinaryOp::Sshr
        ) {
            return None;
        }
        let [operand, step] = args.map(|v| func.resolve(v));
        let constant = matches!(func.value_def(step), ValueDef::Result(producer, _)
            if matches!(func.inst_data(producer), InstData::Iconst { .. }));
        (constant && operand != step).then_some(operand)
    };
    let mut moved = vec![false; result.num_insts()];
    let mut flow = None;
    for block in blocks {
        let mut at = 0;
        loop {
            let order = result.block_insts(block);
            let Some(&inst) = order.get(at) else {
                break;
            };
            at += 1;
            let Some(operand) = step_operand(result, inst) else {
                continue;
            };
            if moved[inst.index()] {
                continue;
            }
            // An operand used only by its step stays.
            let total = uses.count[operand.index()];
            if total < 2 {
                continue;
            }
            // The operand must die at its last use here, before the
            // terminator.
            let end = (at + WINDOW).min(order.len() - 1);
            let mut last = None;
            if uses.block[operand.index()] == block.index() as u32 {
                let mut remaining = total - 1;
                for (i, &later) in order.iter().enumerate().take(end).skip(at) {
                    remaining = remaining.saturating_sub(uses_value(result, later, operand));
                    if remaining == 0 {
                        last = Some(i);
                        break;
                    }
                }
            } else if order.len() - at <= WINDOW
                && uses_value(result, order[order.len() - 1], operand) == 0
            {
                last = (at..end).rfind(|&i| uses_value(result, order[i], operand) != 0);
                if last.is_some() {
                    let (cfg, dom) = flow.get_or_insert_with(|| {
                        let cfg = ControlFlowGraph::compute(result);
                        let dom = DominatorTree::compute(result, &cfg);
                        (cfg, dom)
                    });
                    if !ends_in(result, cfg, dom, block, operand) {
                        continue;
                    }
                }
            }
            let Some(last) = last else {
                continue;
            };
            // Two steps from one operand would each sink below the other.
            if step_operand(result, order[last]) == Some(operand) {
                continue;
            }
            // Nothing before the new position may need the result.
            let output = result.first_result(inst);
            if order[at..=last]
                .iter()
                .any(|&later| uses_value(result, later, output) != 0)
            {
                continue;
            }
            let next = order[last + 1];
            let facts = result.inst_facts(inst).copied();
            moved[inst.index()] = true;
            let output = result.to_mut();
            output.move_inst(inst, InsertPoint::Before(next));
            if let Some(facts) = facts {
                output
                    .set_inst_facts(inst, facts)
                    .expect("unchanged scheduled instruction facts remain valid");
            }
            // Another instruction now sits at the old position.
            at -= 1;
        }
    }
}

/// Whether no path from the end of `block` reads `value` before defining it
/// again. A path to another use stays in blocks that the definition
/// dominates, so only such successors can carry the value.
fn ends_in(
    func: &Function,
    cfg: &ControlFlowGraph,
    dom: &DominatorTree,
    block: Block,
    value: Value,
) -> bool {
    let home = match func.value_def(value) {
        ValueDef::Param(home, _) => home,
        ValueDef::Result(inst, _) => func.inst_block(inst),
        ValueDef::Alias(_) => return false,
    };
    dom.is_reachable(block)
        && cfg
            .succs(block)
            .iter()
            .all(|&next| next == home || !dom.dominates(home, next))
}

fn eligible(func: &Function) -> bool {
    if func.sig.returns_twice
        || func.personality.is_some()
        || func.debug_loc.is_some()
        || !func.debug_vars.is_empty()
    {
        return false;
    }
    let policy = keel_ir::FunctionPolicy::resolve(&func.attrs);
    if policy.is_err()
        || policy.ok().and_then(|p| p.level).is_some_and(|level| {
            matches!(
                level,
                FunctionOptLevel::None | FunctionOptLevel::Fast | FunctionOptLevel::Size
            )
        })
    {
        return false;
    }
    !func.layout_insts().any(|(_, inst)| {
        func.inst_loc(inst).is_some()
            || matches!(
                func.inst_data(inst),
                InstData::InlineAsm { .. }
                    | InstData::X86RflagsRegion { .. }
                    | InstData::Invoke { .. }
                    | InstData::LandingPad { .. }
            )
            || (matches!(func.inst_data(inst), InstData::Intrinsic { id, .. }
                if !matches!(id, keel_ir::Intrinsic::Memcpy | keel_ir::Intrinsic::Memmove
                    | keel_ir::Intrinsic::Memset | keel_ir::Intrinsic::Memcmp
                    | keel_ir::Intrinsic::StackAlloc))
                && !func.inst_data(inst).is_lifetime_marker())
            || crate::lowering::returns_twice(func, func.inst_data(inst))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const SOURCE: &str = "decl @sink(ptr)\nfunc @f(ptr) -> i64 {\nblock0(v0: ptr):\n v1 = load.i64 v0\n v2 = load.i64 v0\n v3 = load.i64 v0\n call @sink(v0)\n v4 = iadd v1, v2\n v5 = iadd v4, v3\n return v5\n}";

    #[test]
    fn reduction_moves_between_loads_and_before_call() {
        let module = keel_ir::parse(SOURCE).unwrap();
        let func = &module.functions[0];
        let output = prepare(func, true);
        assert!(matches!(output, Cow::Owned(_)));
        let block = func.entry_block().unwrap();
        let old = func.block_insts(block);
        assert_eq!(
            output.block_insts(block),
            &[old[0], old[1], old[4], old[2], old[5], old[3], old[6]]
        );
        let mut verified = module.clone();
        verified.functions[0] = output.clone().into_owned();
        keel_ir::verify_module(&verified).unwrap();
        assert!(matches!(prepare(&output, true), Cow::Borrowed(_)));
        assert!(matches!(prepare(func, false), Cow::Borrowed(_)));
        // The borrowed original remains unchanged.
        assert_eq!(func.block_insts(block)[3], old[3]);
    }

    #[test]
    fn returns_twice_and_source_locations_are_boundaries() {
        let mut module = keel_ir::parse(SOURCE).unwrap();
        let f = &mut module.functions[0];
        let first = f.block_insts(f.entry_block().unwrap())[0];
        f.set_inst_loc(
            first,
            Some(keel_ir::SourceLoc {
                file: keel_ir::SourceFile::new(0),
                line: 1,
                col: 1,
                scope: None,
            }),
        );
        assert!(matches!(prepare(f, true), Cow::Borrowed(_)));
        f.set_inst_loc(first, None);
        f.sig.returns_twice = true;
        assert!(matches!(prepare(f, true), Cow::Borrowed(_)));
    }

    #[test]
    fn step_sinks_below_the_last_use_of_a_dying_operand() {
        let module = keel_ir::parse("func @f(ptr) -> i32 {\nblock0(v0:ptr):\n jump block1(v0)\nblock1(v1:ptr):\n v2 = iconst.i64 4\n v3 = ptradd v1, v2\n v4 = load.i32 v1\n v5 = iconst.i32 0\n v6 = icmp.eq v4, v5\n brif v6, block2, block1(v3)\nblock2:\n return v4\n}").unwrap();
        let func = &module.functions[0];
        let output = prepare(func, true);
        let block = func.blocks().nth(1).unwrap();
        let old = func.block_insts(block);
        assert_eq!(
            output.block_insts(block),
            &[old[0], old[2], old[1], old[3], old[4], old[5]]
        );
        let mut verified = module.clone();
        verified.functions[0] = output.clone().into_owned();
        keel_ir::verify_module(&verified).unwrap();
        assert!(matches!(prepare(&output, true), Cow::Borrowed(_)));
        // A pointer that is still live after the block keeps its order.
        let live = keel_ir::parse("func @f(ptr) -> ptr {\nblock0(v0:ptr):\n v1 = iconst.i64 4\n v2 = ptradd v0, v1\n v3 = load.i32 v0\n store v3, v2\n return v0\n}").unwrap();
        assert!(matches!(
            prepare(&live.functions[0], true),
            Cow::Borrowed(_)
        ));
        // Two steps from one dying operand keep their order.
        let pair = keel_ir::parse("func @f(i64) -> i64 {\nblock0(v0:i64):\n v1 = iconst.i64 1\n v2 = iadd v0, v1\n v3 = iconst.i64 2\n v4 = iadd v0, v3\n v5 = imul v2, v4\n return v5\n}").unwrap();
        assert!(matches!(
            prepare(&pair.functions[0], true),
            Cow::Borrowed(_)
        ));
    }

    /// The position of each instruction of `block` after scheduling, by its
    /// position before.
    fn order(func: &Function, block: usize) -> Vec<usize> {
        let block = func.blocks().nth(block).unwrap();
        let old = func.block_insts(block);
        prepare(func, true)
            .block_insts(block)
            .iter()
            .map(|inst| old.iter().position(|o| o == inst).unwrap())
            .collect()
    }

    #[test]
    fn a_step_sinks_when_its_input_ends_in_the_block_but_is_used_elsewhere() {
        // An interpreter's handler. The cold arm of block1 also reads `v2`,
        // but the dispatch block2 returns to does not see it, unless the
        // branch goes to block3, which stores through it again.
        let source = |next: &str| {
            format!(
                "decl @cold(ptr)\nfunc @f(ptr, i64) -> ptr {{\nblock0(v0:ptr, v1:i64):\n v9 = intrinsic stack_alloc(v1)\n jump block1(v0, v1)\nblock1(v2:ptr, v3:i64):\n brif v3, block2, block4\nblock2:\n v4 = iconst.i64 8\n v5 = ptradd v2, v4\n v6 = load.i64 v2\n {next}\nblock3:\n store v6, v2\n return v5\nblock4:\n call @cold(v2)\n return v2\n}}"
            )
        };
        let ends = keel_ir::parse(&source("brif v6, block1(v5, v6), block1(v9, v6)")).unwrap();
        assert_eq!(order(&ends.functions[0], 2), [0, 2, 1, 3]);
        let lives = keel_ir::parse(&source("brif v6, block1(v5, v6), block3")).unwrap();
        assert_eq!(order(&lives.functions[0], 2), [0, 1, 2, 3]);
    }

    #[test]
    fn a_value_carried_around_a_back_edge_is_not_killed_by_its_last_use() {
        let source = |body: &str| {
            format!(
                "func @f(ptr, i64, i64) -> i64 {{\nblock0(v0:ptr, v1:i64, v2:i64):\n jump block1(v2)\nblock1(v3:i64):\n{body} v8 = icmp.ult v7, v1\n brif v8, block1(v7), block2\nblock2:\n return v7\n}}"
            )
        };
        // `v2` is read again in the next iteration, so adding it early only
        // makes `v7` overlap `v3`.
        let carried = keel_ir::parse(&source(
            " v4 = load.i64 v0\n v5 = load.i64 v0\n v6 = iadd v2, v3\n v7 = iadd v6, v5\n",
        ))
        .unwrap();
        assert_eq!(order(&carried.functions[0], 1), [0, 1, 2, 3, 4, 5]);
        // An operand that this iteration defined does end at the addition.
        let local = keel_ir::parse(&source(
            " v4 = load.i64 v0\n v5 = load.i64 v0\n v6 = iadd v4, v3\n v7 = iadd v6, v5\n",
        ))
        .unwrap();
        assert_eq!(order(&local.functions[0], 1), [0, 2, 1, 3, 4, 5]);
        // So does one defined in an enclosing block of the same loop, here
        // the header of an inner loop whose latch uses it.
        let nested = keel_ir::parse(
            "func @f(ptr, i64) -> i64 {\nblock0(v0:ptr, v1:i64):\n jump block1(v1)\nblock1(v2:i64):\n v3 = load.i64 v0\n brif v3, block2, block3\nblock2:\n v4 = load.i64 v0\n v5 = load.i64 v0\n v6 = iadd v3, v4\n v7 = iadd v6, v5\n brif v7, block1(v7), block3\nblock3:\n return v2\n}",
        )
        .unwrap();
        assert_eq!(order(&nested.functions[0], 2), [0, 2, 1, 3, 4]);
        // Outside every loop the count is unchanged.
        let straight = keel_ir::parse(
            "func @f(ptr, i64, i64) -> i64 {\nblock0(v0:ptr, v1:i64, v2:i64):\n jump block1\nblock1:\n v4 = load.i64 v0\n v5 = load.i64 v0\n v6 = iadd v2, v1\n v7 = iadd v6, v5\n v8 = iadd v7, v4\n return v8\n}",
        )
        .unwrap();
        assert_eq!(order(&straight.functions[0], 1), [2, 0, 1, 3, 4, 5]);
    }

    #[test]
    fn an_address_folded_into_its_access_keeps_its_operands_in_use() {
        // The store reads `v1` through the folded address, so `v1` does not
        // end at the addition and the addition stays below the store.
        let folded = keel_ir::parse(
            "func @f(ptr, i64, i64) -> i64 {\nblock0(v0:ptr, v1:i64, v2:i64):\n v3 = ptradd v0, v1\n v4 = load.i64 v3\n v5 = iadd v1, v2\n v6 = iadd v5, v4\n return v6\n}",
        )
        .unwrap();
        assert!(matches!(
            prepare(&folded.functions[0], true),
            Cow::Borrowed(_)
        ));
        // An address with a second user is computed into a register, which
        // ends `v1` at the address computation.
        let shared = keel_ir::parse(
            "func @f(ptr, i64, i64) -> i64 {\nblock0(v0:ptr, v1:i64, v2:i64):\n v3 = ptradd v0, v1\n v4 = load.i64 v3\n v5 = iadd v1, v2\n v6 = iadd v5, v4\n store v6, v3\n return v6\n}",
        )
        .unwrap();
        assert_eq!(order(&shared.functions[0], 0), [0, 2, 1, 3, 4, 5]);
    }

    #[test]
    fn repeated_input_is_one_live_value_and_does_not_trigger_motion() {
        let module = keel_ir::parse("decl @sink(ptr)\nfunc @f(ptr) -> i64 {\nblock0(v0:ptr):\n v1 = load.i64 v0\n call @sink(v0)\n v2 = iadd v1, v1\n return v2\n}").unwrap();
        assert!(matches!(
            prepare(&module.functions[0], true),
            Cow::Borrowed(_)
        ));
    }
}
