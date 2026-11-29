//! Share equivalent terminal blocks, with bounded scalar input copies on x86.

use keel_ir::fxhash::FxHashMap;
use keel_ir::{
    Block, CallContract, EntityRef, Function, InstData, Type, Value, ValueDef, ValueFacts,
};

#[derive(PartialEq, Eq, Hash)]
struct Key {
    params: Vec<Type>,
    inputs: Vec<Type>,
    instructions: Vec<(InstData, Option<CallContract>, Option<ValueFacts>)>,
}

const MAX_BLOCK_INSTS: usize = 64;

pub fn run(f: &mut Function, merge_inputs: bool) -> bool {
    if f.attrs.optnone
        || f.attrs.naked
        || f.attrs.interrupt
        || f.sig.returns_twice
        || f.personality.is_some()
        || f.debug_loc.is_some()
        || !f.debug_vars.is_empty()
        || f.num_values() > u32::MAX as usize / 2
        || f.layout_insts().any(|(_, i)| match f.inst_data(i) {
            InstData::InlineAsm { .. }
            | InstData::X86RflagsRegion { .. }
            | InstData::Invoke { .. }
            | InstData::LandingPad { .. } => true,
            InstData::Call { func, .. } => f.callee(*func).sig.returns_twice,
            InstData::CallIndirect { sig, .. } => f.signature(*sig).returns_twice,
            InstData::Intrinsic { id, .. } => {
                matches!(
                    id,
                    keel_ir::Intrinsic::X86RflagsRead | keel_ir::Intrinsic::X86RflagsSwap
                ) || id.x86_legacy_x87_image().is_some()
                    || id.x86_owned_x87_stack().is_some()
                    || id
                        .x86_string_port_io()
                        .is_some_and(|(_, _, _, owned)| owned)
            }
            _ => false,
        })
    {
        return false;
    }
    // Resume dispatch can enter multiple blocks of the same loop. Additional
    // edge copies there can add register traffic on each trip through it.
    let merge_inputs = merge_inputs && !has_irreducible_dispatch(f);
    let mut candidates = vec![false; f.num_blocks()];
    for b in f.blocks().skip(1) {
        let insts = f.block_insts(b);
        candidates[b.index()] = insts.len() >= 2
            && insts.len() <= MAX_BLOCK_INSTS
            && insts.last().is_some_and(|&i| match f.inst_data(i) {
                InstData::Return { .. } | InstData::Trap => true,
                InstData::Jump { dest } => dest.block != b,
                _ => false,
            })
            && insts.iter().all(|&i| {
                let data = f.inst_data(i);
                !data.is_pinned()
                    || matches!(
                        data,
                        InstData::Load { .. }
                            | InstData::Store { .. }
                            | InstData::Call { .. }
                            | InstData::CallIndirect { .. }
                            | InstData::Return { .. }
                            | InstData::Jump { .. }
                            | InstData::Trap
                    )
                    // Division remains on the original paths and in the
                    // same order relative to the other operations.
                    || merge_inputs && matches!(data, InstData::Binary { .. })
            });
    }
    if !candidates.iter().any(|&v| v) {
        return false;
    }
    // Local definitions must not escape, including uses in unreachable blocks.
    for (b, i) in f.layout_insts() {
        f.inst_data(i).for_each_operand(|v| {
            let home = match f.value_def(f.resolve(v)) {
                ValueDef::Param(home, _) => home,
                ValueDef::Result(def, _) => f.inst_block(def),
                ValueDef::Alias(_) => unreachable!("resolved"),
            };
            if home != b {
                candidates[home.index()] = false;
            }
        });
    }
    let mut table = FxHashMap::<Key, Vec<(Block, Vec<Value>)>>::default();
    let mut local = FxHashMap::default();
    let mut replacement: Vec<_> = (0..f.num_blocks()).map(Block::new).collect();
    let mut arguments = FxHashMap::<Block, Vec<Value>>::default();
    let mut removed = Vec::new();
    for b in f.blocks().filter(|b| candidates[b.index()]) {
        local.clear();
        let mut next = f.num_values();
        for &v in f.block_params(b) {
            local.insert(v, Value::new(next));
            next += 1;
        }
        let mut key = Key {
            params: f.block_params(b).iter().map(|&v| f.value_type(v)).collect(),
            inputs: Vec::new(),
            instructions: Vec::with_capacity(f.block_insts(b).len()),
        };
        let mut inputs = Vec::new();
        let parameterize = merge_inputs && f.block_insts(b).len() >= 5;
        for &i in f.block_insts(b) {
            for &v in f.inst_results(i) {
                local.insert(v, Value::new(next));
                next += 1;
            }
            let mut data = f.inst_data(i).clone();
            data.for_each_operand_mut(|v| {
                let resolved = f.resolve(*v);
                *v = match local.get(&resolved) {
                    Some(&index) => index,
                    None if parameterize => {
                        let index = Value::new(next);
                        next += 1;
                        key.inputs.push(f.value_type(resolved));
                        inputs.push(resolved);
                        local.insert(resolved, index);
                        index
                    }
                    None => resolved,
                };
            });
            key.instructions
                .push((data, f.call_contract(i).cloned(), f.inst_facts(i).copied()));
        }
        table.entry(key).or_default().push((b, inputs));
    }
    let mut groups: Vec<_> = table
        .into_values()
        .filter(|group| group.len() > 1)
        .collect();
    groups.sort_unstable_by_key(|group| group[0].0);
    let mut merged_inputs = Vec::new();
    for group in groups {
        let (keep, base) = &group[0];
        let variable: Vec<_> = (0..base.len())
            .filter(|&i| group[1..].iter().any(|(_, values)| values[i] != base[i]))
            .collect();
        if !variable.is_empty()
            && (variable.len() > 4
                || variable.len() * 2 + 2 >= f.block_insts(*keep).len()
                || variable.iter().any(|&i| {
                    !matches!(
                        f.value_type(base[i]),
                        Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr
                    )
                }))
        {
            continue;
        }
        if !variable.is_empty() {
            for (block, values) in &group {
                arguments.insert(*block, variable.iter().map(|&i| values[i]).collect());
            }
            let params: Vec<_> = variable
                .iter()
                .map(|&i| (base[i], f.append_block_param(*keep, f.value_type(base[i]))))
                .collect();
            merged_inputs.push((*keep, params));
        }
        for (block, _) in &group[1..] {
            replacement[block.index()] = *keep;
            removed.push(*block);
        }
    }
    if removed.is_empty() {
        return false;
    }
    let terms: Vec<_> = f
        .blocks()
        .filter_map(|b| f.block_insts(b).last().copied())
        .collect();
    for term in terms {
        for dest in f.inst_data_mut(term).branch_dests_mut() {
            if let Some(extra) = arguments.get(&dest.block) {
                dest.args.extend_from_slice(extra);
            }
            dest.block = replacement[dest.block.index()];
        }
    }
    for (block, params) in merged_inputs {
        for inst in f.block_insts(block).to_vec() {
            let mut data = f.inst_data(inst).clone();
            let mut changed = false;
            data.for_each_operand_mut(|v| {
                if let Some((_, input)) = params.iter().find(|(old, _)| *old == f.resolve(*v)) {
                    *v = *input;
                    changed = true;
                }
            });
            if !changed {
                continue;
            }
            // The different copies matched both their operation and their
            // promises. Substituting their exact inputs preserves those facts.
            let contract = f.call_contract(inst).cloned();
            let facts = f.inst_facts(inst).copied();
            f.replace_inst(inst, data);
            if let Some(contract) = contract {
                f.set_call_contract(inst, contract)
                    .expect("a shared call retains its signature");
            }
            if let Some(facts) = facts {
                f.set_inst_facts(inst, facts)
                    .expect("a shared result retains its type");
            }
        }
    }
    f.remove_blocks(&removed);
    crate::simplify_cfg::run(f);
    crate::dce::run(f);
    true
}

fn has_irreducible_dispatch(f: &Function) -> bool {
    if !f
        .layout_insts()
        .any(|(_, i)| matches!(f.inst_data(i), InstData::Switch { .. }))
    {
        return false;
    }
    let analysis = crate::analysis::get(f);
    let order = analysis.dom.rpo();
    let mut rank = vec![usize::MAX; f.num_blocks()];
    for (i, &block) in order.iter().enumerate() {
        rank[block.index()] = i;
    }
    order.iter().any(|&block| {
        analysis.cfg.succs(block).iter().any(|&succ| {
            rank[succ.index()] < rank[block.index()] && !analysis.dom.dominates(succ, block)
        })
    })
}
