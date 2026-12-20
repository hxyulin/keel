//! Keep register-returned aggregates in SSA when the caller's result home
//! has no observers beyond same-block loads. Indirect calls use a
//! separate signature so other sites can still materialize the pair.
use std::borrow::Cow;

use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{
    AbiParam, BinaryOp, Block, CallConv, ConvertOp, FuncRef, Function, InsertPoint, Inst, InstData,
    Intrinsic, Layout, MemoryFlags, Purpose, Signature, StackSlot, Type, Value, ValueDef,
};

/// Bound the shared aggregate promotion scans by the size of the input IR.
pub(crate) const MAX_PROMOTION_VALUES: usize = 100_000;

#[derive(Clone, Copy)]
enum CallSite {
    Direct(FuncRef),
    Indirect,
}

/// An aggregate in `count` registers that each hold one `ty`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pieces {
    pub(crate) ty: Type,
    pub(crate) count: usize,
}

impl Pieces {
    /// An aggregate of two eight-byte integers.
    pub(crate) fn pair(layout: &Layout) -> Option<Self> {
        is_integer_pair(layout).then_some(Self {
            ty: Type::I64,
            count: 2,
        })
    }

    /// The eight-byte words of an integer aggregate.
    pub(crate) fn words(layout: &Layout) -> Option<Self> {
        if layout.checked_size() == Some(8) && layout.align() <= 8 {
            return Some(Self {
                ty: Type::I64,
                count: 1,
            });
        }
        Self::pair(layout)
    }

    pub(crate) fn width(self) -> usize {
        self.ty.bytes().expect("a scalar register") as usize
    }

    /// Whether one piece, or two four-byte ones, hold `width` bytes at `offset`.
    fn hold(self, offset: usize, width: usize) -> bool {
        offset + width <= self.count * self.width()
            && (offset % self.width() + width <= self.width()
                || (self.width(), width, offset % 4) == (4, 8, 0))
    }
}

/// Reports how the target returns an aggregate in registers without passing
/// a hidden address, so that the other arguments keep their places.
pub(crate) type ResultPieces = fn(&Layout) -> Option<Pieces>;

fn register_result(sig: &Signature, pieces: ResultPieces) -> Option<Pieces> {
    if sig.cc != CallConv::C
        || sig.variadic
        || sig.returns_twice
        || !sig.returns.is_empty()
        || sig.x86_vector_abi.is_some()
    {
        return None;
    }
    match &sig.params.first()?.purpose {
        Purpose::Sret(layout) => pieces(layout),
        _ => None,
    }
}

fn use_register_results(sig: &mut Signature, pieces: Pieces) {
    sig.params.remove(0);
    sig.returns = vec![AbiParam::new(pieces.ty); pieces.count];
}

pub(crate) fn scalar_bytes(ty: Type) -> Option<usize> {
    match ty {
        Type::Ptr => Some(8),
        Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::F32 | Type::F64 => {
            Some(ty.bytes()? as usize)
        }
        _ => None,
    }
}

#[derive(Default)]
struct Home {
    base: Option<Inst>,
    /// Constant offsets from the base. Each offset has one address.
    offsets: Vec<(Inst, usize)>,
    result: Option<(Inst, Block, Pieces)>,
    loads: Vec<(Inst, usize)>,
    markers: Vec<Inst>,
    invalidated: bool,
    escaped: bool,
}

/// Keep one copy of the IR across result, exit and argument promotion.
/// Each later pass edits this function only after checking eligibility.
pub(crate) fn promote(func: &Function, debug: bool, pieces: ResultPieces) -> Cow<'_, Function> {
    if debug
        || func.num_stack_slots() == 0
        || func.num_values() > MAX_PROMOTION_VALUES
        || func.debug_loc.is_some()
        || !func.debug_vars.is_empty()
        || func.personality.is_some()
        || func.sig.returns_twice
    {
        return Cow::Borrowed(func);
    }
    let candidates: FxHashMap<_, _> = func
        .callees()
        .filter(|(_, callee)| {
            callee.attrs.contract.parameters.is_empty()
                && callee.attrs.contract.parameter_ranges.is_empty()
        })
        .filter_map(|(id, callee)| Some((id, register_result(&callee.sig, pieces)?)))
        .collect();
    if candidates.is_empty()
        && !func
            .signatures()
            .any(|(_, sig)| register_result(sig, pieces).is_some())
    {
        return Cow::Borrowed(func);
    }

    let mut homes = FxHashMap::<StackSlot, Home>::default();
    let mut addresses = FxHashMap::<Value, (StackSlot, usize)>::default();
    let mut calls = Vec::<(Inst, CallSite, Pieces)>::new();
    let mut blocked = FxHashSet::default();
    for (_, inst) in func.layout_insts() {
        match func.inst_data(inst) {
            InstData::InlineAsm { .. }
            | InstData::AggregateVaArg { .. }
            | InstData::Intrinsic {
                id: Intrinsic::FrameAddress,
                ..
            } => {
                return Cow::Borrowed(func);
            }
            data if crate::lowering::returns_twice(func, data) => {
                return Cow::Borrowed(func);
            }
            InstData::Invoke { func, .. } | InstData::ReturnCall { func, .. } => {
                blocked.insert(*func);
            }
            InstData::Call { func, args } if candidates.contains_key(func) => {
                if args.has_explicit_abi() {
                    blocked.insert(*func);
                } else {
                    calls.push((inst, CallSite::Direct(*func), candidates[func]));
                }
            }
            InstData::CallIndirect { sig, args, .. } if !args.has_explicit_abi() => {
                if let Some(pieces) = register_result(func.signature(*sig), pieces) {
                    calls.push((inst, CallSite::Indirect, pieces));
                }
            }
            InstData::StackAddr { slot } => {
                let storage = func.stack_slot(*slot);
                let value = func.first_result(inst);
                if storage.size <= 32 && func.resolve(value) == value {
                    let home = homes.entry(*slot).or_default();
                    home.escaped |= home.base.replace(inst).is_some();
                    addresses.insert(value, (*slot, 0));
                }
            }
            _ => {}
        }
    }
    calls.retain(
        |(_, site, _)| !matches!(site, CallSite::Direct(callee) if blocked.contains(callee)),
    );
    if calls.is_empty() || homes.is_empty() {
        return Cow::Borrowed(func);
    }

    for (_, inst) in func.layout_insts() {
        let InstData::Binary {
            op: BinaryOp::Ptradd,
            args: [base, offset],
        } = *func.inst_data(inst)
        else {
            continue;
        };
        if let Some(&(slot, 0)) = addresses.get(&func.resolve(base))
            && let Some(offset @ 1..32) = crate::fold::iconst(func, offset)
        {
            let value = func.first_result(inst);
            let offset = offset as usize;
            if func.resolve(value) == value {
                let home = homes.get_mut(&slot).unwrap();
                home.escaped |= home.offsets.iter().any(|&(_, other)| other == offset);
                home.offsets.push((inst, offset));
                addresses.insert(value, (slot, offset));
            }
        }
    }

    let calls_by_inst: FxHashMap<_, _> = calls
        .iter()
        .map(|&(inst, site, pieces)| (inst, (site, pieces)))
        .collect();
    for (block, inst) in func.layout_insts() {
        if let Some(slot) = func.lifetime_marker_slot(inst) {
            if let Some(home) = homes.get_mut(&slot) {
                home.markers.push(inst);
                home.invalidated |= home.result.is_some();
            }
            continue;
        }
        let mut escape = |value| {
            if let Some(&(slot, _)) = addresses.get(&func.resolve(value)) {
                homes.get_mut(&slot).unwrap().escaped = true;
            }
        };
        match func.inst_data(inst) {
            InstData::Binary {
                op: BinaryOp::Ptradd,
                ..
            } if addresses.contains_key(&func.first_result(inst)) => {}
            data @ (InstData::Call { args, .. } | InstData::CallIndirect { args, .. })
                if calls_by_inst.contains_key(&inst) =>
            {
                if let InstData::CallIndirect { callee, .. } = data {
                    escape(*callee);
                }
                if let Some(&(slot, 0)) = addresses.get(&func.resolve(args[0])) {
                    let home = homes.get_mut(&slot).unwrap();
                    let pieces = calls_by_inst[&inst].1;
                    home.escaped |= home.result.replace((inst, block, pieces)).is_some()
                        || func.stack_slot(slot).size as usize != pieces.width() * pieces.count;
                }
                for &value in args.iter().skip(usize::from(matches!(
                    addresses.get(&func.resolve(args[0])),
                    Some((_, 0))
                ))) {
                    if let Some(&(slot, _)) = addresses.get(&func.resolve(value)) {
                        homes.get_mut(&slot).unwrap().escaped = true;
                    }
                }
            }
            InstData::Load { ty, addr, flags } if !flags.volatile && flags.align <= 8 => {
                if let Some(&(slot, offset)) = addresses.get(&func.resolve(*addr)) {
                    let home = homes.get_mut(&slot).unwrap();
                    let value = func.first_result(inst);
                    if !home.invalidated
                        && let Some((_, from, pieces)) = home.result
                        && from == block
                        && let Some(width) = scalar_bytes(*ty)
                        && pieces.hold(offset, width)
                        && func.resolve(value) == value
                    {
                        home.loads.push((inst, offset));
                    } else {
                        home.escaped = true;
                    }
                }
            }
            data => data.for_each_operand(&mut escape),
        }
    }

    let isolated: FxHashMap<_, _> = homes
        .into_values()
        .filter(|home| !home.escaped && !home.loads.is_empty())
        .filter_map(|home| home.result.map(|(site, ..)| (site, home)))
        .collect();
    if isolated.is_empty() {
        return Cow::Borrowed(func);
    }
    let chosen: FxHashSet<_> = isolated
        .keys()
        .filter_map(|site| match calls_by_inst[site].0 {
            CallSite::Direct(callee) => Some(callee),
            CallSite::Indirect => None,
        })
        .collect();
    let floats = calls.iter().any(|(.., pieces)| pieces.ty.is_float());
    let mut output = func.clone();
    for &callee in &chosen {
        use_register_results(&mut output.callee_mut(callee).sig, candidates[&callee]);
    }

    // A function has one declaration per direct callee. Rewrite each use of
    // a changed declaration, materializing the result at the original address
    // whenever later instructions can still observe its storage.
    for (site, call, pieces) in calls {
        let (addr, data) = match (call, func.inst_data(site)) {
            (CallSite::Direct(callee), InstData::Call { args, .. }) => {
                if !chosen.contains(&callee) {
                    continue;
                }
                (
                    args[0],
                    InstData::Call {
                        func: callee,
                        args: args.iter().copied().skip(1).collect::<Vec<_>>().into(),
                    },
                )
            }
            (CallSite::Indirect, InstData::CallIndirect { sig, callee, args }) => {
                if !isolated.contains_key(&site) {
                    continue;
                }
                // Other call sites may still need the original result home.
                let mut sig = func.signature(*sig).clone();
                use_register_results(&mut sig, pieces);
                (
                    args[0],
                    InstData::CallIndirect {
                        sig: output.import_signature(sig),
                        callee: *callee,
                        args: args.iter().copied().skip(1).collect::<Vec<_>>().into(),
                    },
                )
            }
            _ => unreachable!("recorded call site"),
        };
        let at = InsertPoint::Before(site);
        let new = output.insert_inst(at, data);
        let registers = output.inst_results(new).to_vec();
        if let Some(home) = isolated.get(&site) {
            for &(load, offset) in &home.loads {
                let index = offset / pieces.width();
                let ty = output.value_type(output.first_result(load));
                let mut register = registers[index];
                if scalar_bytes(ty) > Some(pieces.width()) {
                    register = join_halves(&mut output, load, register, registers[index + 1]);
                }
                let value = read_piece(&mut output, load, register, offset % pieces.width(), ty);
                output.replace_all_uses(output.first_result(load), value);
                output.remove_inst(load);
            }
            for &marker in &home.markers {
                output.remove_inst(marker);
            }
            for &(offset, _) in &home.offsets {
                output.remove_inst(offset);
            }
            output.remove_inst(home.base.unwrap());
        } else {
            for (index, value) in registers.into_iter().enumerate() {
                let mut to = addr;
                if index != 0 {
                    let offset = (index * pieces.width()) as i64;
                    let offset = output.insert_inst(at, InstData::iconst(Type::I64, offset));
                    let address = InstData::Binary {
                        op: BinaryOp::Ptradd,
                        args: [addr, output.first_result(offset)],
                    };
                    let address = output.insert_inst(at, address);
                    to = output.first_result(address);
                }
                let store = InstData::Store {
                    value,
                    addr: to,
                    flags: MemoryFlags::default(),
                };
                output.insert_inst(at, store);
            }
        }
        output.remove_inst(site);
    }
    if floats {
        fold_bitcasts(&mut output);
    }
    Cow::Owned(output)
}

pub(crate) fn is_integer_pair(layout: &Layout) -> bool {
    matches!(layout, Layout::Array(t, 2) if **t == Layout::Scalar(Type::I64))
        || matches!(layout, Layout::Struct(fs) if fs.as_slice() == [Layout::Scalar(Type::I64), Layout::Scalar(Type::I64)])
}

/// Return the registers directly when the virtual result address is only
/// used by exact scalar stores in return blocks.
pub(crate) fn promote_exits(
    func: &mut Cow<'_, Function>,
    debug: bool,
    goal: crate::CodegenGoal,
    pieces: ResultPieces,
) {
    let Some(pieces) = register_result(&func.sig, pieces) else {
        return;
    };
    if debug
        || !matches!(goal, crate::CodegenGoal::Speed | crate::CodegenGoal::Size)
        || func.num_values() > MAX_PROMOTION_VALUES
        // Exposing both words to allocation can increase code size in
        // large functions. Keep the smaller budget for the size preset.
        || (goal == crate::CodegenGoal::Size && func.num_values() > 10_000)
        || func.debug_loc.is_some()
        || !func.debug_vars.is_empty()
        || func.debug_return.is_some()
        || func.personality.is_some()
        || func.attrs.optnone
        || func.attrs.naked
        || func.attrs.interrupt
        || !func.attrs.contract.parameters.is_empty()
        || !func.attrs.contract.parameter_ranges.is_empty()
        || !func.restrict_params.is_empty()
    {
        return;
    }
    let Some(entry) = func.entry_block() else {
        return;
    };
    let low = func.block_params(entry)[0];
    if func.resolve(low) != low {
        return;
    }

    let mut upper = FxHashMap::default();
    for (_, inst) in func.layout_insts() {
        let data = func.inst_data(inst);
        if matches!(
            data,
            InstData::InlineAsm { .. }
                | InstData::Intrinsic {
                    id: Intrinsic::FrameAddress,
                    ..
                }
                | InstData::ReturnCall { .. }
                | InstData::ReturnCallIndirect { .. }
        ) || crate::lowering::returns_twice(func, data)
            || data.branch_dests().iter().any(|dest| dest.block == entry)
        {
            return;
        }
        if let InstData::Binary {
            op: BinaryOp::Ptradd,
            args: [base, offset],
        } = *data
            && func.resolve(base) == low
            && let Some(offset) = crate::fold::iconst(func, offset)
            && (1..(pieces.count * pieces.width()) as i64).contains(&offset)
        {
            let high = func.first_result(inst);
            if func.resolve(high) != high {
                return;
            }
            upper.insert(high, (inst, offset as usize));
        }
    }

    let mut exits = Vec::new();
    for block in func.blocks() {
        let mut stores = Vec::<(usize, usize, Inst, Value)>::new();
        for &inst in func.block_insts(block) {
            let data = func.inst_data(inst);
            match data {
                InstData::Binary {
                    op: BinaryOp::Ptradd,
                    ..
                } if upper.contains_key(&func.first_result(inst)) => {}
                InstData::Store { addr, value, flags }
                    if func.resolve(*addr) == low || upper.contains_key(&func.resolve(*addr)) =>
                {
                    let offset = upper
                        .get(&func.resolve(*addr))
                        .map_or(0, |&(_, offset)| offset);
                    let stored = func.resolve(*value);
                    if flags.volatile
                        || flags.align > 8
                        || stored == low
                        || upper.contains_key(&stored)
                    {
                        return;
                    }
                    let Some(width) = scalar_bytes(func.value_type(*value)) else {
                        return;
                    };
                    let overlaps = |&(at, bytes, ..): &(usize, usize, Inst, Value)| {
                        at < offset + width && offset < at + bytes
                    };
                    if stores.iter().any(overlaps) {
                        return;
                    }
                    stores.push((offset, width, inst, *value));
                }
                InstData::Return { .. } => {
                    let mut values = Vec::with_capacity(pieces.count);
                    for index in 0..pieces.count {
                        let offset = index * pieces.width();
                        let whole = stores.iter().find(|&&(at, bytes, ..)| {
                            at <= offset && offset + pieces.width() <= at + bytes
                        });
                        let Some(&(at, _, store, value)) = whole else {
                            return;
                        };
                        values.push((store, value, offset - at));
                    }
                    exits.push((inst, values, std::mem::take(&mut stores)));
                }
                _ => {
                    let mut escaped = false;
                    data.for_each_operand(|operand| {
                        let operand = func.resolve(operand);
                        escaped |= operand == low || upper.contains_key(&operand);
                    });
                    if escaped {
                        return;
                    }
                }
            }
        }
        if !stores.is_empty() {
            return;
        }
    }
    if exits.is_empty() {
        return;
    }

    let output = func.to_mut();
    use_register_results(&mut output.sig, pieces);
    output.remove_block_param(entry, 0);
    for (ret, values, stores) in exits {
        let args = values
            .into_iter()
            .map(|(store, value, offset)| read_piece(output, store, value, offset, pieces.ty))
            .collect();
        for (_, _, store, _) in stores {
            output.remove_inst(store);
        }
        output.replace_inst(ret, InstData::Return { args });
    }
    for (inst, _) in upper.into_values() {
        output.remove_inst(inst);
    }
    if pieces.ty.is_float() {
        fold_bitcasts(output);
    }
}

/// The `ty` stored `offset` bytes into `register`'s value.
pub(crate) fn read_piece(
    f: &mut Function,
    before: Inst,
    register: Value,
    offset: usize,
    ty: Type,
) -> Value {
    let from = f.value_type(register);
    if from == ty {
        return register;
    }
    let mut insert = |data| {
        let inst = f.insert_inst(InsertPoint::Before(before), data);
        f.first_result(inst)
    };
    let convert = |op, ty, arg| InstData::Convert { op, ty, arg };
    let word = if from.bytes() == Some(4) {
        Type::I32
    } else {
        Type::I64
    };
    let mut bits = match from {
        Type::Ptr => insert(convert(ConvertOp::PtrToInt, word, register)),
        Type::F32 | Type::F64 => insert(convert(ConvertOp::Bitcast, word, register)),
        _ => register,
    };
    if offset != 0 {
        let shift = insert(InstData::iconst(word, (offset * 8) as i64));
        bits = insert(InstData::Binary {
            op: BinaryOp::Ushr,
            args: [bits, shift],
        });
    }
    let narrow = match ty {
        Type::F32 => Type::I32,
        Type::F64 | Type::Ptr => Type::I64,
        ty => ty,
    };
    if narrow != word {
        bits = insert(convert(ConvertOp::Trunc, narrow, bits));
    }
    match ty {
        Type::Ptr => insert(convert(ConvertOp::IntToPtr, ty, bits)),
        Type::F32 | Type::F64 => insert(convert(ConvertOp::Bitcast, ty, bits)),
        _ => bits,
    }
}

/// Removes bitcasts that undo each other, and the ones left without a use.
/// The optimizer copies aggregates as integers, so a float that is now in a
/// register is cast there and back.
pub(crate) fn fold_bitcasts(f: &mut Function) {
    let bitcast = |f: &Function, inst| match *f.inst_data(inst) {
        InstData::Convert {
            op: ConvertOp::Bitcast,
            arg,
            ..
        } => Some(f.resolve(arg)),
        _ => None,
    };
    let mut casts: Vec<_> = f
        .layout_insts()
        .map(|(_, inst)| inst)
        .filter(|&inst| bitcast(f, inst).is_some())
        .collect();
    casts.retain(|&cast| {
        let value = f.first_result(cast);
        let original = match f.value_def(bitcast(f, cast).expect("filtered above")) {
            ValueDef::Result(inner, _) => bitcast(f, inner),
            _ => None,
        };
        match original {
            Some(original) if f.value_type(original) == f.value_type(value) => {
                f.replace_all_uses(value, original);
                f.remove_inst(cast);
                false
            }
            _ => true,
        }
    });
    let mut used = FxHashSet::default();
    for (_, inst) in f.layout_insts() {
        f.inst_data(inst).for_each_operand(|v| {
            used.insert(f.resolve(v));
        });
    }
    for cast in casts {
        if !used.contains(&f.first_result(cast)) {
            f.remove_inst(cast);
        }
    }
}

/// The eight bytes of two four-byte values.
pub(crate) fn join_halves(f: &mut Function, before: Inst, low: Value, high: Value) -> Value {
    let [low, high] = [low, high].map(|half| read_piece(f, before, half, 0, Type::I32));
    let mut insert = |data| {
        let inst = f.insert_inst(InsertPoint::Before(before), data);
        f.first_result(inst)
    };
    let [low, high] = [low, high].map(|arg| {
        insert(InstData::Convert {
            op: ConvertOp::Uext,
            ty: Type::I64,
            arg,
        })
    });
    let shift = insert(InstData::iconst(Type::I64, 32));
    let high = insert(InstData::Binary {
        op: BinaryOp::Shl,
        args: [high, shift],
    });
    insert(InstData::Binary {
        op: BinaryOp::Or,
        args: [low, high],
    })
}

#[cfg(test)]
mod tests {
    use super::{Pieces, promote_exits};
    use crate::CodegenGoal;
    use std::borrow::Cow;

    const PAIR: &str = "decl @observe(ptr) cc(c)\n\
            func @pair(ptr sret {i64,i64},i64,i64) cc(c) {\n\
            block0(v0:ptr,v1:i64,v2:i64):\n\
                v3 = iconst.i64 8\n\
                v4 = ptradd v0,v3\n\
                store v1,v0\n\
                store v2,v4\n\
                return\n\
            }";

    #[test]
    fn speed_promotes_register_returns_beyond_the_size_budget() {
        use keel_ir::{InsertPoint, InstData, Type};

        let mut module = keel_ir::parse(PAIR).unwrap();
        let f = &mut module.functions[0];
        let ret = *f.block_insts(f.entry_block().unwrap()).last().unwrap();
        while f.num_values() <= 10_000 {
            f.insert_inst(InsertPoint::Before(ret), InstData::iconst(Type::I64, 0));
        }
        let mut size = Cow::Borrowed(&*f);
        promote_exits(&mut size, false, CodegenGoal::Size, Pieces::pair);
        assert!(matches!(size, Cow::Borrowed(_)));

        let mut speed = Cow::Borrowed(&*f);
        promote_exits(&mut speed, false, CodegenGoal::Speed, Pieces::pair);
        keel_ir::verify(&speed).unwrap();
        assert_eq!(speed.sig.returns.len(), 2);
    }

    #[test]
    fn a_register_return_home_must_have_no_observers() {
        let module = keel_ir::parse(PAIR).unwrap();
        keel_ir::verify_module(&module).unwrap();
        for goal in [CodegenGoal::Speed, CodegenGoal::Size] {
            let mut promoted = Cow::Borrowed(&module.functions[0]);
            promote_exits(&mut promoted, false, goal, Pieces::pair);
            let Cow::Owned(promoted) = promoted else {
                panic!("two register results expected for {goal:?}");
            };
            keel_ir::verify(&promoted).unwrap();
            assert_eq!(promoted.sig.returns.len(), 2);

            for replacement in ["store volatile v1,v0", "call @observe(v0)\nstore v1,v0"] {
                let module = keel_ir::parse(&PAIR.replace("store v1,v0", replacement)).unwrap();
                keel_ir::verify_module(&module).unwrap();
                let mut candidate = Cow::Borrowed(&module.functions[0]);
                promote_exits(&mut candidate, false, goal, Pieces::pair);
                assert!(
                    matches!(candidate, Cow::Borrowed(_)),
                    "{goal:?}: {replacement}",
                );
            }
        }
    }
}
