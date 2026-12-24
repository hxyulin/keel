//! Replace a branch around cheap arms with selects.
//!
//! An arm is a private block that only computes join arguments, or a shared one
//! that only passes constants. The pass walks the blocks once from the last to
//! the first, so a nested conditional becomes straight-line code before the
//! conditional around it is considered.
//! `if-convert` covers larger shapes and needs whole-function analyses.
use crate::VectorTarget;
use crate::if_convert::{selects, speculatable};
use crate::instcombine::{FlagChoice, covering_arm};
use crate::ir_match::word_or_pointer;
use crate::scratch::Scratch;
use keel_ir::{
    Block, BlockCall, ConvertOp, EntityRef, Function, InsertPoint, Inst, InstData, Type, Value,
    ValueDef,
};

/// Join arguments that may differ between the arms.
const SELECTS: usize = 2;
/// Instructions of both arms together that now always run. Constants cost
/// little, and a compare becomes the flags of the select that reads it. A
/// narrowing and the extension of its result are one mask.
const WORK: usize = 1;
/// Instructions of an arm besides its jump.
const BODY: usize = SELECTS + 2 * WORK;
/// The edge count of a join that the blocks before it absorb at the end.
const LONG: u32 = u32::MAX;

/// A select can feed a test that folds, such as the `switch` on a three-way
/// comparison, and the folded branch can have cheap arms again. The pass
/// folds branches only: the rest of `simplify-cfg` would also merge and bypass
/// blocks that have nothing to do with a select. Functions that `select-arms`
/// leaves alone skip all of it.
pub(crate) static SELECT_ARMS_FOLD: crate::BuiltinPass = crate::BuiltinPass::new(
    "select-arms-fold",
    "replace branches around cheap arms with selects, then fold the tests that read them",
    |f, context| {
        if !run(f, context.target) {
            return false;
        }
        if crate::simplify_cfg::fold_tests(f) {
            run(f, context.target);
            crate::dce::run(f);
        }
        true
    },
);

pub(crate) fn run(f: &mut Function, target: VectorTarget) -> bool {
    let mut blocks: Scratch<Block> = Scratch::new();
    blocks.extend(f.blocks());
    run_on(f, target, &blocks)
}

/// Only consider branches at the ends of the supplied blocks.
pub(crate) fn run_on(f: &mut Function, target: VectorTarget, blocks: &[Block]) -> bool {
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
    // Emptied blocks leave the layout together at the end.
    let mut dead: Scratch<Block> = Scratch::new();
    let mut long = false;
    let mut changed = false;
    let mut unread = false;
    for &head in blocks.iter().rev() {
        while let Some([yes, no]) = find(f, head, &edges, target) {
            let &term = f.block_insts(head).last().expect("a branch");
            let InstData::Brif { cond, .. } = *f.inst_data(term) else {
                unreachable!("a conditional branch")
            };
            let position = arm_position(f, head, term, cond, [&yes, &no]);
            let mut arms = [yes, no];
            // `head` jumps to the join in place of the removed arms.
            edges[arms[0].join.block.index()] += 1;
            for arm in &mut arms {
                if let Some(block) = arm.block {
                    if edges[block.index()] > 1 {
                        arm.copy_constants(f, position);
                        edges[block.index()] -= 1;
                        continue;
                    }
                    for &inst in &arm.body {
                        f.move_inst(inst, InsertPoint::Before(position));
                    }
                    dead.push(block);
                    edges[block.index()] = 0;
                }
                edges[arm.join.block.index()] -= 1;
            }
            let [yes, no] = arms;
            let (args, folded) = choices(f, term, cond, [&yes, &no]);
            unread |= folded;
            let join = yes.join.block;
            let dest = BlockCall {
                cold: false,
                block: join,
                args,
            };
            f.replace_inst(term, InstData::Jump { dest });
            if folded {
                // They would count as work in an arm around this one.
                remove_unread(f, head, yes.body.iter().chain(&no.body));
            }
            if edges[join.index()] == 1 {
                // A long join cannot become part of an arm. Keep it for the
                // end: moving a chain of them once takes linear time.
                if f.block_insts(join).len() > BODY + 1 {
                    edges[join.index()] = LONG;
                    long = true;
                } else if absorb(f, head, join) {
                    edges[join.index()] = 0;
                    dead.push(join);
                }
            }
            changed = true;
        }
    }
    for &head in blocks.iter().filter(|_| long) {
        // A removed arm still has its jump.
        while edges[head.index()] != 0
            && let Some(&term) = f.block_insts(head).last()
            && let InstData::Jump { dest } = f.inst_data(term)
            && let join = dest.block
            && edges[join.index()] == LONG
            && absorb(f, head, join)
        {
            edges[join.index()] = 0;
            dead.push(join);
        }
    }
    f.remove_blocks(&dead);
    if unread {
        // A condition whose opposite decides now.
        crate::dce::run(f);
    }
    changed
}

/// Move the instructions of `join` into `head`, the only block that jumps to it.
fn absorb(f: &mut Function, head: Block, join: Block) -> bool {
    let &term = f.block_insts(head).last().expect("a jump");
    let InstData::Jump { dest } = f.inst_data(term).clone() else {
        unreachable!("a jump")
    };
    // Only an unreachable loop passes the join its own parameter or jumps back.
    let params = f.block_params(join).to_vec();
    if head == join
        || dest
            .args
            .iter()
            .any(|&arg| params.contains(&f.resolve(arg)))
    {
        return false;
    }
    for (&param, &arg) in params.iter().zip(&dest.args) {
        f.replace_all_uses(param, arg);
    }
    f.remove_inst(term);
    f.move_insts_to_end(join, 0, head);
    true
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
    /// The arm's block, or `None` for an edge straight to the join.
    block: Option<Block>,
    body: Vec<Inst>,
    join: BlockCall,
}

impl Arm {
    /// Replace the body, which is constants, by a copy before `position`.
    fn copy_constants(&mut self, f: &mut Function, position: Inst) {
        for inst in &mut self.body {
            let old = f.first_result(*inst);
            let data = f.inst_data(*inst).clone();
            *inst = f.insert_inst(InsertPoint::Before(position), data);
            let new = f.first_result(*inst);
            for arg in &mut self.join.args {
                if f.resolve(*arg) == old {
                    *arg = new;
                }
            }
        }
    }
}

/// The arguments that both arms pass to the join, chosen by `cond` before
/// `term`, and whether any needs no select. A choice between 0 and 1 is the
/// condition itself, and one arm may hold the result for both.
fn choices(f: &mut Function, term: Inst, cond: Value, arms: [&Arm; 2]) -> (Vec<Value>, bool) {
    let [yes, no] = arms.map(|arm| &arm.join.args);
    let mut folded = false;
    let mut chosen = Vec::with_capacity(yes.len());
    for (&a, &b) in yes.iter().zip(no) {
        let (a, b) = (f.resolve(a), f.resolve(b));
        let value = if a == b {
            a
        } else if let Some(arm) = covering_arm(f, [cond, a, b]) {
            folded = true;
            arm
        } else if let Some(flag) = FlagChoice::find(f, [cond, a, b]) {
            folded = true;
            let ty = f.value_type(a);
            flag.emit(f, term, cond, ty)
        } else {
            selects(f, term, cond, &[a], &[b])[0]
        };
        chosen.push(value);
    }
    (chosen, folded)
}

/// Remove the constants and zero extensions among `insts` that nothing reads.
/// They came from arms, so only later instructions of `head` can read them.
fn remove_unread<'a>(f: &mut Function, head: Block, insts: impl Iterator<Item = &'a Inst>) {
    for &inst in insts {
        if !matches!(
            f.inst_data(inst),
            InstData::Iconst { .. }
                | InstData::Convert {
                    op: ConvertOp::Uext,
                    ..
                }
        ) {
            continue;
        }
        let value = f.first_result(inst);
        let later = f.block_insts(head).iter().rev();
        let read = later.take_while(|&&i| i != inst).any(|&i| {
            let mut found = false;
            f.inst_data(i)
                .for_each_operand(|v| found |= f.resolve(v) == value);
            found
        });
        if !read {
            f.remove_inst(inst);
        }
    }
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
    // Copies of a shared block's constants cost what the branch saves, unless
    // the choice between them is the condition.
    let shared = |arm: &Arm| arm.block.is_some_and(|b| edges[b.index()] != 1);
    let [a, b] = [&arms[0].join.args, &arms[1].join.args];
    if arms.iter().any(shared)
        && (yes.block == no.block
            || !a.iter().zip(b).all(|(&a, &b)| {
                f.resolve(a) == f.resolve(b) || FlagChoice::find(f, [*cond, a, b]).is_some()
            }))
    {
        return None;
    }
    let work = arms.iter().flat_map(|arm| {
        arm.body.iter().filter(|&&i| {
            !matches!(
                f.inst_data(i),
                InstData::Iconst { .. }
                    | InstData::Fconst { .. }
                    | InstData::Icmp { .. }
                    | InstData::Fcmp { .. }
            ) && !extended_again(f, i, &arm.body)
                && !extends_narrowed(f, i, &arm.body)
        })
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

/// Whether `i` narrows a value that another instruction of `body` extends.
fn extended_again(f: &Function, i: Inst, body: &[Inst]) -> bool {
    let narrowing = |i| {
        matches!(
            f.inst_data(i),
            InstData::Convert {
                op: ConvertOp::Trunc,
                ..
            }
        )
    };
    narrowing(i)
        && body.iter().any(|&other| {
            matches!(
                *f.inst_data(other),
                InstData::Convert { op: ConvertOp::Uext | ConvertOp::Sext, arg, .. }
                    if f.resolve(arg) == f.first_result(i)
            )
        })
}

/// Whether `i` extends a value that another instruction of `body` narrowed.
fn extends_narrowed(f: &Function, i: Inst, body: &[Inst]) -> bool {
    matches!(
        *f.inst_data(i),
        InstData::Convert { op: ConvertOp::Uext | ConvertOp::Sext, arg, .. }
            if body.iter().any(|&other| {
                f.first_result(other) == f.resolve(arg)
                    && matches!(f.inst_data(other), InstData::Convert { op: ConvertOp::Trunc, .. })
            })
    )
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
    if edges[block.index()] == LONG || !f.block_params(block).is_empty() {
        return None;
    }
    let (&term, body) = f.block_insts(block).split_last()?;
    // Another branch still needs a shared block. Only constants are copied.
    if edges[block.index()] != 1
        && !body
            .iter()
            .all(|&i| matches!(f.inst_data(i), InstData::Iconst { .. }))
    {
        return None;
    }
    let InstData::Jump { dest: join } = f.inst_data(term) else {
        return None;
    };
    let cheap = body.len() <= BODY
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

    /// `x + y` stands for both arms only where it is the arm for other x than
    /// zero.
    #[test]
    fn an_arm_that_covers_the_other_one_agrees_on_either_side() {
        for (cc, yes, no, covers) in [
            ("ne", "v4", "v1", true),
            ("ne", "v1", "v4", false),
            ("eq", "v1", "v4", true),
            ("eq", "v4", "v1", false),
        ] {
            let sum = "v4 = iadd v1, v0\n";
            let body = |arm| if arm == "v4" { sum } else { "" };
            let source = format!(
                "func @run(i32, i32) -> i32 {{
                block0(v0: i32, v1: i32):
                    v2 = iconst.i32 0
                    v3 = icmp.{cc} v0, v2
                    brif v3, block1, block2
                block1:
                    {}jump block3({yes})
                block2:
                    {}jump block3({no})
                block3(v5: i32):
                    return v5
                }}",
                body(yes),
                body(no),
            );
            let before = keel_ir::parse(&source).unwrap();
            let mut after = before.clone();
            assert!(run(&mut after.functions[0], VectorTarget::Portable));
            keel_ir::verify_module(&after).unwrap();
            assert_eq!(!after.to_string().contains("select"), covers, "{after}");
            for x in [0, 1, 5, u32::MAX] {
                let args = [Val::I32(x), Val::I32(7)];
                let [old, new] = [&before, &after].map(|m| Interpreter::new(m).call("run", &args));
                assert_eq!(old, new, "{x} in {source}");
            }
        }
    }

    #[test]
    fn a_chain_of_long_joins_becomes_one_block() {
        let mut source = String::from("func @run(i32) -> i32 {\nblock0(v0: i32):\n");
        for n in 0..4 {
            let (param, join, v) = (10 * n, n + 1, 10 * n + 1);
            let next = 10 * (n + 1);
            source += &format!("v{v} = iconst.i32 {n}\n");
            source += &format!("v{} = icmp.slt v{param}, v{v}\n", v + 1);
            source += &format!(
                "brif v{}, block{join}(v{v}), block{join}(v{param})\n",
                v + 1
            );
            source += &format!("block{join}(v{}: i32):\n", v + 2);
            source += &format!("v{} = imul v{}, v{}\n", v + 3, v + 2, v + 2);
            source += &format!("v{} = isub v{}, v{}\n", v + 4, v + 3, v + 2);
            source += &format!("v{} = xor v{}, v{}\n", v + 5, v + 4, v + 2);
            source += &format!("v{} = iadd v{}, v{}\n", v + 6, v + 5, v + 2);
            source += &format!("v{next} = isub v{}, v{}\n", v + 6, v + 3);
        }
        source += "return v40\n}";
        let before = keel_ir::parse(&source).unwrap();
        let mut after = before.clone();
        assert!(run(&mut after.functions[0], VectorTarget::Portable));
        assert_eq!(after.functions[0].blocks().count(), 1);
        keel_ir::verify_module(&after).unwrap();
        for x in [i32::MIN, -1, 0, 1, 2, 3, i32::MAX] {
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
    fn arms_that_share_constants_become_one_condition() {
        // `(u8)(c & ~32) - 65 < 26 || c == 95`, as range-checks leaves it.
        let source = "func @run(i8) -> i32 {
        block0(v0: i8):
            v1 = iconst.i8 -33
            v2 = and v0, v1
            v3 = iconst.i8 -65
            v4 = iadd v2, v3
            v5 = iconst.i8 25
            v6 = icmp.ule v4, v5
            brif v6, block1, block4
        block1:
            v7 = iconst.i32 1
            jump block3(v7)
        block2:
            v8 = iconst.i32 0
            jump block3(v8)
        block3(v9: i32):
            return v9
        block4:
            v10 = iconst.i8 95
            v11 = icmp.eq v0, v10
            brif v11, block1, block2
        }";
        for (source, flags) in [
            (source.to_string(), true),
            // The same choice as an AND, and with the branches inverted.
            (
                source
                    .replace("iconst.i32 1", "iconst.i32 3")
                    .replace("iconst.i32 0", "iconst.i32 1")
                    .replace("iconst.i32 3", "iconst.i32 0"),
                true,
            ),
            // Other constants would need copies and selects.
            (source.replace("iconst.i32 1", "iconst.i32 7"), false),
        ] {
            let before = keel_ir::parse(&source).unwrap();
            let mut after = before.clone();
            assert_eq!(run(&mut after.functions[0], VectorTarget::Portable), flags);
            keel_ir::verify_module(&after).unwrap();
            let text = after.to_string();
            let blocks = after.functions[0].blocks().count();
            assert_eq!(blocks, if flags { 1 } else { 5 }, "{text}");
            assert!(!text.contains("select"), "{text}");
            for x in 0..=255 {
                let [old, new] =
                    [&before, &after].map(|m| Interpreter::new(m).call("run", &[Val::I8(x)]));
                assert_eq!(old, new, "{x} {text}");
            }
        }
        // The shared block is left to a branch that cannot use it as an arm.
        let kept = source.replace("v2 = and v0, v1", "v2 = udiv v0, v1");
        let kept = kept.replace(
            "v11 = icmp.eq v0, v10",
            "v12 = udiv v0, v10\n v13 = udiv v12, v10\n v11 = icmp.eq v13, v10",
        );
        let before = keel_ir::parse(&kept).unwrap();
        let mut after = before.clone();
        assert!(run(&mut after.functions[0], VectorTarget::Portable));
        keel_ir::verify_module(&after).unwrap();
        assert_eq!(after.functions[0].blocks().count(), 4, "{after}");
        for x in 0..=255 {
            let [old, new] =
                [&before, &after].map(|m| Interpreter::new(m).call("run", &[Val::I8(x)]));
            assert_eq!(old, new, "{x} {after}");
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

    /// `Ord::cmp` followed by a match that keeps the larger value.
    const THREE_WAY: &str = "func @run(i32, i32) -> i32 {
        block0(v0: i32, v1: i32):
            v2 = icmp.ult v0, v1
            brif v2, block1, block2
        block1:
            v3 = iconst.i32 -1
            jump block5(v3)
        block2:
            v4 = icmp.eq v0, v1
            brif v4, block3, block4
        block3:
            v5 = iconst.i32 0
            jump block5(v5)
        block4:
            v6 = iconst.i32 1
            jump block5(v6)
        block5(v7: i32):
            switch v7, block6(v0), [-1: block6(v1), 0: block6(v1)]
        block6(v8: i32):
            return v8
        }";

    fn passes(source: &str, passes: &[&str]) -> String {
        let mut module = keel_ir::parse(source).unwrap();
        crate::run_passes(&mut module, passes).unwrap();
        keel_ir::verify_module(&module).unwrap();
        module.to_string()
    }

    #[test]
    fn the_fold_pass_removes_a_match_on_selected_constants() {
        let before = keel_ir::parse(THREE_WAY).unwrap();
        let plain = passes(THREE_WAY, &["select-arms"]);
        assert!(plain.contains("switch"), "{plain}");
        let mut after = before.clone();
        crate::run_passes(&mut after, &["select-arms-fold"]).unwrap();
        keel_ir::verify_module(&after).unwrap();
        let text = after.to_string();
        assert!(!text.contains("switch") && !text.contains("brif"), "{text}");
        assert_eq!(text.matches("select").count(), 1, "{text}");
        assert_eq!(text.matches("icmp").count(), 1, "{text}");
        for (a, b) in [(0, 0), (0, 1), (1, 0), (7, u32::MAX), (u32::MAX, 7)] {
            let [old, new] = [&before, &after]
                .map(|m| Interpreter::new(m).call("run", &[Val::I32(a), Val::I32(b)]));
            assert_eq!(old, new, "{a} {b}");
        }
    }

    #[test]
    fn the_fold_pass_leaves_other_functions_to_select_arms() {
        // The selects feed nothing that folds: the output is that of
        // `select-arms`, including the blocks it does not merge.
        assert_eq!(
            passes(CLAMP, &["select-arms-fold"]),
            passes(CLAMP, &["select-arms"])
        );
        // No arm converts, so the switch on constants that `simplify-cfg`
        // could fold stays for the pass that owns it.
        let source = "func @run(i32, ptr) -> i32 {
        block0(v0: i32, v1: ptr):
            v2 = iconst.i32 1
            switch v2, block1, [1: block2]
        block1:
            v3 = load.i32 v1
            return v3
        block2:
            return v0
        }";
        let before = keel_ir::parse(source).unwrap().to_string();
        assert_eq!(passes(source, &["select-arms-fold"]), before);
        assert_ne!(passes(source, &["simplify-cfg"]), before);
    }

    #[test]
    fn the_fold_pass_removes_a_default_that_no_ordering_reaches() {
        let source = THREE_WAY
            .replace("(i32, i32)", "(i32, i32, ptr)")
            .replace("v1: i32)", "v1: i32, v9: ptr)")
            .replace(
                "switch v7, block6(v0), [-1: block6(v1), 0: block6(v1)]",
                "switch v7, block7, [-1: block6(v1), 0: block6(v1), 1: block6(v0)]
        block7:
            v10 = load.i32 v9
            return v10",
            );
        let text = passes(&source, &["select-arms-fold"]);
        assert!(!text.contains("switch") && !text.contains("load"), "{text}");
        assert_eq!(text.matches("select").count(), 1, "{text}");
    }

    #[test]
    fn the_fold_pass_retires_an_eh_typeid_whose_last_pad_it_removes() {
        // The default that no ordering reaches holds the only invoke that
        // unwinds to the pad catching @B. The handler it shares with the
        // other pad still asks for the selector of @B.
        let source = "decl @personality()
        decl @may(i64) -> i64
        decl data @A
        decl data @B
        func @run(i64, i64) -> i64 personality @personality {
        block0(v0: i64, v1: i64):
            v2 = invoke @may(v0), block1, block9
        block1:
            v3 = icmp.ult v0, v1
            brif v3, block2, block3
        block2:
            v4 = iconst.i32 -1
            jump block6(v4)
        block3:
            v5 = icmp.eq v0, v1
            brif v5, block4, block5
        block4:
            v6 = iconst.i32 0
            jump block6(v6)
        block5:
            v7 = iconst.i32 1
            jump block6(v7)
        block6(v8: i32):
            switch v8, block7, [-1: block8(v1), 0: block8(v1), 1: block8(v0)]
        block7:
            v9 = invoke @may(v2), block8(v9), block10
        block8(v10: i64):
            return v10
        block9:
            v11, v12 = landingpad catch @A, catch null
            jump block11(v12)
        block10:
            v13, v14 = landingpad catch @B, catch null
            jump block11(v14)
        block11(v15: i32):
            v16 = eh_typeid @B
            v17 = icmp.eq v15, v16
            brif v17, block12, block13
        block12:
            v18 = iconst.i64 100
            return v18
        block13:
            v19 = iconst.i64 200
            return v19
        }";
        // `passes` verifies the result: a stranded eh_typeid fails there.
        let text = passes(source, &["select-arms-fold"]);
        assert!(!text.contains("switch"), "{text}");
        assert_eq!(text.matches("landingpad").count(), 1, "{text}");
        assert!(!text.contains("eh_typeid"), "{text}");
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
            // A narrowing and the extension of its result are one mask, which
            // does not count; either half alone does.
            (
                "v4 = iconst.i32 5",
                "v6 = iadd v0, v2\n v7 = trunc.i8 v6\n v4 = uext.i32 v7",
                true,
            ),
            (
                "v4 = iconst.i32 5",
                "v6 = iadd v0, v2\n v7 = trunc.i8 v6\n v4 = sext.i32 v7",
                true,
            ),
            (
                "v4 = iconst.i32 5",
                "v6 = trunc.i8 v0\n v7 = iadd v6, v6\n v4 = uext.i32 v7",
                false,
            ),
            (
                "v4 = iconst.i32 5",
                "v6 = iadd v0, v2\n v7 = trunc.i8 v6\n v4 = uext.i32 v7\n v8 = imul v4, v0",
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
        // An extension is free only beside the narrowing of its operand in
        // the same arm. After a narrowing before the branch it is work, and
        // the sum makes two.
        let narrowed_before = source.replace("v3 = icmp", "v6 = trunc.i8 v0\n v3 = icmp");
        for (arm, converts) in [
            ("v4 = uext.i32 v6", true),
            ("v7 = uext.i32 v6\n v4 = iadd v7, v2", false),
        ] {
            let source = narrowed_before.replace("v4 = iconst.i32 5", arm);
            let mut module = keel_ir::parse(&source).unwrap();
            assert_eq!(
                run(&mut module.functions[0], VectorTarget::Portable),
                converts,
                "{arm}"
            );
            keel_ir::verify_module(&module).unwrap();
        }
    }
}
