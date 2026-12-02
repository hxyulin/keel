//! Shared stack homes, call eligibility, and output for the compile-speed backends.
use crate::metadata::Sink;
use keel_asm_ir::{Cfi, Directive};
use keel_ir::{
    AbiParam, BlockCall, CallArgs, ConvertOp, EntityRef, Function, InstData, IntCC, Intrinsic,
    Purpose, Signature, Type, Value,
};

pub(crate) fn bits(ty: Type) -> Option<u32> {
    Some(match ty {
        Type::I8 => 8,
        Type::I16 => 16,
        Type::I32 => 32,
        Type::I64 | Type::Ptr => 64,
        _ => return None,
    })
}

pub(crate) fn conversion_bits(op: ConvertOp, from: Type, to: Type) -> Option<(u32, u32)> {
    match op {
        ConvertOp::Sext
        | ConvertOp::Uext
        | ConvertOp::Trunc
        | ConvertOp::PtrToInt
        | ConvertOp::IntToPtr => Some((bits(from)?, bits(to)?)),
        _ => None,
    }
}

pub(crate) fn signed_comparison(cond: IntCC) -> bool {
    matches!(cond, IntCC::Slt | IntCC::Sle | IntCC::Sgt | IntCC::Sge)
}

pub(crate) fn switch_cases<'a>(
    ty: Type,
    cases: &'a [i64],
    dests: &'a [BlockCall],
) -> Option<(&'a BlockCall, impl Iterator<Item = (u64, &'a BlockCall)>)> {
    let (default, dests) = dests.split_first()?;
    if !ty.is_int() || dests.len() != cases.len() {
        return None;
    }
    let mask = u64::MAX >> (64 - bits(ty)?);
    let cases = cases
        .iter()
        .zip(dests)
        .map(move |(&value, dest)| (value as u64 & mask, dest));
    Some((default, cases))
}

pub(crate) fn scalar_signature(sig: &Signature) -> bool {
    !sig.variadic
        && !sig.returns_twice
        && sig
            .params
            .iter()
            .chain(&sig.returns)
            .all(|p| bits(p.ty).is_some() && p.purpose == Purpose::Normal)
}

/// Check arity up front and check each type as the emitter consumes the pair.
pub(crate) fn abi_pairs<'a>(
    func: &'a Function,
    values: &'a [Value],
    params: &'a [AbiParam],
) -> Option<impl Iterator<Item = Option<(Value, &'a AbiParam)>> + 'a> {
    (values.len() == params.len()).then(|| {
        values
            .iter()
            .copied()
            .zip(params)
            .map(|(value, param)| (func.value_type(value) == param.ty).then_some((value, param)))
    })
}

pub(crate) enum Call<'a> {
    Abi(&'a Signature, &'a CallArgs),
    MemoryHelper,
}

pub(crate) fn is_memory_helper(id: Intrinsic) -> bool {
    matches!(
        id,
        Intrinsic::Memcpy | Intrinsic::Memmove | Intrinsic::Memset
    )
}

pub(crate) fn memory_helper(
    func: &Function,
    id: Intrinsic,
    args: &[Value],
    results: &[Value],
) -> Option<&'static str> {
    let info = id.info();
    (results.is_empty()
        && args.len() == info.params.len()
        && args
            .iter()
            .zip(info.params)
            .all(|(&value, &ty)| func.value_type(value) == ty))
    .then_some(info.name)
}

pub(crate) fn calls(func: &Function) -> impl Iterator<Item = Call<'_>> {
    func.layout_insts()
        .filter_map(|(_, inst)| match func.inst_data(inst) {
            InstData::Call { func: callee, args } => {
                Some(Call::Abi(&func.callee(*callee).sig, args))
            }
            InstData::CallIndirect { sig, args, .. } => Some(Call::Abi(func.signature(*sig), args)),
            InstData::Intrinsic { id, .. } if is_memory_helper(*id) => Some(Call::MemoryHelper),
            _ => None,
        })
}

/// Layout through the end of the IR stack slots. Each backend adds its
/// saved registers and applies its ABI's final stack alignment.
pub(crate) fn stack_slots(
    func: &Function,
    outgoing: usize,
    max_align: usize,
) -> Option<(usize, Vec<u32>)> {
    let scratch = func
        .blocks()
        .map(|b| func.block_params(b).len())
        .max()
        .unwrap_or(0);
    let mut end = func
        .num_values()
        .checked_add(scratch)?
        .checked_mul(8)?
        .checked_add(outgoing)?;
    let mut slots = vec![0; func.num_stack_slots()];
    for (slot, data) in func.stack_slots() {
        let align = data.align as usize;
        if !align.is_power_of_two() || align > max_align {
            return None;
        }
        end = end.checked_next_multiple_of(align)?;
        slots[slot.index()] = u32::try_from(end).ok()?;
        end = end.checked_add(data.size as usize)?;
    }
    Some((end, slots))
}

/// Stage every source before assigning a block parameter, including cycles.
pub(crate) fn edge_moves(
    params: &[Value],
    dest: &BlockCall,
    temporary: u32,
    stride: u32,
    home: impl Fn(Value) -> u32,
    mut copy: impl FnMut(u32, u32),
) {
    let scratch = |index: usize| temporary + index as u32 * stride;
    for (index, &source) in dest.args.iter().enumerate() {
        copy(scratch(index), home(source));
    }
    for (index, &param) in params.iter().enumerate() {
        copy(home(param), scratch(index));
    }
}

/// Merge zero-byte unwind events and symbolic replacements into a directly
/// encoded body. Offsets include the placeholder bytes counted by branch
/// patching. Keep every byte boundary even when unwind output is disabled.
pub(crate) fn emit_body<O: Sink, S>(
    out: &mut O,
    bytes: &[u8],
    unwind: bool,
    events: impl IntoIterator<Item = (usize, Cfi)>,
    sites: impl IntoIterator<Item = (usize, S)>,
    mut emit_site: impl FnMut(&mut O, S) -> usize,
) {
    let mut events = events.into_iter().peekable();
    let mut sites = sites.into_iter().peekable();
    let mut position = 0;
    loop {
        let boundary = match (events.peek(), sites.peek()) {
            (Some((event, _)), Some((site, _))) => *event.min(site),
            (Some((at, _)), None) | (None, Some((at, _))) => *at,
            (None, None) => break,
        };
        out.bytes(&bytes[position..boundary]);
        position = boundary;
        while events.peek().is_some_and(|(at, _)| *at == boundary) {
            let (_, event) = events.next().unwrap();
            if unwind {
                out.directive(Directive::Cfi(event));
            }
        }
        if sites.peek().is_some_and(|(at, _)| *at == boundary) {
            let (_, site) = sites.next().unwrap();
            position += emit_site(out, site);
        }
    }
    out.bytes(&bytes[position..]);
}
