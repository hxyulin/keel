//! IR construction and value remapping for loop rewrites.
use crate::ir_edit::{call_and_return, import_with_attrs};
use keel_ir::fxhash::FxHashMap;
use keel_ir::{
    BinaryOp, Block, BlockCall, ConvertOp, Function, InsertPoint, Inst, InstData, IntCC, Type,
    Value,
};

pub(crate) fn emit(f: &mut Function, block: Block, data: InstData) -> Value {
    let inst = f.append_inst(block, data);
    f.first_result(inst)
}

pub(crate) fn iconst(f: &mut Function, block: Block, ty: Type, value: i64) -> Value {
    emit(f, block, InstData::iconst(ty, value))
}

pub(crate) fn integer(f: &mut Function, block: Block, value: i64) -> Value {
    iconst(f, block, Type::I64, value)
}

pub(crate) fn bin(f: &mut Function, block: Block, op: BinaryOp, lhs: Value, rhs: Value) -> Value {
    emit(
        f,
        block,
        InstData::Binary {
            op,
            args: [lhs, rhs],
        },
    )
}

pub(crate) fn cmp(f: &mut Function, block: Block, cond: IntCC, lhs: Value, rhs: Value) -> Value {
    emit(
        f,
        block,
        InstData::Icmp {
            cond,
            args: [lhs, rhs],
        },
    )
}

pub(crate) fn ptr_bits(f: &mut Function, block: Block, arg: Value) -> Value {
    emit(
        f,
        block,
        InstData::Convert {
            op: ConvertOp::PtrToInt,
            ty: Type::I64,
            arg,
        },
    )
}

/// Test whether two nonempty, nonwrapping half-open address ranges are disjoint.
pub(crate) fn ranges_disjoint(
    f: &mut Function,
    block: Block,
    [start_a, end_a]: [Value; 2],
    [start_b, end_b]: [Value; 2],
) -> Value {
    let before = cmp(f, block, IntCC::Ule, end_a, start_b);
    let after = cmp(f, block, IntCC::Ule, end_b, start_a);
    bin(f, block, BinaryOp::Or, before, after)
}

pub(crate) fn guarded_void_call(
    f: &mut Function,
    guard: Block,
    valid: Value,
    fast: Block,
    slow: Block,
    helper: &Function,
    args: Vec<Value>,
) {
    branch_to(f, guard, valid, edge(fast, &[]), edge(slow, &[]));
    let callee = import_with_attrs(f, &helper.name, &helper.sig, &helper.attrs);
    call_and_return(f, fast, callee, args);
}

pub(crate) fn edge(block: Block, args: &[Value]) -> BlockCall {
    BlockCall {
        cold: false,
        block,
        args: args.to_vec(),
    }
}

pub(crate) fn jump(f: &mut Function, block: Block, dest: Block, args: Vec<Value>) {
    jump_to(
        f,
        block,
        BlockCall {
            cold: false,
            block: dest,
            args,
        },
    );
}

pub(crate) fn jump_to(f: &mut Function, block: Block, dest: BlockCall) {
    f.append_inst(block, InstData::Jump { dest });
}

pub(crate) fn branch(
    f: &mut Function,
    block: Block,
    cond: Value,
    yes: Block,
    yes_args: Vec<Value>,
    no: Block,
    no_args: Vec<Value>,
) {
    branch_to(
        f,
        block,
        cond,
        BlockCall {
            cold: false,
            block: yes,
            args: yes_args,
        },
        BlockCall {
            cold: false,
            block: no,
            args: no_args,
        },
    );
}

pub(crate) fn branch_to(
    f: &mut Function,
    block: Block,
    cond: Value,
    yes: BlockCall,
    no: BlockCall,
) {
    f.append_inst(
        block,
        InstData::Brif {
            cond,
            dests: Box::new([yes, no]),
        },
    );
}

/// Retarget every edge into the scalar loop while keeping its incoming arguments.
pub(crate) fn redirect(f: &mut Function, incoming: Inst, scalar: Block, guard: Block) {
    for dest in f.inst_data_mut(incoming).branch_dests_mut() {
        if dest.block == scalar {
            dest.block = guard;
        }
    }
}

pub(crate) fn remap(f: &Function, map: &FxHashMap<Value, Value>, value: Value) -> Value {
    let value = f.resolve(value);
    map.get(&value).copied().unwrap_or(value)
}

pub(crate) fn remapped(f: &Function, inst: Inst, map: &FxHashMap<Value, Value>) -> InstData {
    let mut data = f.inst_data(inst).clone();
    data.for_each_operand_mut(|value| *value = remap(f, map, *value));
    data
}

/// Clone an instruction within its function and map its results for later copies.
pub(crate) fn clone_inst(
    f: &mut Function,
    at: InsertPoint,
    from: Inst,
    map: &mut FxHashMap<Value, Value>,
) -> Inst {
    let new = f.insert_inst(at, remapped(f, from, map));
    map.extend(
        f.inst_results(from)
            .iter()
            .copied()
            .zip(f.inst_results(new).iter().copied()),
    );
    new
}

/// These loops reject debug scopes that would need new location ranges.
pub(crate) fn has_debug(f: &Function) -> bool {
    f.debug_return.is_some() || f.debug_loc.is_some() || !f.debug_vars.is_empty()
}
