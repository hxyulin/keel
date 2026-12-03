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

/// Whether part of `f` may move to a new function: nothing ties its code to
/// its own frame, entry or callers.
pub(crate) fn outlinable(f: &Function) -> bool {
    !f.attrs.alwaysinline
        && !f.attrs.optnone
        && !f.attrs.naked
        && !f.attrs.interrupt
        && !f.sig.returns_twice
        && f.personality.is_none()
}

/// The attributes of a new private function that runs code of a function with
/// `parent`'s: everything that states where and how that code is compiled.
/// Promises to callers, inlining hints and symbol properties stay behind.
pub(crate) fn outlined_attrs(parent: &FunctionAttrs) -> FunctionAttrs {
    FunctionAttrs {
        target_features: parent.target_features.clone(),
        section: parent.section.clone(),
        align: parent.align,
        optimize: parent.optimize.clone(),
        no_instrument_function: parent.no_instrument_function,
        no_profile_instrument_function: parent.no_profile_instrument_function,
        frame_pointer: parent.frame_pointer,
        no_sibling_calls: parent.no_sibling_calls,
        preserve_memory_faults: parent.preserve_memory_faults,
        conserve_stack: parent.conserve_stack,
        x86_no_sse: parent.x86_no_sse,
        x86_no_x87: parent.x86_no_x87,
        x86_skip_rax_setup: parent.x86_skip_rax_setup,
        x86_no_loop_alignment: parent.x86_no_loop_alignment,
        noinline: true,
        ..FunctionAttrs::default()
    }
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
