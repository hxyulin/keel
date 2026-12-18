//! Matchers over IR values shared by the passes.

use keel_ir::{
    AbiParam, BinaryOp, Block, ConvertOp, Function, Inst, InstData, Purpose, Type, Value, ValueDef,
};

/// Whether `items` yields at most `limit` items. Stops counting at `limit + 1`.
pub(crate) fn at_most(items: impl Iterator, limit: usize) -> bool {
    items.take(limit + 1).count() <= limit
}

/// Bounds the work of cloning or rescanning a function: its instruction and
/// value arenas, including dead entries, and its live instructions.
pub(crate) fn small_clone_source(f: &Function) -> bool {
    f.num_insts() <= 4096 && f.num_values() <= 4096 && at_most(f.layout_insts(), 256)
}

/// An integer at most 64 bits wide, or a pointer.
pub(crate) fn word_or_pointer(ty: Type) -> bool {
    matches!(ty, Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr)
}

pub(crate) fn plain_word_or_pointer(param: &AbiParam) -> bool {
    param.purpose == Purpose::Normal && word_or_pointer(param.ty)
}

/// Test for escaping values through aliases, including users in unreachable blocks.
pub(crate) fn uses_outside(
    f: &Function,
    inside: impl Fn(Block) -> bool,
    tracked: impl Fn(Value) -> bool,
) -> bool {
    f.layout_insts().filter(|&(b, _)| !inside(b)).any(|(_, i)| {
        let mut found = false;
        f.inst_data(i)
            .for_each_operand(|v| found |= tracked(f.resolve(v)));
        found
    })
}

/// The instruction defining `v`, looking through aliases.
pub(crate) fn def(f: &Function, v: Value) -> Option<Inst> {
    match f.value_def(f.resolve(v)) {
        ValueDef::Result(inst, _) => Some(inst),
        _ => None,
    }
}

pub(crate) fn binary_args(f: &Function, v: Value, op: BinaryOp) -> Option<(Inst, [Value; 2])> {
    let inst = def(f, v)?;
    let InstData::Binary { op: actual, args } = *f.inst_data(inst) else {
        return None;
    };
    (actual == op).then(|| (inst, args.map(|v| f.resolve(v))))
}

/// The immediate of the `iconst` defining `v`, looking through aliases.
/// It is the canonical form the verifier enforces: sign-extended from the
/// constant's type, so `iconst.i8 255` reads as -1.
pub(crate) fn int_const(f: &Function, v: Value) -> Option<i64> {
    let ValueDef::Result(inst, _) = f.value_def(f.resolve(v)) else {
        return None;
    };
    match *f.inst_data(inst) {
        InstData::Iconst { imm, .. } => Some(imm),
        _ => None,
    }
}

/// The `iconst` defining `v` as unsigned bits of its type: `iconst.i8 -1`
/// reads as 255.
pub(crate) fn int_bits(f: &Function, v: Value) -> Option<u128> {
    let imm = int_const(f, v)?;
    let width = 8 * f.value_type(f.resolve(v)).bytes()?;
    Some(imm as i128 as u128 & (u128::MAX >> (128 - width)))
}

/// Scalar integer operations the guard can evaluate without memory access,
/// trapping arithmetic or floating-point state.
pub(crate) fn guard_integer(data: &InstData) -> bool {
    matches!(
        data,
        InstData::Iconst { .. }
            | InstData::Icmp { .. }
            | InstData::Convert {
                op: ConvertOp::Trunc | ConvertOp::Uext | ConvertOp::Sext,
                ..
            }
            | InstData::Binary {
                op: BinaryOp::Iadd
                    | BinaryOp::Isub
                    | BinaryOp::Imul
                    | BinaryOp::And
                    | BinaryOp::Or
                    | BinaryOp::Xor
                    | BinaryOp::Shl
                    | BinaryOp::Ushr
                    | BinaryOp::Sshr
                    | BinaryOp::Ptradd,
                ..
            }
    )
}

/// The common byte of an integer literal up to one word wide.
pub(crate) fn splat_byte(f: &Function, value: Value) -> Option<u8> {
    let bits = int_bits(f, value)?;
    let bytes = f.value_type(value).bytes()?;
    if bytes > 8 {
        return None;
    }
    let byte = bits as u8;
    let repeated = u64::from(byte) * (u64::MAX / 255);
    (u128::from(repeated >> (64 - bytes * 8)) == bits).then_some(byte)
}
