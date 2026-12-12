//! Moves constants that take several instructions out of loops.
//!
//! The optimizer gives each block its own copy of a constant, which assumes
//! that building one is cheap. A `double` takes up to five instructions here.
use std::borrow::Cow;

use keel_ir::dominators::{ControlFlowGraph, DominatorTree};
use keel_ir::fxhash::FxHashMap;
use keel_ir::loops::LoopInfo;
use keel_ir::{Block, Function, FunctionOptLevel, InsertPoint, Inst, InstData, Type};

/// The constant's type and bits, if building it takes several instructions.
fn long_constant(data: &InstData) -> Option<(Type, u64)> {
    match *data {
        InstData::Fconst { ty, bits } => {
            let value = match ty {
                Type::F32 => f64::from(f32::from_bits(bits as u32)),
                Type::F64 => f64::from_bits(bits),
                _ => return None,
            };
            if bits == 0 || super::fmov_imm8(value).is_some() {
                return None;
            }
            // A non-immediate float needs a move and a register transfer.
            Some((ty, bits))
        }
        InstData::Iconst {
            ty: ty @ (Type::I32 | Type::I64),
            imm,
        } => {
            let plan = super::constant_plan::Plan::new(imm as u64, ty == Type::I64);
            plan.patches().next().map(|_| (ty, imm as u64))
        }
        _ => None,
    }
}

/// The most constants that can wait in one block for the loops after it. More
/// than the registers hold would spill, and their live ranges would cross every
/// loop in between.
const LIMIT: usize = 64;

/// Computes each long constant that every iteration of a call-free loop needs
/// before the loop. Equal constants of one block share a value.
pub(super) fn hoist(func: Cow<'_, Function>, enabled: bool) -> Cow<'_, Function> {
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
        // The dominator can be in an earlier loop of the same depth.
        let depth = loops.depth(natural.header);
        let outside = std::iter::successors(dom.idom(natural.header), |&b| dom.idom(b))
            .find(|&b| loops.depth(b) < depth);
        let Some(outside) = outside else {
            continue;
        };
        let every_iteration = |&block: &Block| {
            constants.contains_key(&block)
                && natural.latches.iter().all(|&l| dom.dominates(block, l))
        };
        let from: Vec<Block> = natural
            .blocks
            .iter()
            .copied()
            .filter(every_iteration)
            .collect();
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

#[cfg(test)]
mod tests {
    use super::*;
    use keel_ir::EntityRef;

    const LOOP: &str = "decl @sink(f64)
func @f(ptr, i64) -> f64 {
block0(v0: ptr, v1: i64):
 v2 = fconst.f64 0x3ffd47ae3f2dd4d4
 v3 = fconst.f64 0x3ff0000000000000
 jump block1(v1, v3)
block1(v4: i64, v5: f64):
 v6 = fconst.f64 0x3ffd47ae3f2dd4d4
 v7 = fmul v5, v6
 v8 = iconst.i64 305419896
 v9 = icmp.ult v4, v8
 brif v9, block2, block3
block2:
 v10 = fconst.f64 0x400921f9f01b866e
 v11 = fadd v7, v10
 CALL
 jump block3
block3:
 v12 = iconst.i64 1
 v13 = isub v4, v12
 v14 = icmp.ne v13, v12
 brif v14, block1(v13, v7), block4
block4:
 return v7
}";

    fn parse(source: &str) -> Function {
        let module = keel_ir::parse(source).unwrap_or_else(|e| panic!("{e:?}"));
        keel_ir::verify_module(&module).unwrap();
        module.functions[0].clone()
    }

    #[test]
    fn constants_of_every_iteration_leave_a_call_free_loop() {
        let func = parse(&LOOP.replace("CALL", ""));
        let output = hoist(Cow::Borrowed(&func), true);
        let long = |block| {
            let insts = output.block_insts(Block::new(block)).iter();
            insts
                .filter(|&&i| long_constant(output.inst_data(i)).is_some())
                .count()
        };
        // The multiplier joins its equal outside the loop. The conditional
        // addend stays.
        assert_eq!([0, 1, 2, 3].map(long), [2, 0, 1, 0]);
        assert!(matches!(
            hoist(Cow::Borrowed(&func), false),
            Cow::Borrowed(_)
        ));
        let calls = parse(&LOOP.replace("CALL", "call @sink(v11)"));
        assert!(matches!(
            hoist(Cow::Borrowed(&calls), true),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn hoisted_materialization_does_not_move_source_stops() {
        let mut func = parse(&LOOP.replace("CALL", ""));
        let point = keel_ir::SourceLoc {
            file: keel_ir::SourceFile::new(0),
            line: 3,
            col: 7,
            scope: None,
        };
        func.debug_loc = Some(point);
        let [before, constant, after] = [1, 2, 3].map(|i| func.block_insts(Block::new(1))[i]);
        for inst in [before, constant, after] {
            func.set_inst_loc(inst, Some(point));
        }
        let moved = hoist(Cow::Borrowed(&func), true);
        assert_eq!(moved.inst_block(constant), Block::new(0));
        assert_eq!(moved.inst_loc(constant), None);
        for inst in [before, after] {
            assert_eq!(moved.inst_loc(inst), Some(point));
        }
        for (inst, loc) in [
            (before, Some(keel_ir::SourceLoc { col: 6, ..point })),
            (after, Some(keel_ir::SourceLoc { line: 4, ..point })),
            (constant, None),
        ] {
            func.set_inst_loc(inst, loc);
            assert!(matches!(
                hoist(Cow::Borrowed(&func), true),
                Cow::Borrowed(_)
            ));
            func.set_inst_loc(inst, Some(point));
        }
    }

    #[test]
    fn constants_of_many_loops_do_not_all_wait_in_one_block() {
        let loops = 2 * LIMIT;
        let mut source = String::from(
            "func @f(i64, f64) -> f64 {\nblock0(v0: i64, v1: f64):\n jump block1(v0, v1)\n",
        );
        for block in 1..=loops {
            let [count, sum, one, rest, factor, product, more] =
                std::array::from_fn(|i| format!("v{}", 7 * block + i));
            let bits = 0x3ffd_47ae_3f2d_d4d4_u64 + block as u64;
            source += &format!(
                "block{block}({count}: i64, {sum}: f64):
 {one} = iconst.i64 1
 {rest} = isub {count}, {one}
 {factor} = fconst.f64 {bits:#x}
 {product} = fmul {sum}, {factor}
 {more} = icmp.ne {rest}, {one}
 brif {more}, block{block}({rest}, {product}), block{}({rest}, {product})\n",
                block + 1,
            );
        }
        source += &format!("block{}(v2: i64, v3: f64):\n return v3\n}}", loops + 1);
        let func = parse(&source);
        let output = hoist(Cow::Borrowed(&func), true);
        let entry = output.entry_block().unwrap();
        assert_eq!(output.block_insts(entry).len(), LIMIT + 1);
    }
}
