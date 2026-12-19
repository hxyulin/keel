//! Route known incoming edges around a shared integer status check.
use crate::const_fold::{constant, constant_ref, fold};
use crate::ir_edit::substitute_inputs;
use keel_ir::{Block, BlockCall, ConvertOp, Function, Inst, InstData, IntCC, Value, ValueDef};

const MAX_CHECK_INSTRUCTIONS: usize = 3;

/// Work for one run. A join costs the function's instructions, to find its users
/// and renew the analyses, plus each bypass edge and its forwarded arguments.
const MAX_WORK: usize = 1 << 21;
const EDGE_WORK: usize = 32;

pub(crate) fn run(f: &mut Function) -> bool {
    run_with_policy(f, Policy::ConstantStatus)
}

pub(crate) fn run_boolean_branches(f: &mut Function) -> bool {
    let changed = run_with_policy(f, Policy::BooleanBranch);
    let recursive = simplify_recursive_result(f);
    crate::branch_facts::peel_loop_tag(f) || recursive || changed
}

/// A caller often tests a tagged result by selecting the pointer on
/// failure and null on success. For a direct self-call we can check the
/// return edges themselves. The tag need not be a boolean, and a nonzero
/// tag may still carry null. Separately, if every tag is zero or one,
/// a caller returning one on failure can forward the recursive tag.
fn simplify_recursive_result(f: &mut Function) -> bool {
    use crate::ir_match::{def, int_const};
    use keel_ir::{CallConv, Type};

    if !f.local
        || f.weak_odr
        || f.attrs.weak
        || f.attrs.optnone
        || f.attrs.naked
        || f.attrs.interrupt
        || f.debug_loc.is_some()
        || !f.debug_vars.is_empty()
        || f.sig.cc != CallConv::Fast
        || !matches!(f.sig.returns.as_slice(), [tag, ptr] if tag.ty == Type::I64 && ptr.ty == Type::Ptr)
        || !f.callees().any(|(_, decl)| decl.name == f.name)
    {
        return false;
    }
    let null = |v| {
        matches!(
            def(f, v).map(|i| f.inst_data(i)),
            Some(InstData::Convert { op: ConvertOp::IntToPtr, arg, .. })
                if int_const(f, *arg) == Some(0)
        )
    };
    let self_call = |tag, ptr| {
        let ValueDef::Result(call, 0) = f.value_def(f.resolve(tag)) else {
            return false;
        };
        let InstData::Call { func, args } = f.inst_data(call) else {
            return false;
        };
        let decl = f.callee(*func);
        !args.has_explicit_abi()
            && !decl.attrs.weak
            && decl.name == f.name
            && decl.sig == f.sig
            && f.inst_results(call) == [f.resolve(tag), f.resolve(ptr)]
    };
    let mut exit = None;
    let mut masks = Vec::new();
    for (block, inst) in f.layout_insts() {
        match f.inst_data(inst) {
            InstData::ReturnCall { .. } | InstData::ReturnCallIndirect { .. } => return false,
            InstData::Return { args } => {
                // Require one common exit returning its parameters verbatim.
                if exit.is_some()
                    || f.entry_block() == Some(block)
                    || args.as_slice() != f.block_params(block)
                    || args.iter().any(|&v| f.resolve(v) != v)
                {
                    return false;
                }
                exit = Some(block);
            }
            InstData::Select {
                args: [tag, ptr, no],
            } if null(*no)
                && self_call(*tag, *ptr)
                && f.resolve(f.first_result(inst)) == f.first_result(inst) =>
            {
                masks.push((inst, *ptr));
            }
            _ => {}
        }
    }
    let Some(exit) = exit else { return false };
    // On the true edge the tag itself was tested, or the masked pointer
    // was non-null. Either proves a nonzero tag, even if the unmasked
    // pointer could have been non-null on success.
    let forwarded_tag = |cond: Value, ptr: Value| {
        if self_call(cond, ptr) {
            return Some(cond);
        }
        let InstData::Icmp {
            cond: IntCC::Ne,
            args: [bits, zero],
        } = *f.inst_data(def(f, cond)?)
        else {
            return None;
        };
        let InstData::Convert {
            op: ConvertOp::PtrToInt,
            arg,
            ..
        } = *f.inst_data(def(f, bits)?)
        else {
            return None;
        };
        if int_const(f, zero) != Some(0) || f.resolve(ptr) != f.resolve(arg) {
            return None;
        }
        let InstData::Select {
            args: [tag, payload, no],
        } = *f.inst_data(def(f, ptr)?)
        else {
            return None;
        };
        (null(no) && self_call(tag, payload)).then_some(tag)
    };
    let analysis = crate::analysis::get(f);
    let mut forwards = Vec::new();
    let mut boolean = true;
    let mut zero_is_null = true;
    for &block in analysis.cfg.preds(exit) {
        let &inst = f.block_insts(block).last().expect("exit predecessor");
        let data = f.inst_data(inst);
        for (edge, dest) in data.branch_dests().iter().enumerate() {
            if dest.block != exit {
                continue;
            }
            let [tag, ptr] = &dest.args[..] else {
                return false;
            };
            let literal = int_const(f, *tag);
            boolean &= matches!(literal, Some(0 | 1));
            zero_is_null &= literal.is_some_and(|v| v != 0) || null(*ptr);
            if edge != 0 || literal != Some(1) {
                continue;
            }
            // A jump may carry the result through a separate error block.
            // Both arms of the same branch count as one CFG predecessor.
            let cond = match data {
                InstData::Brif { cond, .. } => *cond,
                InstData::Jump { .. } if f.entry_block() != Some(block) => {
                    let &[pred] = analysis.cfg.preds(block) else {
                        continue;
                    };
                    let &branch = f.block_insts(pred).last().expect("predecessor");
                    let InstData::Brif { cond, dests } = f.inst_data(branch) else {
                        continue;
                    };
                    if dests[1].block == block {
                        continue;
                    }
                    *cond
                }
                _ => continue,
            };
            if let Some(tag) = forwarded_tag(cond, *ptr) {
                forwards.push((inst, tag));
            }
        }
    }
    if !zero_is_null {
        masks.clear();
    }
    if !boolean {
        forwards.clear();
    }
    if masks.is_empty() && forwards.is_empty() {
        return false;
    }
    for (inst, tag) in forwards {
        let mut dest = f.inst_data(inst).branch_dests()[0].clone();
        dest.args[0] = tag;
        f.replace_branch_dest(inst, 0, dest);
    }
    for (inst, ptr) in masks {
        f.replace_all_uses(f.first_result(inst), ptr);
    }
    crate::dce::run(f);
    true
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Policy {
    ConstantStatus,
    BooleanBranch,
}

fn run_with_policy(f: &mut Function, policy: Policy) -> bool {
    if f.attrs.optnone
        || f.attrs.naked
        || f.attrs.interrupt
        || f.debug_loc.is_some()
        || !f.debug_vars.is_empty()
    {
        return false;
    }
    let joins: Vec<_> = f
        .blocks()
        .filter(|&block| {
            f.entry_block() != Some(block)
                && !f.block_params(block).is_empty()
                && f.block_insts(block)
                    .split_last()
                    .is_some_and(|(&term, body)| {
                        body.len() <= MAX_CHECK_INSTRUCTIONS
                            && matches!(*f.inst_data(term), InstData::Brif { cond, .. }
                                if policy == Policy::ConstantStatus
                                    || boolean_test(f, block, cond).is_some())
                    })
        })
        .collect();
    if joins.is_empty()
        || f.layout_insts().any(|(_, inst)| {
            let data = f.inst_data(inst);
            f.inst_loc(inst).is_some() || crate::branch_facts::blocks_threading(data)
        })
    {
        return false;
    }

    let mut changed = false;
    let instructions = f.layout_insts().count();
    let mut work = MAX_WORK;
    for join in joins {
        if work < instructions + EDGE_WORK {
            break;
        }
        changed |= thread(f, join, instructions, &mut work, policy);
    }
    if changed {
        crate::simplify_cfg::run(f);
        crate::dce::run(f);
    }
    changed
}

fn parameter_index(f: &Function, join: Block, value: Value) -> Option<usize> {
    match f.value_def(f.resolve(value)) {
        ValueDef::Param(block, index) if block == join => Some(index as usize),
        _ => None,
    }
}

fn defined_by(f: &Function, body: &[Inst], value: Value) -> bool {
    matches!(f.value_def(f.resolve(value)), ValueDef::Result(inst, _) if body.contains(&inst))
}

fn destination_index(
    f: &Function,
    join: Block,
    body: &[Inst],
    cond: Value,
    args: &[Value],
) -> Option<usize> {
    let remap =
        |v| parameter_index(f, join, v).map_or(f.resolve(v), |index| f.resolve(args[index]));
    let mut literals = Vec::new();
    for &inst in body {
        let value = fold(f.inst_data(inst), |v| {
            let v = remap(v);
            literals
                .iter()
                .find_map(|(defined, literal)| (*defined == v).then_some(literal))
                .or_else(|| constant_ref(f, v))
        })?;
        literals.push((f.first_result(inst), value));
    }
    let cond = remap(cond);
    if let Some((_, InstData::Iconst { imm, .. })) =
        literals.iter().find(|(defined, _)| *defined == cond)
    {
        return Some(usize::from(*imm == 0));
    }
    constant(f, cond).map(|c| usize::from(c.is_zero()))
}

#[derive(Clone, Copy)]
enum Route {
    Constant(usize),
    Comparison(Value),
}

/// How a join's branch reads the parameter that carries a boolean.
struct BooleanTest {
    param: usize,
    /// The branch takes its first edge when the boolean is false.
    inverted: bool,
    /// The branch compares with one, which a sign-extended boolean never is.
    one: bool,
}

/// `cond` as a test of a parameter of `join`: the parameter itself, or its
/// comparison in `join` with 0 or 1, as `flag != true` leaves.
fn boolean_test(f: &Function, join: Block, cond: Value) -> Option<BooleanTest> {
    if let Some(param) = parameter_index(f, join, cond) {
        return Some(BooleanTest {
            param,
            inverted: false,
            one: false,
        });
    }
    let ValueDef::Result(test, 0) = f.value_def(f.resolve(cond)) else {
        return None;
    };
    let InstData::Icmp {
        cond: cc @ (IntCC::Eq | IntCC::Ne),
        args,
    } = *f.inst_data(test)
    else {
        return None;
    };
    let one = match crate::ir_match::int_bits(f, args[1])? {
        0 => false,
        1 => true,
        _ => return None,
    };
    (f.inst_block(test) == join).then_some(())?;
    Some(BooleanTest {
        param: parameter_index(f, join, args[0])?,
        inverted: (cc == IntCC::Eq) != one,
        one,
    })
}

/// Find the original comparison when its nonzero value is forwarded by a jump.
/// `exact` asks for a value that is one when the comparison holds.
fn local_comparison(f: &Function, pred: Block, mut value: Value, exact: bool) -> Option<Value> {
    // Widening a comparison preserves zero and one. Only move the branch
    // where native selection can already pair it with the comparison.
    loop {
        value = f.resolve(value);
        let ValueDef::Result(inst, 0) = f.value_def(value) else {
            return None;
        };
        if f.inst_block(inst) != pred {
            return None;
        }
        match *f.inst_data(inst) {
            InstData::Icmp { .. } | InstData::Fcmp { .. } => return Some(value),
            InstData::Convert {
                op: op @ (ConvertOp::Uext | ConvertOp::Sext),
                arg,
                ..
            } if !exact || op == ConvertOp::Uext => value = arg,
            _ => return None,
        }
    }
}

fn thread(
    f: &mut Function,
    join: Block,
    instructions: usize,
    work: &mut usize,
    policy: Policy,
) -> bool {
    let Some((&term, body)) = f.block_insts(join).split_last() else {
        return false;
    };
    let InstData::Brif { cond, dests } = f.inst_data(term) else {
        return false;
    };
    let cond = *cond;
    let boolean = (policy == Policy::BooleanBranch)
        .then(|| boolean_test(f, join, cond))
        .flatten();
    // A constant of the join can move above it, so others may read it.
    let literal = |v: Value| {
        boolean.is_some()
            && matches!(f.value_def(f.resolve(v)), ValueDef::Result(i, _)
                if body.contains(&i) && matches!(f.inst_data(i), InstData::Iconst { .. }))
    };
    if dests[0].block == dests[1].block
        || dests.iter().any(|dest| dest.block == join)
        || !body.iter().all(|&inst| {
            matches!(
                f.inst_data(inst),
                InstData::Iconst { .. }
                    | InstData::Icmp { .. }
                    | InstData::Convert {
                        op: ConvertOp::Uext | ConvertOp::Sext | ConvertOp::Trunc,
                        ..
                    }
            ) && f.resolve(f.first_result(inst)) == f.first_result(inst)
        })
        || (parameter_index(f, join, cond).is_none() && !defined_by(f, body, cond))
        || dests
            .iter()
            .flat_map(|dest| &dest.args)
            .any(|&arg| defined_by(f, body, arg) && !literal(arg))
    {
        return false;
    }
    let analysis = crate::analysis::get(f);
    if !analysis.dom.is_reachable(join) {
        return false;
    }
    let mut edges = Vec::new();
    for &pred in analysis.cfg.preds(join) {
        if pred == join {
            if policy == Policy::BooleanBranch {
                return false;
            }
            continue;
        }
        let Some(&source) = f.block_insts(pred).last() else {
            continue;
        };
        for (edge, incoming) in f.inst_data(source).branch_dests().iter().enumerate() {
            if incoming.block != join {
                continue;
            }
            let route = destination_index(f, join, body, cond, &incoming.args)
                .map(Route::Constant)
                .or_else(|| {
                    if policy != Policy::BooleanBranch
                        || !matches!(f.inst_data(source), InstData::Jump { .. })
                    {
                        return None;
                    }
                    let test = boolean.as_ref()?;
                    local_comparison(f, pred, incoming.args[test.param], test.one)
                        .map(Route::Comparison)
                });
            if let Some(route) = route {
                edges.push((source, edge, route));
            } else if policy == Policy::BooleanBranch {
                // Leave the forwarding join intact unless every edge can bypass it.
                return false;
            }
        }
    }
    if edges.is_empty() {
        return false;
    }
    let Some(left) = work
        .checked_sub(instructions)
        .and_then(|left| left.checked_sub(EDGE_WORK.saturating_mul(edges.len())))
    else {
        return false;
    };
    *work = left;

    // A bypass would remove the join's dominance. Carry escaping parameters
    // through successors that already dominate their uses and whose only
    // original predecessor is the join. Other uses would need new merges.
    let exclusive = dests.each_ref().map(|dest| {
        analysis.cfg.preds(dest.block) == [join] && f.entry_block() != Some(dest.block)
    });
    let mut passed = [Vec::new(), Vec::new()];
    let mut users = Vec::new();
    let mut literals = dests
        .iter()
        .flat_map(|dest| &dest.args)
        .any(|&arg| literal(arg));
    for (block, inst) in analysis
        .possible_users(f, join)
        .flat_map(|b| f.block_insts(b).iter().map(move |&i| (b, i)))
    {
        let mut arm = None;
        let mut valid = true;
        f.inst_data(inst).for_each_operand(|v| {
            if let Some(index) = parameter_index(f, join, v) {
                if let Some(route) = (0..2).find(|&route| {
                    exclusive[route]
                        && analysis.dom.is_reachable(block)
                        && analysis.dom.dominates(dests[route].block, block)
                }) {
                    arm = Some(route);
                    if !passed[route].contains(&index) {
                        passed[route].push(index);
                    }
                } else {
                    valid = false;
                }
            } else if defined_by(f, body, v) {
                if literal(v) {
                    literals |= !body.contains(&inst);
                } else {
                    valid &= body.contains(&inst);
                }
            }
        });
        if !valid {
            return false;
        }
        if let Some(arm) = arm {
            users.push((inst, arm));
        }
    }

    // A comparison duplicates both calls. Include the parameters about to be
    // added for escaping values, and decide before making the first edit.
    let width = [0, 1].map(|arm| dests[arm].args.len() + passed[arm].len());
    let Some(left) = edges.iter().try_fold(*work, |left, &(_, _, route)| {
        left.checked_sub(match route {
            Route::Constant(arm) => width[arm],
            Route::Comparison(_) => width[0] + width[1],
        })
    }) else {
        return false;
    };
    *work = left;

    let mut dests = dests.clone();
    if literals {
        let mut constants = body.to_vec();
        constants.retain(|&inst| matches!(f.inst_data(inst), InstData::Iconst { .. }));
        let above = analysis.dom.idom(join).expect("a join below the entry");
        let &end = f.block_insts(above).last().expect("a terminator");
        let at = crate::gcm::before_branch(f, end);
        for inst in constants {
            f.move_inst(inst, at);
        }
    }
    let inverted = boolean.is_some_and(|test| test.inverted);
    let params = f.block_params(join).to_vec();
    let mut replacements = [Vec::new(), Vec::new()];
    for (arm, dest) in dests.iter_mut().enumerate() {
        for &index in &passed[arm] {
            let old = params[index];
            let new = f.append_block_param(dest.block, f.value_type(old));
            replacements[arm].push((old, new));
            dest.args.push(old);
        }
    }
    for (inst, arm) in users {
        substitute_inputs(f, inst, &replacements[arm]);
    }
    f.replace_inst(
        term,
        InstData::Brif {
            cond,
            dests: dests.clone(),
        },
    );
    for (source, edge, route) in edges {
        // Read the current arguments. A backedge can itself be one of the
        // uses that now reads a successor's parameter.
        let incoming = &f.inst_data(source).branch_dests()[edge];
        let target = |arm: usize| {
            let mut target: BlockCall = dests[arm].clone();
            for arg in &mut target.args {
                if let Some(index) = parameter_index(f, join, *arg) {
                    *arg = incoming.args[index];
                }
            }
            target
        };
        match route {
            Route::Constant(arm) => f.replace_branch_dest(source, edge, target(arm)),
            Route::Comparison(cond) => f.replace_inst(
                source,
                InstData::Brif {
                    cond,
                    dests: Box::new([target(inverted.into()), target((!inverted).into())]),
                },
            ),
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_counts_selected_arms_and_escaping_arguments_before_editing() {
        // Two explicit arguments on the true arm and a new one on the false arm.
        for (cond, cost) in [
            ("iconst.i8 1", 2),
            ("iconst.i8 0", 1),
            ("icmp.ult v0, v1", 3),
        ] {
            let mut m = keel_ir::parse(&format!(
                "func @f(i32, i32) -> i32 {{
                block0(v0: i32, v1: i32):
                    v2 = {cond}
                    jump block1(v2, v0)
                block1(v3: i8, v4: i32):
                    brif v3, block2(v4, v4), block3
                block2(v5: i32, v6: i32):
                    return v5
                block3:
                    return v4
                }}"
            ))
            .unwrap();
            let f = &mut m.functions[0];
            let join = f.blocks().nth(1).unwrap();
            let n = f.layout_insts().count();
            let before = f.to_string();
            let mut work = n + EDGE_WORK + cost - 1;
            assert!(!thread(f, join, n, &mut work, Policy::BooleanBranch));
            assert_eq!(f.to_string(), before);
            work = n + EDGE_WORK + cost;
            assert!(thread(f, join, n, &mut work, Policy::BooleanBranch));
            assert_eq!(work, 0);
            keel_ir::verify_module(&m).unwrap();
        }
    }
}
