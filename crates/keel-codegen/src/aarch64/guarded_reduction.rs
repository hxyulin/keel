//! Unswitch a read-only counted sum whose invariant guard contributes zero.
//! Test the trip count before the guard and the guard before the setup loads.
//! The old header joins the three exits, preserving the final index and sum.
use crate::fold::iconst;
use keel_ir::InsertPoint::{Before, End};
use keel_ir::dominators::{ControlFlowGraph, DominatorTree};
use keel_ir::fxhash::FxHashSet;
use keel_ir::loops::{Loop, LoopInfo};
use keel_ir::{
    BinaryOp as B, Block, BlockCall, ConvertOp, Function, Inst, InstData as D, IntCC, Type, Value,
    ValueDef,
};
use std::borrow::Cow;

pub(super) fn prepare(mut func: Cow<'_, Function>) -> Cow<'_, Function> {
    if func.num_blocks() < 6
        || func.sig.returns_twice
        || func.personality.is_some()
        || func.profile.is_some()
        || func.attrs.preserve_memory_faults
        || func.debug_loc.is_some()
        || !func.debug_vars.is_empty()
        || !func.debug_values.is_empty()
        || !func.locs().is_empty()
        || keel_ir::FunctionPolicy::resolve(&func.attrs).map_or(true, |p| {
            p.level
                .is_some_and(|l| l != keel_ir::FunctionOptLevel::Full)
        })
    {
        return func;
    }
    // Avoid rebuilding the loop tree in functions without a counted header.
    if !func.blocks().any(|b| {
        func.block_params(b).len() == 2
            && matches!(func.block_insts(b), [i, _] if matches!(func.inst_data(*i), D::Icmp { .. }))
    }) {
        return func;
    }
    let cfg = ControlFlowGraph::compute(&func);
    let dom = DominatorTree::compute(&func, &cfg);
    let loops = LoopInfo::compute(&func, &cfg, &dom);
    // Transform disjoint loops only. A rewritten inner loop changes its
    // parent's membership and may change the shape of the parent's latch.
    let mut changed = FxHashSet::default();
    for l in loops.loops().collect::<Vec<_>>().into_iter().rev() {
        if l.blocks.len() > 24 || l.blocks.iter().any(|b| changed.contains(b)) {
            continue;
        }
        if let Some(plan) = Plan::find(&func, &cfg, l) {
            plan.apply(func.to_mut(), l);
            changed.insert(l.header);
        }
    }
    func
}

fn outside(f: &Function, l: Loop<'_>, v: Value) -> bool {
    let block = match f.value_def(f.resolve(v)) {
        ValueDef::Result(i, _) => f.inst_block(i),
        ValueDef::Param(b, _) => b,
        ValueDef::Alias(_) => unreachable!(),
    };
    !l.blocks.contains(&block)
}

struct Plan {
    entry: Inst,

    branch: Inst,
    guard: Inst,
    skip: usize,
    body: Block,
    back: Inst,
    bound: Value,
    setup: Vec<Inst>,
}

impl Plan {
    fn find(f: &Function, cfg: &ControlFlowGraph, l: Loop<'_>) -> Option<Self> {
        let h = l.header;
        let [iv, sum] = *f.block_params(h) else {
            return None;
        };
        let [latch] = *l.latches else { return None };
        let pre = l.preheader?;
        let entry = *f.block_insts(pre).last()?;
        let D::Jump { dest } = f.inst_data(entry) else {
            return None;
        };
        let [start, _] = *dest.args else { return None };
        if f.value_type(iv) != Type::I64 || iconst(f, start) != Some(0) {
            return None;
        }
        let [check, branch] = *f.block_insts(h) else {
            return None;
        };
        let D::Icmp { cond, args: [x, y] } = *f.inst_data(check) else {
            return None;
        };
        let bound = match cond {
            IntCC::Ugt if f.resolve(y) == iv => x,
            IntCC::Ult if f.resolve(x) == iv => y,
            _ => return None,
        };
        let D::Brif { cond, dests } = f.inst_data(branch) else {
            return None;
        };
        let gate = dests[0].block;

        if f.resolve(*cond) != f.first_result(check)
            || !outside(f, l, bound)
            || l.blocks.contains(&dests[1].block)
            || !l.blocks.contains(&gate)
            || cfg.preds(gate) != [h]
            || !f.block_params(gate).is_empty()
        {
            return None;
        }
        let guard = *f.block_insts(gate).last()?;
        let D::Brif { dests, .. } = f.inst_data(guard) else {
            return None;
        };
        let skip = dests.iter().position(|e| e.block == latch)?;
        let body = dests[1 - skip].block;
        if !l.blocks.contains(&body)
            || cfg.preds(body) != [gate]
            || !f.block_params(body).is_empty()
            || iconst(f, *dests[skip].args.first()?) != Some(0)
        {
            return None;
        }
        let back = sum_latch(f, latch, iv, sum)?;
        if f.block_insts(body).len() > 256 {
            return None;
        }
        let setup = invariant_setup(f, l, body)?;
        // Any extra use of the header predicate would need its own
        // replacement on the back edge or at the exit.
        if !f.inst_data(branch).branch_dests()[1].args.is_empty()
            || used_elsewhere(f, check, branch)
        {
            return None;
        }
        for &block in l.blocks {
            if block != h
                && (cfg.preds(block).iter().any(|b| !l.blocks.contains(b))
                    || cfg.succs(block).iter().any(|b| !l.blocks.contains(b)))
            {
                return None;
            }
            for &i in f.block_insts(block) {
                let data = f.inst_data(i);
                match data {
                    D::Jump { .. } | D::Brif { .. } => (),
                    D::Load { flags, .. } if !flags.volatile && block != latch => (),
                    D::Iconst { .. }
                    | D::Icmp { .. }
                    | D::Unary { .. }
                    | D::Binary { .. }
                    | D::VectorSplat { .. }
                    | D::VectorIcmp { .. }
                    | D::Convert {
                        op: ConvertOp::Bitcast | ConvertOp::Trunc,
                        ..
                    } if data.is_readonly_non_trapping() => {}
                    _ => return None,
                }
                if block == gate {
                    let mut invariant = true;
                    data.for_each_operand(|v| {
                        let local = matches!(f.value_def(f.resolve(v)),
                            ValueDef::Result(d, _) if f.inst_block(d) == gate);
                        invariant &= local || outside(f, l, v);
                    });
                    if !invariant {
                        return None;
                    }
                }
            }
        }
        Some(Self {
            entry,
            branch,
            guard,
            skip,
            body,
            back,
            bound,
            setup,
        })
    }

    fn apply(self, f: &mut Function, l: Loop<'_>) {
        let Self {
            entry,
            branch,
            guard,
            skip,
            body,
            back,
            bound,
            setup,
        } = self;
        let h = l.header;
        let pre = f.inst_block(entry);
        let gate = f.inst_block(guard);
        let latch = f.inst_block(back);
        let init = f.inst_data(entry).branch_dests()[0].args.clone();
        let exit = f.inst_data(branch).branch_dests()[1].clone();
        let once = f.create_block();
        let iv = f.block_params(h)[0];
        let sum = f.block_params(h)[1];
        let i = f.append_block_param(body, Type::I64);
        let acc = f.append_block_param(body, f.value_type(sum));
        for inst in setup {
            f.move_inst(inst, End(once));
        }
        for &block in l.blocks {
            if block == h || block == gate {
                continue;
            }
            for pos in 0..f.block_insts(block).len() {
                let inst = f.block_insts(block)[pos];
                f.replace_inst_operand(inst, iv, i);
                f.replace_inst_operand(inst, sum, acc);
            }
        }
        let mut first = init.clone();
        let mut exit_args = f.inst_data(back).branch_dests()[0].args.clone();
        let mut repeat = exit_args.clone();
        let mut end = bound;
        if let Some((base, advance)) = stream(f, l, body, i, once) {
            first.push(base);
            repeat.push(advance);
            // A streamed loop may have no use left for the source index.
            // Count down to zero and pass the original bound to the exit.
            if let ValueDef::Result(step, _) = f.value_def(f.resolve(exit_args[0]))
                && !value_used_elsewhere(f, i, step)
                && !used_elsewhere(f, step, back)
            {
                let one = f.ins(Before(step)).iconst(Type::I64, 1);
                f.replace_inst(
                    step,
                    D::Binary {
                        op: B::Isub,
                        args: [i, one],
                    },
                );
                first[0] = bound;
                exit_args[0] = bound;
                end = init[0];
            }
        }
        f.remove_inst(entry);
        let nonempty = f.ins(End(pre)).icmp(IntCC::Ult, init[0], bound);
        f.ins(End(pre)).brif(nonempty, gate, &[], h, &init);
        f.replace_branch_dest(
            guard,
            skip,
            BlockCall {
                cold: false,
                block: h,
                args: vec![bound, init[1]],
            },
        );
        f.replace_branch_dest(
            guard,
            1 - skip,
            BlockCall {
                cold: false,
                block: once,
                args: vec![],
            },
        );
        f.ins(End(once)).jump(body, &first);
        f.remove_inst(back);
        let more = f.ins(End(latch)).icmp(IntCC::Ne, repeat[0], end);
        f.ins(End(latch)).brif(more, body, &repeat, h, &exit_args);
        f.replace_inst(branch, D::Jump { dest: exit });
        f.remove_inst(f.block_insts(h)[0]);
    }
}

fn used_elsewhere(f: &Function, inst: Inst, user: Inst) -> bool {
    value_used_elsewhere(f, f.first_result(inst), user)
}

fn value_used_elsewhere(f: &Function, value: Value, user: Inst) -> bool {
    f.layout_insts().any(|(_, i)| {
        if i == user {
            return false;
        }
        let mut used = false;
        f.inst_data(i)
            .for_each_operand(|v| used |= f.resolve(v) == value);
        used
    })
}

fn sum_latch(f: &Function, latch: Block, iv: Value, sum: Value) -> Option<Inst> {
    // The skipped iteration only increments the index and adds zero.
    // Starting at zero and comparing unsigned with < precludes wrap.
    let [term] = *f.block_params(latch) else {
        return None;
    };
    let back = *f.block_insts(latch).last()?;
    let D::Jump { dest } = f.inst_data(back) else {
        return None;
    };
    let add = |v| {
        let ValueDef::Result(i, _) = f.value_def(f.resolve(v)) else {
            return None;
        };
        let D::Binary { op: B::Iadd, args } = *f.inst_data(i) else {
            return None;
        };
        (f.inst_block(i) == latch).then(|| args.map(|a| f.resolve(a)))
    };
    let [a, b] = add(dest.args[0])?;
    let args = add(dest.args[1])?;
    if !(a == iv && iconst(f, b) == Some(1) || b == iv && iconst(f, a) == Some(1))
        || !(args == [sum, term] || args == [term, sum])
    {
        return None;
    }
    Some(back)
}

// Keep precise faults in order. Every operation before the first branch
// still executes on the first iteration. trap_ub permits reordering only
// against other accesses that execute anyway.
fn invariant_setup(f: &Function, l: Loop<'_>, body: Block) -> Option<Vec<Inst>> {
    let mut marked = FxHashSet::default();
    let mut moved = Vec::new();
    let mut loads = 0;
    let mut work = 0;
    let mut prefix = true;
    for &inst in f.block_insts(body) {
        let data = f.inst_data(inst);
        let mut invariant = true;
        data.for_each_operand(|v| invariant &= marked.contains(&f.resolve(v)) || outside(f, l, v));
        match data {
            D::Load { flags, .. } if prefix && invariant && (flags.trap_ub || flags.notrap) => {
                loads += 1
            }
            D::Load { flags, .. } => {
                prefix &= flags.trap_ub || flags.notrap;
                continue;
            }
            D::Iconst { .. } => (),
            D::Binary { op, .. } if invariant => work += usize::from(*op != B::Ptradd),
            _ => continue,
        }
        marked.insert(f.first_result(inst));
        moved.push(inst);
    }
    // Bound live state and amortize the extra entry branch over at
    // least four arithmetic operations saved per iteration.
    ((1..=4).contains(&loads) && work >= 4).then_some(moved)
}

// Carry the address of a unit-stride stream on the back edge. Keep the
// integer trip test, since even a valid wrapping address is not a bound.
fn stream(
    f: &mut Function,
    l: Loop<'_>,
    body: Block,
    i: Value,
    once: Block,
) -> Option<(Value, Value)> {
    let (load, ptr, shift, base, stride) = f.block_insts(body).iter().find_map(|&inst| {
        let D::Load {
            ty: ty @ (Type::I32 | Type::I64),
            addr,
            ..
        } = *f.inst_data(inst)
        else {
            return None;
        };
        let ValueDef::Result(ptr, _) = f.value_def(f.resolve(addr)) else {
            return None;
        };
        let D::Binary {
            op: B::Ptradd,
            args: [base, index],
        } = *f.inst_data(ptr)
        else {
            return None;
        };
        let ValueDef::Result(shift, _) = f.value_def(f.resolve(index)) else {
            return None;
        };
        let D::Binary {
            op: B::Shl,
            args: [iv, bits],
        } = *f.inst_data(shift)
        else {
            return None;
        };
        let stride = i64::from(ty.bytes()?);
        (f.resolve(iv) == i
            && outside(f, l, base)
            && iconst(f, bits) == Some(stride.trailing_zeros().into()))
        .then_some((inst, ptr, shift, base, stride))
    })?;
    if used_elsewhere(f, ptr, load) || used_elsewhere(f, shift, ptr) {
        return None;
    }
    let cursor = f.append_block_param(body, Type::Ptr);
    let step = f.ins(End(once)).iconst(Type::I64, stride);
    let after = f.block_insts(body)[f.inst_index(load) + 1];
    f.set_mem_addr(load, cursor);
    let advance = f.ins(Before(after)).ptradd(cursor, step);
    f.remove_inst(ptr);
    f.remove_inst(shift);
    Some((base, advance))
}

#[cfg(test)]
mod tests {
    use super::*;
    const SOURCE: &str = include_str!("../../tests/selection/guarded_sum.kl");

    fn check(source: &str, changed: bool) {
        let mut module = keel_ir::parse(source).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let output = prepare(Cow::Borrowed(&module.functions[0]));
        assert_eq!(matches!(output, Cow::Owned(_)), changed, "{source}");
        module.functions[0] = output.into_owned();
        keel_ir::verify_module(&module).unwrap();
    }

    #[test]
    fn vector_comparisons_allow_streaming_but_an_observed_index_still_counts_up() {
        let source = SOURCE.replace(
            "v20 = xor v19, v15",
            "v26 = trunc.i8 v15
    v27 = vsplat.i8x8 v26
    v28 = bitcast.i8x8 v19
    v29 = vicmp.eq v27, v28
    v20 = bitcast.i64 v29",
        );
        for (source, countdown) in [
            (source.clone(), true),
            (source.replace("trunc.i8 v15", "trunc.i8 v6"), false),
        ] {
            let mut module = keel_ir::parse(&source).unwrap();
            keel_ir::verify_module(&module).unwrap();
            let output = prepare(Cow::Borrowed(&module.functions[0]));
            assert!(matches!(output, Cow::Owned(_)));
            assert_eq!(
                output.layout_insts().any(|(_, inst)| matches!(
                    output.inst_data(inst),
                    D::Binary { op: B::Isub, .. }
                )),
                countdown
            );
            module.functions[0] = output.into_owned();
            keel_ir::verify_module(&module).unwrap();
        }
    }

    #[test]
    fn only_read_only_invariant_skips_can_bypass_the_sum() {
        check(SOURCE, true);
        for (from, to) in [
            ("jump block4(v20)", "store v20, v1\n    jump block4(v20)"),
            (
                "jump block4(v20)",
                "v26 = asm \"\", \"=r,0,~{memory}\"(v1) -> ptr\n    jump block4(v20)",
            ),
            ("load.i64 trap_ub v0", "load.i64 volatile v0"),
            ("icmp.eq v9, v5", "icmp.eq v9, v6"),
            ("block4(v5)", "block4(v4)"),
            ("iconst.i64 1", "iconst.i64 2"),
            ("v19 = load", "v26 = load.i64 volatile v0\n    v19 = load"),
            ("v11 = load.i64 trap_ub", "v11 = load.i64"),
        ] {
            check(&SOURCE.replace(from, to), false);
        }
    }
}
