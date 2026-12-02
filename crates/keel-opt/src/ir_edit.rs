//! Shared edits for SSA substitutions and outlining.

use keel_ir::{Block, FuncRef, Function, FunctionAttrs, Inst, InstData, Signature, Value};

/// Substitute equivalent inputs without changing the instruction's promises.
pub(crate) fn substitute_inputs(f: &mut Function, inst: Inst, inputs: &[(Value, Value)]) {
    let mut data = f.inst_data(inst).clone();
    let mut changed = false;
    data.for_each_operand_mut(|v| {
        if let Some((_, new)) = inputs.iter().find(|(old, _)| *old == f.resolve(*v)) {
            *v = *new;
            changed = true;
        }
    });
    if changed {
        edit_with_same_facts(f, inst, |f| f.replace_inst(inst, data));
    }
}

/// The caller must establish that the original call contract and result facts
/// hold after the edit. The setters validate them against the updated IR.
pub(crate) fn edit_with_same_facts(f: &mut Function, inst: Inst, edit: impl FnOnce(&mut Function)) {
    let contract = f.call_contract(inst).cloned();
    let facts = f.inst_facts(inst).copied();
    edit(f);
    if let Some(contract) = contract {
        f.set_call_contract(inst, contract)
            .expect("the replacement retains the call ABI");
    }
    if let Some(facts) = facts {
        f.set_inst_facts(inst, facts)
            .expect("the replacement retains the result type");
    }
}

pub(crate) fn clear_body(f: &mut Function, block: Block) {
    let insts = f.block_insts(block).to_vec();
    f.remove_insts(block, &insts);
}

/// Keep the region's entity handles and reserve the old entry for its adapter.
pub(crate) fn clone_region(f: &Function, name: String, keep: impl Fn(Block) -> bool) -> Function {
    let entry = f.entry_block().expect("outlined function has an entry");
    let mut helper = f.clone();
    helper.name = name;
    clear_body(&mut helper, entry);
    let removed: Vec<_> = helper
        .blocks()
        .filter(|&b| b != entry && !keep(b))
        .collect();
    helper.remove_blocks(&removed);
    helper
}

pub(crate) fn import_with_attrs(
    f: &mut Function,
    name: &str,
    sig: &Signature,
    attrs: &FunctionAttrs,
) -> FuncRef {
    let reference = f.import_function(name, sig.clone());
    f.set_callee_attrs(reference, attrs.clone());
    reference
}

pub(crate) fn call_and_return(f: &mut Function, block: Block, callee: FuncRef, args: Vec<Value>) {
    let call = f.append_inst(
        block,
        InstData::Call {
            func: callee,
            args: args.into(),
        },
    );
    f.append_inst(
        block,
        InstData::Return {
            args: f.inst_results(call).to_vec(),
        },
    );
}
