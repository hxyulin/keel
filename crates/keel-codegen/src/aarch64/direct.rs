//! Compile-speed lowering for bounded scalar functions. Every value has an
//! eight-byte stack home. x9–x11 compute values; x12 forms stack addresses.
//! No liveness or allocation runs.
//! Eligibility is transactional: unsupported input leaves the output untouched
//! and uses the ordinary backend. All offsets are local to the encoded body.
use super::{Cfi, Directive, Expression, Function, Output, Sink, Type, abi};
use crate::direct::{self, Call, bits};
use crate::regalloc::Loc;
use keel_asm_ir::{PageKind, SymbolicInstruction};
use keel_ir::{
    ArgExt, BinaryOp, BlockCall, CallArgs, CallConv, ConvertOp, EntityRef, InstData, Intrinsic,
    Signature, UnaryOp, Value,
};
use std::borrow::Cow;

fn word(out: &mut Vec<u8>, bits: u32) {
    out.extend_from_slice(&bits.to_le_bytes());
}
fn patch(out: &mut [u8], position: usize, bits: u32) {
    out[position..position + 4].copy_from_slice(&bits.to_le_bytes());
}
fn patch_forward_cond(out: &mut [u8], position: usize, opcode: u32) -> Option<()> {
    let distance = (out.len() - position) / 4;
    if distance >= 1 << 18 {
        return None;
    }
    patch(out, position, opcode | (distance as u32) << 5);
    Some(())
}
fn home(func: &Function, value: Value) -> u32 {
    func.resolve(value).index() as u32
}
fn address(out: &mut Vec<u8>, register: u32, offset: u32) {
    let mut high = offset >> 12;
    let low = offset & 4095;
    let mut base = 31;
    while high != 0 {
        let part = high.min(4095);
        word(out, 0x91400000 | part << 10 | base << 5 | register);
        base = register;
        high -= part;
    }
    if low != 0 || base == 31 {
        word(out, 0x91000000 | low << 10 | base << 5 | register);
    }
}
fn memory(out: &mut Vec<u8>, register: u32, offset: u32, width: u32, write: bool) {
    let scale = width / 8;
    let opcode = match (write, width) {
        (false, 8) => 0x39400000,
        (false, 16) => 0x79400000,
        (false, 32) => 0xb9400000,
        (false, 64) => 0xf9400000,
        (true, 8) => 0x39000000,
        (true, 16) => 0x79000000,
        (true, 32) => 0xb9000000,
        (true, 64) => 0xf9000000,
        _ => unreachable!("checked scalar width"),
    };
    if offset.is_multiple_of(scale) && offset / scale <= 4095 {
        word(out, opcode | (offset / scale) << 10 | 31 << 5 | register);
    } else {
        // x12 is never an ABI argument or an SSA scratch. In particular x9
        // keeps an indirect call target while outgoing stack arguments stage.
        address(out, 12, offset);
        word(out, opcode | 12 << 5 | register);
    }
}
fn load(out: &mut Vec<u8>, register: u32, slot: u32) {
    memory(out, register, slot * 8, 64, false);
}
fn store(out: &mut Vec<u8>, register: u32, slot: u32) {
    memory(out, register, slot * 8, 64, true);
}
fn edge(
    func: &Function,
    dest: &BlockCall,
    out: &mut Vec<u8>,
    branches: &mut Vec<(usize, usize)>,
    home_base: u32,
) {
    let temporary = home_base + func.num_values() as u32;
    direct::edge_moves(
        func.block_params(dest.block),
        dest,
        temporary,
        1,
        |value| home_base + home(func, value),
        |dst, src| {
            load(out, 9, src);
            store(out, 9, dst);
        },
    );
    branches.push((out.len(), dest.block.index()));
    word(out, 0x14000000);
}
#[derive(Clone, Copy)]
struct CfaStep {
    at: usize,
    offset: u32,
}
struct Epilogue {
    restore_lr: Option<usize>,
    steps: [Option<CfaStep>; 2],
    end: usize,
}
fn adjust(out: &mut Vec<u8>, frame: u32, subtract: bool) -> [Option<CfaStep>; 2] {
    let high = frame & !4095;
    let low = frame & 4095;
    let opcode = if subtract { 0xd10003ff } else { 0x910003ff };
    let mut steps = [None, None];
    let mut consumed = 0;
    if high != 0 {
        word(out, opcode | 1 << 22 | (high >> 12) << 10);
        consumed = high;
        steps[0] = Some(CfaStep {
            at: out.len(),
            offset: if subtract { consumed } else { frame - consumed },
        });
    }
    if low != 0 || high == 0 {
        word(out, opcode | low << 10);
        consumed += low;
        let index = usize::from(high != 0);
        steps[index] = Some(CfaStep {
            at: out.len(),
            offset: if subtract { consumed } else { frame - consumed },
        });
    }
    steps
}
enum Site<'a> {
    Call(&'a str),
    Address { target: &'a str, kind: PageKind },
}
struct Code<'a> {
    bytes: Vec<u8>,
    frame: u32,
    prologue: [Option<CfaStep>; 2],
    saved_lr_at: Option<usize>,
    epilogues: Vec<Epilogue>,
    saved_lr: Option<u32>,
    sites: Vec<(usize, Site<'a>)>,
}
fn normalize(out: &mut Vec<u8>, reg: u32, width: u32) {
    if width < 64 {
        word(out, 0xd3400000 | (width - 1) << 10 | reg << 5 | reg);
    }
}
fn signed(out: &mut Vec<u8>, reg: u32, width: u32) {
    if width < 64 {
        word(out, 0x93400000 | (width - 1) << 10 | reg << 5 | reg);
    }
}
fn result(out: &mut Vec<u8>, dst: u32, width: u32) {
    normalize(out, 9, width);
    store(out, 9, dst);
}
fn scalar_signature(sig: &Signature, linux: bool) -> bool {
    direct::scalar_signature(sig)
        && (sig.returns.len() != 1
            || linux
            || sig.cc != CallConv::C
            || !sig
                .returns
                .first()
                .is_some_and(|p| matches!(p.ty, Type::I8 | Type::I16) && p.ext == ArgExt::None))
}
fn placements(sig: &Signature, linux: bool, locations: &mut Vec<abi::ArgLoc>) -> Option<u32> {
    if sig.params.len().checked_mul(8)? > super::MAX_FRAME_SIZE {
        return None;
    }
    Some(abi::arg_locs_into_for(
        sig.params
            .iter()
            .map(|p| abi::ArgKind::of(p.ty, &p.purpose)),
        sig.params.len(),
        linux,
        locations,
    ))
}
fn arguments(
    bytes: &mut Vec<u8>,
    func: &Function,
    sig: &Signature,
    args: &CallArgs,
    linux: bool,
    locations: &mut Vec<abi::ArgLoc>,
    home_base: u32,
) -> Option<()> {
    if !scalar_signature(sig, linux) || args.has_explicit_abi() || args.len() != sig.params.len() {
        return None;
    }
    placements(sig, linux, locations)?;
    for ((&value, param), location) in args.iter().zip(&sig.params).zip(locations.iter()) {
        if func.value_type(value) != param.ty {
            return None;
        }
        match location {
            abi::ArgLoc::Value(abi::Slot::Reg(Loc::Reg(register))) => {
                let register = u32::from(*register);
                load(bytes, register, home_base + home(func, value));
                if param.ext == ArgExt::Sext && matches!(param.ty, Type::I8 | Type::I16) {
                    word(
                        bytes,
                        0x13000000 | (bits(param.ty)? - 1) << 10 | register << 5 | register,
                    );
                }
            }
            abi::ArgLoc::Value(abi::Slot::Stack(offset)) => {
                load(bytes, 10, home_base + home(func, value));
                // Darwin packs named scalar arguments; AAPCS64 reserves eight
                // bytes per slot. In both cases write only the declared width.
                memory(bytes, 10, *offset, bits(param.ty)?, true);
            }
            _ => return None,
        }
    }
    Some(())
}
fn return_registers(sig: &Signature) -> Option<Cow<'static, [Loc]>> {
    let locations = match sig.returns.len() {
        0 => Cow::Borrowed(&[][..]),
        1 => Cow::Borrowed(&[Loc::Reg(0)][..]),
        _ => Cow::Owned(abi::multi_result_locs(sig).ok()?),
    };
    locations
        .iter()
        .all(|location| matches!(location, Loc::Reg(0..=7)))
        .then_some(locations)
}
fn call_results(
    bytes: &mut Vec<u8>,
    func: &Function,
    sig: &Signature,
    values: &[Value],
    home_base: u32,
) -> Option<()> {
    let registers = return_registers(sig)?;
    for ((&value, result), &location) in values.iter().zip(&sig.returns).zip(registers.iter()) {
        if func.value_type(value) != result.ty {
            return None;
        }
        let Loc::Reg(register) = location else {
            return None;
        };
        normalize(bytes, u32::from(register), bits(result.ty)?);
        store(bytes, u32::from(register), home_base + home(func, value));
    }
    Some(())
}
fn materialize(out: &mut Vec<u8>, register: u32, value: u64) {
    for half in 0..4 {
        word(
            out,
            (if half == 0 { 0xd2800000 } else { 0xf2800000 })
                | register
                | half << 21
                | ((value >> (half * 16)) as u32 & 0xffff) << 5,
        );
    }
}
fn divide(out: &mut Vec<u8>, op: BinaryOp, width: u32) {
    // Hardware division returns zero on zero; the IR traps instead.
    word(out, 0xb500004a); // cbnz x10, +8
    word(out, 0xd4200020); // brk #1
    let is_signed = matches!(op, BinaryOp::Sdiv | BinaryOp::Srem);
    if is_signed {
        signed(out, 9, width);
        signed(out, 10, width);
    }
    if op == BinaryOp::Sdiv {
        word(out, 0xb100055f); // cmn x10, #1
        word(out, 0x54000101); // b.ne +32: only -1 can overflow
        materialize(out, 11, (i64::MIN >> (64 - width)) as u64);
        word(out, 0xeb0b013f); // cmp x9, x11
        word(out, 0x54000041); // b.ne +8
        word(out, 0xd4200020);
    }
    let opcode = if is_signed { 0x9aca0d20 } else { 0x9aca0920 };
    if matches!(op, BinaryOp::Urem | BinaryOp::Srem) {
        word(out, opcode | 11);
        word(out, 0x9b0aa569); // msub x9, x11, x10, x9
    } else {
        word(out, opcode | 9);
    }
}
fn encode<'a>(
    func: &'a Function,
    symbols: &crate::symbols::Symbols<'_>,
    linux: bool,
) -> Option<Code<'a>> {
    if !scalar_signature(&func.sig, linux)
        || func.personality.is_some()
        || !func.debug_vars.is_empty()
    {
        return None;
    }
    let result_registers = return_registers(&func.sig)?;
    let mut has_calls = false;
    let mut outgoing = 0;
    let mut locations = Vec::new();
    for call in direct::calls(func) {
        has_calls = true;
        if let Call::Abi(signature, args) = call {
            if args.has_explicit_abi() || !scalar_signature(signature, linux) {
                return None;
            }
            outgoing = outgoing.max(placements(signature, linux, &mut locations)?);
        }
    }
    let outgoing = outgoing.checked_add(15)? & !15;
    let home_base = outgoing / 8;
    let value_home = |value| home_base + home(func, value);
    let (mut frame, stack) = direct::stack_slots(func, outgoing as usize, 16)?;
    let saved_lr = if has_calls {
        frame = frame.checked_add(7)? & !7;
        let save = frame;
        frame = frame.checked_add(8)?;
        Some(save as u32)
    } else {
        None
    };
    frame = frame.checked_add(15)? & !15;
    if frame > super::MAX_FRAME_SIZE {
        return None;
    }
    let frame = frame as u32;
    let mut bytes = Vec::with_capacity(func.num_values() * 24 + 64);
    let mut epilogues = Vec::new();
    let mut sites = Vec::new();
    let prologue = adjust(&mut bytes, frame, true);
    if let Some(save) = saved_lr {
        store(&mut bytes, 30, save / 8);
    }
    let saved_lr_at = saved_lr.map(|_| bytes.len());
    placements(&func.sig, linux, &mut locations)?;
    let entry = func.entry_block()?;
    for (&value, location) in func.block_params(entry).iter().zip(&locations) {
        let register = match location {
            abi::ArgLoc::Value(abi::Slot::Reg(Loc::Reg(register))) => u32::from(*register),
            abi::ArgLoc::Value(abi::Slot::Stack(offset)) => {
                memory(
                    &mut bytes,
                    9,
                    frame.checked_add(*offset)?,
                    bits(func.value_type(value))?,
                    false,
                );
                9
            }
            _ => return None,
        };
        normalize(&mut bytes, register, bits(func.value_type(value))?);
        store(&mut bytes, register, value_home(value));
    }
    let mut offsets = vec![0; func.num_blocks()];
    let mut branches = Vec::new();
    for block in func.blocks() {
        offsets[block.index()] = bytes.len();
        for &value in func.block_params(block) {
            bits(func.value_type(value))?;
        }
        for &inst in func.block_insts(block) {
            let dst = func
                .inst_results(inst)
                .first()
                .map_or(0, |&v| value_home(v));
            match func.inst_data(inst) {
                InstData::Iconst { ty, imm } if ty.is_int() => {
                    let width = bits(*ty)?;
                    materialize(&mut bytes, 9, *imm as u64);
                    result(&mut bytes, dst, width);
                }
                InstData::Binary { op, args } => {
                    let ty = func.value_type(args[0]);
                    let width = bits(ty)?;
                    if *op == BinaryOp::Ptradd {
                        if ty != Type::Ptr || func.value_type(args[1]) != Type::I64 {
                            return None;
                        }
                    } else if !ty.is_int()
                        || (if matches!(op, BinaryOp::Shl | BinaryOp::Ushr | BinaryOp::Sshr) {
                            !func.value_type(args[1]).is_int()
                                || bits(func.value_type(args[1])).is_none()
                        } else {
                            func.value_type(args[1]) != ty
                        })
                    {
                        return None;
                    }
                    let opcode = match op {
                        BinaryOp::Iadd | BinaryOp::Ptradd => 0x8b0a0129,
                        BinaryOp::Isub => 0xcb0a0129,
                        BinaryOp::Imul => 0x9b0a7d29,
                        BinaryOp::Xor => 0xca0a0129,
                        BinaryOp::And => 0x8a0a0129,
                        BinaryOp::Or => 0xaa0a0129,
                        BinaryOp::Shl => 0x9aca2129,
                        BinaryOp::Ushr => 0x9aca2529,
                        BinaryOp::Sshr => 0x9aca2929,
                        BinaryOp::Udiv | BinaryOp::Sdiv | BinaryOp::Urem | BinaryOp::Srem => 0,
                        _ => return None,
                    };
                    load(&mut bytes, 9, value_home(args[0]));
                    load(&mut bytes, 10, value_home(args[1]));
                    if matches!(
                        op,
                        BinaryOp::Udiv | BinaryOp::Sdiv | BinaryOp::Urem | BinaryOp::Srem
                    ) {
                        divide(&mut bytes, *op, width);
                        result(&mut bytes, dst, width);
                        continue;
                    }
                    if matches!(op, BinaryOp::Shl | BinaryOp::Ushr | BinaryOp::Sshr) && width < 64 {
                        // A64 masks variable X shifts to six bits; IR masks to its own width.
                        normalize(&mut bytes, 10, width.trailing_zeros());
                    }
                    if *op == BinaryOp::Sshr {
                        signed(&mut bytes, 9, width);
                    }
                    word(&mut bytes, opcode);
                    result(&mut bytes, dst, width);
                }
                InstData::Unary { op, arg } => {
                    let width = bits(func.value_type(*arg))?;
                    let opcode = match op {
                        UnaryOp::Ineg => 0xcb0903e9,
                        UnaryOp::Bnot => 0xaa2903e9,
                        _ => return None,
                    };
                    load(&mut bytes, 9, value_home(*arg));
                    word(&mut bytes, opcode);
                    result(&mut bytes, dst, width);
                }
                InstData::Convert { op, ty, arg } => {
                    let (from, to) = direct::conversion_bits(*op, func.value_type(*arg), *ty)?;
                    load(&mut bytes, 9, value_home(*arg));
                    if *op == ConvertOp::Sext {
                        signed(&mut bytes, 9, from);
                    }
                    result(&mut bytes, dst, to);
                }
                InstData::Icmp { cond, args } => {
                    let width = bits(func.value_type(args[0]))?;
                    let condition = super::native::condition(super::cond_code(*cond));
                    load(&mut bytes, 9, value_home(args[0]));
                    load(&mut bytes, 10, value_home(args[1]));
                    if direct::signed_comparison(*cond) {
                        signed(&mut bytes, 9, width);
                        signed(&mut bytes, 10, width);
                    }
                    word(&mut bytes, 0xeb0a013f);
                    word(&mut bytes, 0x9a9f07e9 | (condition ^ 1) << 12);
                    store(&mut bytes, 9, dst);
                }
                InstData::Select { args } => {
                    bits(func.value_type(args[0]))?;
                    let width = bits(func.value_type(args[1]))?;
                    load(&mut bytes, 11, value_home(args[0]));
                    load(&mut bytes, 9, value_home(args[1]));
                    load(&mut bytes, 10, value_home(args[2]));
                    word(&mut bytes, 0xf100017f);
                    word(&mut bytes, 0x9a8a1129);
                    result(&mut bytes, dst, width);
                }
                InstData::Load { ty, addr, .. } => {
                    let opcode = match bits(*ty)? {
                        8 => 0x39400129,
                        16 => 0x79400129,
                        32 => 0xb9400129,
                        64 => 0xf9400129,
                        _ => return None,
                    };
                    load(&mut bytes, 9, value_home(*addr));
                    word(&mut bytes, opcode);
                    store(&mut bytes, 9, dst);
                }
                InstData::Store { value, addr, .. } => {
                    let opcode = match bits(func.value_type(*value))? {
                        8 => 0x3900012a,
                        16 => 0x7900012a,
                        32 => 0xb900012a,
                        64 => 0xf900012a,
                        _ => return None,
                    };
                    load(&mut bytes, 9, value_home(*addr));
                    load(&mut bytes, 10, value_home(*value));
                    word(&mut bytes, opcode);
                }
                InstData::SymbolAddr { symbol } => {
                    let target = func.symbol_name(*symbol);
                    if symbols
                        .data_object(target)
                        .is_some_and(|data| data.thread_local)
                    {
                        return None;
                    }
                    let kind = if symbols.defines(target) && !symbols.exports_weak_odr(target) {
                        PageKind::Direct
                    } else {
                        PageKind::Got
                    };
                    sites.push((bytes.len(), Site::Address { target, kind }));
                    // Each symbolic instruction occupies one word in the final layout.
                    word(&mut bytes, 0x90000009);
                    word(
                        &mut bytes,
                        if kind == PageKind::Direct {
                            0x91000129
                        } else {
                            0xf9400129
                        },
                    );
                    store(&mut bytes, 9, dst);
                }
                InstData::StackAddr { slot } => {
                    address(&mut bytes, 9, stack[slot.index()]);
                    store(&mut bytes, 9, dst);
                }
                InstData::Intrinsic { id, args } if direct::is_memory_helper(*id) => {
                    let name = direct::memory_helper(func, *id, args, func.inst_results(inst))?;
                    for (register, &value) in args.iter().enumerate() {
                        load(&mut bytes, register as u32, value_home(value));
                    }
                    // libc memset takes int, while IR supplies an i8 bit pattern.
                    if *id == Intrinsic::Memset {
                        normalize(&mut bytes, 1, 8);
                    }
                    sites.push((bytes.len(), Site::Call(name)));
                    word(&mut bytes, 0x94000000);
                }
                InstData::Intrinsic {
                    id: Intrinsic::LifetimeStart | Intrinsic::LifetimeEnd,
                    ..
                } => {}
                InstData::Jump { dest } => edge(func, dest, &mut bytes, &mut branches, home_base),
                InstData::Switch { arg, dests, cases } => {
                    let (default, cases) =
                        direct::switch_cases(func.value_type(*arg), cases, dests)?;
                    load(&mut bytes, 9, value_home(*arg));
                    for (value, dest) in cases {
                        materialize(&mut bytes, 10, value);
                        word(&mut bytes, 0xeb0a013f);
                        let skip = bytes.len();
                        word(&mut bytes, 0x54000001);
                        edge(func, dest, &mut bytes, &mut branches, home_base);
                        patch_forward_cond(&mut bytes, skip, 0x54000001)?;
                    }
                    edge(func, default, &mut bytes, &mut branches, home_base);
                }
                InstData::Brif { cond, dests } => {
                    bits(func.value_type(*cond))?;
                    load(&mut bytes, 9, value_home(*cond));
                    let position = bytes.len();
                    word(&mut bytes, 0xb4000009);
                    edge(func, &dests[0], &mut bytes, &mut branches, home_base);
                    patch_forward_cond(&mut bytes, position, 0xb4000009)?;
                    edge(func, &dests[1], &mut bytes, &mut branches, home_base);
                }
                call @ (InstData::Call { args, .. } | InstData::CallIndirect { args, .. }) => {
                    let signature = func.call_signature(inst)?;
                    let values = func.inst_results(inst);
                    if values.len() != signature.returns.len() {
                        return None;
                    }
                    let callee = match call {
                        InstData::Call { func: callee, .. } => {
                            Some(func.callee(*callee).name.as_str())
                        }
                        InstData::CallIndirect { callee, .. } => {
                            if func.value_type(*callee) != Type::Ptr {
                                return None;
                            }
                            // Keep the target out of x0–x7 while staging ABI arguments.
                            load(&mut bytes, 9, value_home(*callee));
                            None
                        }
                        _ => unreachable!(),
                    };
                    arguments(
                        &mut bytes,
                        func,
                        signature,
                        args,
                        linux,
                        &mut locations,
                        home_base,
                    )?;
                    if let Some(name) = callee {
                        sites.push((bytes.len(), Site::Call(name)));
                        word(&mut bytes, 0x94000000);
                    } else {
                        word(&mut bytes, 0xd63f0120);
                    }
                    call_results(&mut bytes, func, signature, values, home_base)?;
                }
                InstData::Trap => word(&mut bytes, 0xd4200020),
                InstData::Return { args } if args.len() == func.sig.returns.len() => {
                    for ((&value, ret), &location) in args
                        .iter()
                        .zip(&func.sig.returns)
                        .zip(result_registers.iter())
                    {
                        if func.value_type(value) != ret.ty {
                            return None;
                        }
                        let Loc::Reg(register) = location else {
                            return None;
                        };
                        let register = u32::from(register);
                        load(&mut bytes, register, value_home(value));
                        if args.len() == 1
                            && ret.ext == ArgExt::Sext
                            && matches!(ret.ty, Type::I8 | Type::I16)
                        {
                            word(
                                &mut bytes,
                                0x13000000 | (bits(ret.ty)? - 1) << 10 | register << 5 | register,
                            );
                        }
                    }
                    let restore_lr = if let Some(save) = saved_lr {
                        load(&mut bytes, 30, save / 8);
                        Some(bytes.len())
                    } else {
                        None
                    };
                    let steps = adjust(&mut bytes, frame, false);
                    word(&mut bytes, 0xd65f03c0);
                    epilogues.push(Epilogue {
                        restore_lr,
                        steps,
                        end: bytes.len(),
                    });
                }
                _ => return None,
            }
        }
    }
    for (position, block) in branches {
        let distance = (offsets[block] as i64 - position as i64) / 4;
        if !(-(1 << 25)..1 << 25).contains(&distance) {
            return None;
        }
        patch(
            &mut bytes,
            position,
            0x14000000 | (distance as u32 & 0x3ffffff),
        );
    }
    Some(Code {
        bytes,
        frame,
        prologue,
        saved_lr_at,
        epilogues,
        saved_lr,
        sites,
    })
}

pub(super) fn emit(
    func: &Function,
    symbols: &crate::symbols::Symbols<'_>,
    out: &mut Output,
    linux: bool,
    emission: crate::EmissionOptions,
) -> Option<usize> {
    if func.attrs.frame_pointer {
        return None;
    }
    // Keep the ordinary ABI rejection contract: external Darwin C calls need
    // explicit extension attributes on narrow arguments. Indirect calls can
    // target external code too, including signatures retained after IR edits.
    for (_, callee) in func.callees() {
        if super::check_call_signature(
            || format!("call to @{}", callee.name),
            &callee.sig,
            !linux && symbols.is_external(&callee.name),
        )
        .is_err()
        {
            return None;
        }
    }
    for (_, signature) in func.signatures() {
        if super::check_call_signature(|| "indirect call".into(), signature, !linux).is_err() {
            return None;
        }
    }
    let code = encode(func, symbols, linux)?;
    super::function_entry(func, out, linux, emission.function_sections);
    let unwind = emission.unwind_tables == crate::UnwindTables::All;
    if unwind {
        out.directive(Directive::Cfi(Cfi::Start));
    }
    let saved_lr = code.saved_lr;
    let frame = code.frame;
    let lr_rule = saved_lr.map(|save| i64::from(save) - i64::from(frame));
    let cfa = |step: CfaStep| (step.at, Cfi::DefCfaOffset(step.offset.into()));
    let events = code
        .prologue
        .into_iter()
        .flatten()
        .map(cfa)
        .chain(code.saved_lr_at.zip(lr_rule).map(|(at, offset)| {
            (
                at,
                Cfi::Offset {
                    register: 30,
                    offset,
                },
            )
        }))
        .chain(code.epilogues.into_iter().flat_map(move |epilogue| {
            [
                epilogue.restore_lr.map(|at| (at, Cfi::Restore(30))),
                epilogue.steps[0].map(cfa),
                epilogue.steps[1].map(cfa),
                Some((epilogue.end, Cfi::DefCfaOffset(frame.into()))),
                lr_rule.map(|offset| {
                    (
                        epilogue.end,
                        Cfi::Offset {
                            register: 30,
                            offset,
                        },
                    )
                }),
            ]
            .into_iter()
            .flatten()
        }));
    direct::emit_body(
        out,
        &code.bytes,
        unwind,
        events,
        code.sites,
        |out, site| match site {
            Site::Call(callee) => {
                out.branch_name(
                    true,
                    if linux {
                        super::Name::Text(callee)
                    } else {
                        super::Name::Symbol(callee)
                    },
                );
                4
            }
            Site::Address { target, kind } => {
                let target = if linux {
                    target.to_owned()
                } else {
                    format!("_{target}")
                };
                out.symbolic(SymbolicInstruction::PageAddress {
                    register: 9,
                    kind,
                    target: target.clone(),
                });
                out.symbolic(SymbolicInstruction::PageOffset {
                    register: 9,
                    base: 9,
                    load: kind != PageKind::Direct,
                    kind,
                    target,
                });
                8
            }
        },
    );
    let end = format!(
        "{}{name}_end",
        if linux { ".L" } else { "L" },
        name = func.name
    );
    out.label(end.clone());
    if linux {
        out.directive(Directive::Size {
            name: func.name.clone(),
            expression: Expression::difference(end, &func.name),
        });
    }
    if unwind {
        out.directive(Directive::Cfi(Cfi::End));
    }
    crate::backend_profile::count(crate::backend_profile::Counter::DirectFunctions);
    Some(code.frame as usize)
}
