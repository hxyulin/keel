//! Route known incoming edges around a shared integer status check.
use crate::const_fold::{constant, constant_ref, fold};
use keel_ir::{Block, BlockCall, ConvertOp, Function, Inst, InstData, Value, ValueDef};

const MAX_CHECK_INSTRUCTIONS: usize = 3;

pub(crate) fn run(f: &mut Function) -> bool {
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
                        body.len() <= MAX_CHECK_INSTRUCTIONS
                            && matches!(f.inst_data(term), InstData::Brif { .. })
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
    for join in joins {
        changed |= thread(f, join);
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

fn thread(f: &mut Function, join: Block) -> bool {
    let Some((&term, body)) = f.block_insts(join).split_last() else {
        return false;
    };
    let InstData::Brif { cond, mut dests } = f.inst_data(term).clone() else {
        return false;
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
            continue;
        }
        let Some(&source) = f.block_insts(pred).last() else {
            continue;
        };
        for (edge, incoming) in f.inst_data(source).branch_dests().iter().enumerate() {
            if incoming.block == join
                && let Some(arm) = destination_index(f, join, body, cond, &incoming.args)
            {
                edges.push((source, edge, arm));
            }
        }
    }
    if edges.is_empty() {
        return false;
    }

    // A bypass would remove the join's dominance. Carry escaping parameters
    // through successors that already dominate their uses and whose only
    // original predecessor is the join. Other uses would need new merges.
    let exclusive = dests.each_ref().map(|dest| {
        analysis.cfg.preds(dest.block) == [join] && f.entry_block() != Some(dest.block)
    });
    let mut passed = [Vec::new(), Vec::new()];
    let mut users = Vec::new();
    for (block, inst) in f.layout_insts().filter(|&(block, _)| block != join) {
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
        rewrite_uses(f, inst, &replacements[arm]);
    }
    f.replace_inst(
        term,
        InstData::Brif {
            cond,
            dests: dests.clone(),
        },
    );
    for (source, edge, arm) in edges {
        // Read the current arguments. A backedge can itself be one of the
        // uses that now reads a successor's parameter.
        let incoming = &f.inst_data(source).branch_dests()[edge];
        let mut target: BlockCall = dests[arm].clone();
        for arg in &mut target.args {
            if let Some(index) = parameter_index(f, join, *arg) {
                *arg = incoming.args[index];
            }
        }
        f.replace_branch_dest(source, edge, target);
    }
    true
}

fn rewrite_uses(f: &mut Function, inst: Inst, replacements: &[(Value, Value)]) {
    let mut data = f.inst_data(inst).clone();
    data.for_each_operand_mut(|v| {
        if let Some((_, new)) = replacements.iter().find(|(old, _)| *old == f.resolve(*v)) {
            *v = *new;
        }
    });
    // These parameters carry the same values on each path.
    let contract = f.call_contract(inst).cloned();
    let facts = f.inst_facts(inst).copied();
    f.replace_inst(inst, data);
    if let Some(contract) = contract {
        f.set_call_contract(inst, contract)
            .expect("threading preserves the call signature");
    }
    if let Some(facts) = facts {
        f.set_inst_facts(inst, facts)
            .expect("threading preserves the instruction result type");
    }
}
