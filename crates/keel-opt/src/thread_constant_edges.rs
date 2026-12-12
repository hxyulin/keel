//! Route known incoming edges around a shared integer status check.
use crate::const_fold::{constant, constant_ref, fold};
use crate::ir_edit::substitute_inputs;
use keel_ir::{Block, BlockCall, ConvertOp, Function, Inst, InstData, Value, ValueDef};

const MAX_CHECK_INSTRUCTIONS: usize = 3;

/// Work for one run. A join costs the function's instructions, to find its users
/// and renew the analyses, plus each bypass edge and its forwarded arguments.
const MAX_WORK: usize = 1 << 21;
const EDGE_WORK: usize = 32;

pub(crate) fn run(f: &mut Function) -> bool {
    run_with_policy(f, Policy::ConstantStatus)
}

pub(crate) fn run_boolean_branches(f: &mut Function) -> bool {
    run_with_policy(f, Policy::BooleanBranch)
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
        || f.personality.is_some()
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
                        (match policy {
                            Policy::ConstantStatus => body.len() <= MAX_CHECK_INSTRUCTIONS,
                            Policy::BooleanBranch => body.is_empty(),
                        }) && matches!(f.inst_data(term), InstData::Brif { .. })
                    })
        })
        .collect();
    if joins.is_empty()
        || f.layout_insts().any(|(_, inst)| {
            let data = f.inst_data(inst);
            f.inst_loc(inst).is_some()
                || matches!(data, InstData::InlineAsm { .. })
                || crate::gcm::observes_x86_flags(data)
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

/// Find the original comparison when its nonzero value is forwarded by a jump.
fn local_comparison(f: &Function, pred: Block, mut value: Value) -> Option<Value> {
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
                op: ConvertOp::Uext | ConvertOp::Sext,
                arg,
                ..
            } => value = arg,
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
            .any(|&arg| defined_by(f, body, arg))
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
                    let param = parameter_index(f, join, cond)?;
                    local_comparison(f, pred, incoming.args[param]).map(Route::Comparison)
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
                valid = false;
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
                    dests: Box::new([target(0), target(1)]),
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
