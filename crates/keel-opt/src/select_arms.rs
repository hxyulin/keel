//! Replace a branch around cheap arms with selects.
//!
//! An arm is a private block that only computes join arguments. The pass
//! walks the blocks once from the last to the first, so a nested conditional
//! becomes straight-line code before the conditional around it is considered.
//! `if-convert` covers larger shapes and needs whole-function analyses.
use crate::VectorTarget;
use crate::if_convert::{selects, speculatable};
use crate::ir_match::word_or_pointer;
use crate::scratch::Scratch;
use keel_ir::{
    Block, BlockCall, EntityRef, Function, InsertPoint, Inst, InstData, Type, Value, ValueDef,
};

/// Join arguments that may differ between the arms.
const SELECTS: usize = 2;
/// Instructions of both arms together that now always run. Constants cost
/// little, and a compare becomes the flags of the select that reads it.
const WORK: usize = 1;

pub(crate) fn run(f: &mut Function, target: VectorTarget) -> bool {
    let mut edges = Scratch::filled(f.num_blocks(), 0u32);
    if let Some(entry) = f.entry_block() {
        edges[entry.index()] = 1;
    }
    for block in f.blocks() {
        if let Some(&term) = f.block_insts(block).last() {
            for dest in f.inst_data(term).branch_dests() {
                edges[dest.block.index()] += 1;
            }
        }
    }
    let mut blocks: Scratch<Block> = Scratch::new();
    blocks.extend(f.blocks());
    // Emptied blocks leave the layout together at the end.
    let mut dead: Scratch<Block> = Scratch::new();
    let mut changed = false;
    for &head in blocks.iter().rev() {
        while let Some([yes, no]) = find(f, head, &edges, target) {
            let &term = f.block_insts(head).last().expect("a branch");
            let InstData::Brif { cond, .. } = *f.inst_data(term) else {
                unreachable!("a conditional branch")
            };
            let position = arm_position(f, head, term, cond, [&yes, &no]);
            for arm in [&yes, &no] {
                if let Some(block) = arm.block {
                    for &inst in &arm.body {
                        f.move_inst(inst, InsertPoint::Before(position));
                    }
                    dead.push(block);
                    edges[block.index()] = 0;
                }
            }
            let args = selects(f, term, cond, &yes.join.args, &no.join.args);
            let join = yes.join.block;
            // Only an unreachable loop passes the join its own parameter.
            let own = |arg| f.block_params(join).contains(arg);
            if edges[join.index()] == 2 && !args.iter().any(own) {
                for (&param, &arg) in f.block_params(join).to_vec().iter().zip(&args) {
                    f.replace_all_uses(param, arg);
                }
                f.remove_inst(term);
                f.move_insts_to_end(join, 0, head);
                edges[join.index()] = 0;
                dead.push(join);
            } else {
                let dest = BlockCall { block: join, args };
                f.replace_inst(term, InstData::Jump { dest });
                edges[join.index()] -= 1;
            }
            changed = true;
        }
    }
    f.remove_blocks(&dead);
    changed
}

/// Where the arm instructions go. A compare stays next to its selects, so the
/// backend can select on its flags, unless an arm reads its result.
fn arm_position(f: &Function, head: Block, term: Inst, cond: Value, arms: [&Arm; 2]) -> Inst {
    let cond = f.resolve(cond);
    let mut read = false;
    for &inst in arms.iter().flat_map(|arm| &arm.body) {
        f.inst_data(inst)
            .for_each_operand(|v| read |= f.resolve(v) == cond);
    }
    match *f.block_insts(head) {
        [.., compare, _]
            if matches!(
                f.inst_data(compare),
                InstData::Icmp { .. } | InstData::Fcmp { .. }
            ) && f.first_result(compare) == cond
                && !read =>
        {
            compare
        }
        _ => term,
    }
}

struct Arm {
    /// The block to remove, or `None` for an edge straight to the join.
    block: Option<Block>,
    body: Vec<Inst>,
    join: BlockCall,
}

/// The arms of the branch at the end of `head`, when selects can replace it.
fn find(f: &Function, head: Block, edges: &[u32], target: VectorTarget) -> Option<[Arm; 2]> {
    let &term = f.block_insts(head).last()?;
    let InstData::Brif { cond, dests } = f.inst_data(term) else {
        return None;
    };
    let [yes, no] = &**dests;
    let direct = |dest: &BlockCall| Arm {
        block: None,
        body: Vec::new(),
        join: dest.clone(),
    };
    let arms = match [yes, no].map(|dest| arm(f, dest, edges)) {
        [Some(a), Some(b)] if a.join.block == b.join.block => [a, b],
        [Some(a), _] if a.join.block == no.block => [a, direct(no)],
        [_, Some(b)] if b.join.block == yes.block => [direct(yes), b],
        _ if yes.block == no.block => [direct(yes), direct(no)],
        _ => return None,
    };
    let work = arms.iter().flat_map(|arm| &arm.body).filter(|&&i| {
        !matches!(
            f.inst_data(i),
            InstData::Iconst { .. }
                | InstData::Fconst { .. }
                | InstData::Icmp { .. }
                | InstData::Fcmp { .. }
        )
    });
    let [a, b] = [&arms[0].join, &arms[1].join];
    let differing = a
        .args
        .iter()
        .zip(&b.args)
        .filter(|&(&a, &b)| f.resolve(a) != f.resolve(b))
        .count();
    (a.block != head
        && work.count() <= WORK
        && differing <= SELECTS
        && f.block_params(a.block).iter().all(|&v| {
            let ty = f.value_type(v);
            f.resolve(v) == v && (word_or_pointer(ty) || float_select(f, *cond, ty, target))
        }))
    .then_some(arms)
}

/// A float instruction that cannot raise an exception other than for a
/// signaling NaN.
fn quiet_float(f: &Function, i: Inst) -> bool {
    let float = |v| matches!(f.value_type(f.resolve(v)), Type::F32 | Type::F64);
    match *f.inst_data(i) {
        InstData::Fconst { .. } | InstData::Select { .. } => float(f.first_result(i)),
        InstData::Fcmp { args, .. } => float(args[0]),
        _ => false,
    }
}

/// Whether the target selects a float of type `ty` on `cond` without a branch.
fn float_select(f: &Function, cond: Value, ty: Type, target: VectorTarget) -> bool {
    matches!(ty, Type::F32 | Type::F64)
        && match target {
            VectorTarget::Aarch64Neon => true,
            // The comparison has to produce a mask of the same width.
            VectorTarget::X86Sse2 => {
                let ValueDef::Result(compare, _) = f.value_def(f.resolve(cond)) else {
                    return false;
                };
                matches!(
                    *f.inst_data(compare),
                    InstData::Fcmp { args, .. } if f.value_type(f.resolve(args[0])) == ty
                )
            }
            VectorTarget::Portable => false,
        }
}

fn arm(f: &Function, dest: &BlockCall, edges: &[u32]) -> Option<Arm> {
    let block = dest.block;
    if edges[block.index()] != 1 || !f.block_params(block).is_empty() {
        return None;
    }
    let (&term, body) = f.block_insts(block).split_last()?;
    let InstData::Jump { dest: join } = f.inst_data(term) else {
        return None;
    };
    let cheap = body.len() <= SELECTS + 2 * WORK
        && body.iter().all(|&i| {
            (speculatable(f, i) || quiet_float(f, i))
                && f.inst_results(i).iter().all(|&v| f.resolve(v) == v)
        });
    (cheap && join.block != block).then(|| Arm {
        block: Some(block),
        body: body.to_vec(),
        join: join.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_ir_interp::{Interpreter, Val};

    /// Clamps its argument to 0..=255 in two steps, the second nested.
    const CLAMP: &str = "func @run(i32) -> i32 {
        block0(v0: i32):
            v1 = iconst.i32 0
            v2 = icmp.slt v0, v1
            brif v2, block1, block2
        block1:
            v3 = iconst.i32 0
            jump block5(v3)
        block2:
            v4 = iconst.i32 255
            v5 = icmp.sgt v0, v4
            brif v5, block3, block4(v0)
        block3:
            v6 = iconst.i32 255
            jump block4(v6)
        block4(v7: i32):
            jump block5(v7)
        block5(v8: i32):
            return v8
        }";

    #[test]
    fn selects_replace_nested_arms_and_agree() {
        let before = keel_ir::parse(CLAMP).unwrap();
        let mut after = before.clone();
        assert!(run(&mut after.functions[0], VectorTarget::Portable));
        assert_eq!(after.functions[0].blocks().count(), 1);
        keel_ir::verify_module(&after).unwrap();
        for x in [i32::MIN, -1, 0, 1, 254, 255, 256, i32::MAX] {
            let [old, new] =
                [&before, &after].map(|m| Interpreter::new(m).call("run", &[Val::I32(x as _)]));
            assert_eq!(old, new, "{x}");
        }
    }

    #[test]
    fn float_joins_follow_the_target() {
        use VectorTarget::*;
        let mask = "func @run(f64, f64, i32) -> f64 {
        block0(v0: f64, v1: f64, v2: i32):
            v3 = fcmp.lt v0, v1
            brif v3, block1(v0), block1(v1)
        block1(v4: f64):
            return v4
        }";
        let flag = mask.replace("fcmp.lt v0, v1", "icmp.eq v2, v2");
        for (source, target, converts) in [
            (mask, Aarch64Neon, true),
            (mask, X86Sse2, true),
            (mask, Portable, false),
            (&flag, Aarch64Neon, true),
            (&flag, X86Sse2, false),
        ] {
            let mut module = keel_ir::parse(source).unwrap();
            assert_eq!(
                run(&mut module.functions[0], target),
                converts,
                "{target:?} {source}"
            );
            keel_ir::verify_module(&module).unwrap();
        }
    }

    #[test]
    fn an_arm_that_reads_the_condition_stays_after_it() {
        let source = "func @run(i32, i32) -> i32 {
        block0(v0: i32, v1: i32):
            v2 = icmp.slt v0, v1
            brif v2, block1, block2(v0)
        block1:
            v3 = select v2, v1, v0
            jump block2(v3)
        block2(v4: i32):
            return v4
        }";
        let mut module = keel_ir::parse(source).unwrap();
        assert!(run(&mut module.functions[0], VectorTarget::Portable));
        keel_ir::verify_module(&module).unwrap();
    }

    #[test]
    fn work_and_shared_arms_stay_branches() {
        let source = "func @run(i32, ptr) -> i32 {
        block0(v0: i32, v1: ptr):
            v2 = iconst.i32 7
            v3 = icmp.slt v0, v2
            brif v3, block1, block2(v0)
        block1:
            v4 = iconst.i32 5
            jump block2(v4)
        block2(v5: i32):
            return v5
        }";
        for (from, to, converts) in [
            ("", "", true),
            ("v4 = iconst.i32 5", "v4 = iadd v0, v2", true),
            (
                "v4 = iconst.i32 5",
                "v6 = iadd v0, v2\n v4 = imul v6, v0",
                false,
            ),
            ("v4 = iconst.i32 5", "v4 = load.i32 v1", false),
            ("v4 = iconst.i32 5", "v4 = sdiv v2, v0", false),
            (
                "block2(v0)\n",
                "block3\n block3:\n brif v3, block1, block2(v0)\n",
                false,
            ),
        ] {
            let mut module = keel_ir::parse(&source.replacen(from, to, 1)).unwrap();
            assert_eq!(
                run(&mut module.functions[0], VectorTarget::Portable),
                converts,
                "{to}"
            );
            keel_ir::verify_module(&module).unwrap();
        }
    }
}
