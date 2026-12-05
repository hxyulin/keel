//! Bounded scheduling of pure integer operations before target covers form.
//! Memory operations retain their order. Moving a ready reduction earlier can
//! shorten its inputs' live ranges across a load or call without moving either.
use std::borrow::Cow;

use keel_ir::{EntityRef, Function, FunctionOptLevel, InsertPoint, InstData, Value, ValueDef};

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
    match reduce(func, uses.count.clone()) {
        Cow::Borrowed(func) => sink_steps(func, &uses),
        Cow::Owned(func) => {
            if let Cow::Owned(sunk) = sink_steps(&func, &uses) {
                return Cow::Owned(sunk);
            }
            Cow::Owned(func)
        }
    }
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

/// Move a ready reduction earlier when that lowers the number of live values.
/// `remaining` starts as each value's use count.
fn reduce(func: &Function, mut remaining: Vec<u32>) -> Cow<'_, Function> {
    let mut result = Cow::Borrowed(func);
    // Positions are block-local and refreshed before each block. Definitions
    // outside the current block are already available on every reachable path.
    let mut positions = vec![usize::MAX; func.num_insts()];
    for block in func.blocks() {
        let mut order = func.block_insts(block).to_vec();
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
                let killed = if operands[0] == operands[1] {
                    usize::from(remaining[operands[0].index()] == 2)
                } else {
                    operands
                        .iter()
                        .filter(|v| remaining[v.index()] == 1)
                        .count()
                };
                let produced = usize::from(remaining[func.first_result(inst).index()] != 0);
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
            func.inst_data(order[at]).for_each_operand(|v| {
                let count = &mut remaining[func.resolve(v).index()];
                *count = count.saturating_sub(1);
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
fn sink_steps<'f>(func: &'f Function, uses: &Uses) -> Cow<'f, Function> {
    use keel_ir::BinaryOp;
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
    let mut result = Cow::Borrowed(func);
    let mut moved = vec![false; func.num_insts()];
    for block in func.blocks() {
        let mut at = 0;
        loop {
            let order = result.block_insts(block);
            let Some(&inst) = order.get(at) else {
                break;
            };
            at += 1;
            let Some(operand) = step_operand(&result, inst) else {
                continue;
            };
            if moved[inst.index()] {
                continue;
            }
            // An operand used only by its step, or past this block, stays.
            let total = uses.count[operand.index()];
            if total < 2 || uses.block[operand.index()] != block.index() as u32 {
                continue;
            }
            // The operand must die at its last use here, before the
            // terminator.
            let end = (at + WINDOW).min(order.len() - 1);
            let mut remaining = total - 1;
            let mut last = None;
            for (i, &later) in order.iter().enumerate().take(end).skip(at) {
                remaining = remaining.saturating_sub(uses_value(&result, later, operand));
                if remaining == 0 {
                    last = Some(i);
                    break;
                }
            }
            let Some(last) = last else {
                continue;
            };
            // Two steps from one operand would each sink below the other.
            if step_operand(&result, order[last]) == Some(operand) {
                continue;
            }
            // Nothing before the new position may need the result.
            let output = result.first_result(inst);
            if order[at..=last]
                .iter()
                .any(|&later| uses_value(&result, later, output) != 0)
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
    result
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
                    | keel_ir::Intrinsic::Memset | keel_ir::Intrinsic::Memcmp))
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

    #[test]
    fn repeated_input_is_one_live_value_and_does_not_trigger_motion() {
        let module = keel_ir::parse("decl @sink(ptr)\nfunc @f(ptr) -> i64 {\nblock0(v0:ptr):\n v1 = load.i64 v0\n call @sink(v0)\n v2 = iadd v1, v1\n return v2\n}").unwrap();
        assert!(matches!(
            prepare(&module.functions[0], true),
            Cow::Borrowed(_)
        ));
    }
}
