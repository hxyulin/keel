//! Pass aggregate arguments from SSA when the backend proves the same ABI
//! layout. For Size, load the remaining ones before the call.
use crate::aggregate_results::{Pieces, fold_bitcasts, join_halves, read_piece, scalar_bytes};
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{
    AbiParam, BinaryOp, Block, FuncRef, Function, InsertPoint, Inst, InstData, Intrinsic,
    MemoryFlags, Purpose, Signature, StackSlot, Type, Value,
};
use std::borrow::Cow;

pub(crate) struct Plan {
    pub signature: Signature,
    /// The registers or stack words of each byval argument to split.
    pub split: Vec<Option<Pieces>>,
    pub order: Vec<usize>,
    pub load: bool,
}

impl Plan {
    pub(crate) fn eligible(sig: &Signature) -> bool {
        sig.cc == keel_ir::CallConv::C
            && !sig.variadic
            && !sig.returns_twice
            && sig.x86_vector_abi.is_none()
            && sig
                .params
                .iter()
                .any(|p| matches!(p.purpose, Purpose::ByVal(_)))
    }

    pub(crate) fn new(
        sig: &Signature,
        split: Vec<Option<Pieces>>,
        order: Vec<usize>,
        prefer_loads: bool,
    ) -> Option<Self> {
        if split.iter().all(Option::is_none) {
            return None;
        }
        // If another byval copy stays implicit, moving loads could change
        // the order of potentially trapping reads.
        let load = prefer_loads
            && sig.params.iter().zip(&split).all(|(param, split)| {
                split.is_some() || !matches!(param.purpose, Purpose::ByVal(_))
            });
        let mut signature = sig.clone();
        signature.params.clear();
        for &index in &order {
            if let Some(Pieces { ty, count }) = split[index] {
                signature
                    .params
                    .extend(std::iter::repeat_n(AbiParam::new(ty), count));
            } else {
                signature.params.push(sig.params[index].clone());
            }
        }
        Some(Self {
            signature,
            split,
            order,
            load,
        })
    }
}

/// The last values stored into an aggregate's register: a value that holds all
/// of it at an offset, or one value for each half.
#[derive(Clone, Copy)]
enum Piece {
    Within(Value, usize),
    Halves(Value, Value),
}

#[derive(Default)]
struct Home {
    insts: Vec<Inst>,
    block: Option<Block>,
    /// Offset, width and value of each store in `block`.
    stores: Vec<(usize, usize, Value)>,
    usage: Option<((Inst, usize), Vec<Piece>)>,
    escaped: bool,
}

impl Home {
    fn observe(&mut self, block: Block, inst: Inst, index: usize, pieces: Pieces) {
        let found: Option<Vec<_>> = (0..pieces.count)
            .map(|piece| self.piece(piece * pieces.width(), pieces.width()))
            .collect();
        if self.block == Some(block)
            && self.usage.is_none()
            && let Some(found) = found
        {
            self.usage = Some(((inst, index), found));
        } else {
            self.escaped = true;
        }
    }

    fn piece(&self, offset: usize, width: usize) -> Option<Piece> {
        let mut halves = [None; 2];
        for &(at, bytes, value) in self.stores.iter().rev() {
            if at >= offset + width || at + bytes <= offset {
                continue;
            }
            let holds = at <= offset && offset + width <= at + bytes;
            if holds && halves == [None; 2] {
                return Some(Piece::Within(value, offset - at));
            }
            if (width, bytes) != (8, 4) || at < offset || at % 4 != 0 {
                return None;
            }
            let half = &mut halves[(at - offset) / 4];
            *half = half.or(Some(value));
            if let [Some(low), Some(high)] = halves {
                return Some(Piece::Halves(low, high));
            }
        }
        None
    }
}

pub(crate) fn promote<'f>(
    func: &'f Function,
    debug: bool,
    plan: impl Fn(&Signature) -> Option<Plan>,
) -> Cow<'f, Function> {
    if debug
        || func.num_stack_slots() == 0
        || func.num_values() > 100_000
        || func.debug_loc.is_some()
        || !func.debug_vars.is_empty()
        || func.personality.is_some()
        || func.sig.returns_twice
    {
        return Cow::Borrowed(func);
    }
    let mut plans: FxHashMap<_, _> = func
        .callees()
        .filter_map(|(id, callee)| {
            let mut plan = plan(&callee.sig)?;
            plan.load &= callee.attrs.contract.parameters.is_empty()
                && callee.attrs.contract.parameter_ranges.is_empty();
            Some((id, plan))
        })
        .collect();
    if plans.is_empty() {
        return Cow::Borrowed(func);
    }

    let mut homes = FxHashMap::<StackSlot, Home>::default();
    let mut addresses = FxHashMap::<Value, (StackSlot, usize)>::default();
    let mut calls = Vec::<(Inst, FuncRef)>::new();
    for (_, inst) in func.layout_insts() {
        match func.inst_data(inst) {
            InstData::InlineAsm { .. }
            | InstData::Intrinsic {
                id: Intrinsic::FrameAddress,
                ..
            } => {
                return Cow::Borrowed(func);
            }
            data if crate::lowering::returns_twice(func, data) => return Cow::Borrowed(func),
            InstData::Intrinsic {
                id: Intrinsic::StackAlloc | Intrinsic::StackSave | Intrinsic::StackRestore,
                ..
            } => {
                for plan in plans.values_mut() {
                    plan.load = false;
                }
            }
            InstData::Invoke { func, .. } | InstData::ReturnCall { func, .. } => {
                plans.remove(func);
            }
            InstData::Call { func: callee, args } if plans.contains_key(callee) => {
                if args.has_explicit_abi() || args.len() != plans[callee].split.len() {
                    plans.remove(callee);
                } else {
                    calls.push((inst, *callee));
                }
            }
            InstData::StackAddr { slot } => {
                let storage = func.stack_slot(*slot);
                let value = func.first_result(inst);
                if storage.size <= 32 && func.resolve(value) == value {
                    homes.entry(*slot).or_default().insts.push(inst);
                    addresses.insert(value, (*slot, 0));
                }
            }
            _ => {}
        }
    }
    calls.retain(|(_, callee)| plans.contains_key(callee));
    if calls.is_empty() || homes.is_empty() && plans.values().all(|plan| !plan.load) {
        return Cow::Borrowed(func);
    }

    for (_, inst) in func.layout_insts() {
        if let InstData::Binary {
            op: BinaryOp::Ptradd,
            args: [base, offset],
        } = *func.inst_data(inst)
            && let Some(&(slot, 0)) = addresses.get(&func.resolve(base))
            && let Some(offset @ 1..32) = crate::fold::iconst(func, offset)
        {
            let value = func.first_result(inst);
            if func.resolve(value) == value {
                homes.get_mut(&slot).unwrap().insts.push(inst);
                addresses.insert(value, (slot, offset as usize));
            }
        }
    }

    for (block, inst) in func.layout_insts() {
        if let Some(slot) = func.lifetime_marker_slot(inst)
            && let Some(home) = homes.get_mut(&slot)
        {
            home.stores.clear();
            home.insts.push(inst);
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
            InstData::Store { addr, value, flags }
                if !flags.volatile
                    && flags.align <= 8
                    && let Some(width) = scalar_bytes(func.value_type(*value)) =>
            {
                escape(*value);
                if let Some(&(slot, offset)) = addresses.get(&func.resolve(*addr)) {
                    let home = homes.get_mut(&slot).unwrap();
                    if home.block != Some(block) {
                        home.stores.clear();
                        home.block = Some(block);
                    }
                    home.stores.push((offset, width, func.resolve(*value)));
                    home.insts.push(inst);
                }
            }
            InstData::Call { func: callee, args } if plans.contains_key(callee) => {
                for (index, &value) in args.iter().enumerate() {
                    if let Some(&(slot, offset)) = addresses.get(&func.resolve(value)) {
                        let home = homes.get_mut(&slot).unwrap();
                        if offset == 0
                            && let Some(pieces) = plans[callee].split[index]
                            && func.stack_slot(slot).size as usize == pieces.count * pieces.width()
                        {
                            home.observe(block, inst, index, pieces);
                        } else {
                            home.escaped = true;
                        }
                    }
                }
            }
            data => data.for_each_operand(&mut escape),
        }
    }

    let isolated: FxHashMap<_, _> = homes
        .into_values()
        .filter_map(|home| {
            if !home.escaped {
                let (key, words) = home.usage?;
                Some((key, (words, home.insts)))
            } else {
                None
            }
        })
        .collect();
    let blocked: FxHashSet<_> = calls
        .iter()
        .filter(|(site, callee)| {
            let plan = &plans[callee];
            if plan.load {
                return func.call_contract(*site).is_some();
            }
            plan.split
                .iter()
                .enumerate()
                .any(|(index, split)| split.is_some() && !isolated.contains_key(&(*site, index)))
        })
        .map(|(_, callee)| *callee)
        .collect();
    let mut calls = calls
        .into_iter()
        .filter(|(_, callee)| !blocked.contains(callee))
        .peekable();
    if calls.peek().is_none() {
        return Cow::Borrowed(func);
    }
    let mut output = func.clone();
    let mut rewritten = FxHashSet::default();
    // A function has one declaration per callee, so every call to a changed
    // declaration must cross the exact same physical ABI as before.
    for (site, callee) in calls {
        let plan = &plans[&callee];
        if rewritten.insert(callee) {
            output.callee_mut(callee).sig = plan.signature.clone();
        }
        let InstData::Call { args, .. } = func.inst_data(site) else {
            unreachable!()
        };
        // Copy remaining byval arguments in their original evaluation order.
        // The layout's parameter order can differ when an argument is rolled
        // back to the stack while a later argument still occupies a register.
        let mut words: Vec<Option<Vec<Value>>> = vec![None; plan.split.len()];
        for (index, &arg) in args.iter().enumerate() {
            let Some(pieces) = plan.split[index] else {
                continue;
            };
            words[index] = if let Some((stored, insts)) = isolated.get(&(site, index)) {
                for &inst in insts {
                    output.remove_inst(inst);
                }
                let stored = stored.iter();
                Some(
                    stored
                        .map(|&piece| read_stored(&mut output, site, piece, pieces.ty))
                        .collect(),
                )
            } else {
                debug_assert!(plan.load);
                Some(load_pieces(&mut output, site, arg, pieces))
            };
        }
        let mut values = Vec::with_capacity(plan.signature.params.len());
        for &index in &plan.order {
            if let Some(words) = &words[index] {
                values.extend(words);
            } else {
                values.push(args[index]);
            }
        }
        let InstData::Call { args, .. } = output.inst_data_mut(site) else {
            unreachable!()
        };
        *args = values.into();
    }
    if rewritten.iter().any(|callee| {
        plans[callee]
            .split
            .iter()
            .flatten()
            .any(|p| p.ty.is_float())
    }) {
        fold_bitcasts(&mut output);
    }
    Cow::Owned(output)
}

fn read_stored(f: &mut Function, site: Inst, piece: Piece, ty: Type) -> Value {
    let (value, offset) = match piece {
        Piece::Within(value, offset) => (value, offset),
        Piece::Halves(low, high) => (join_halves(f, site, low, high), 0),
    };
    read_piece(f, site, value, offset, ty)
}

fn load_pieces(f: &mut Function, site: Inst, addr: Value, pieces: Pieces) -> Vec<Value> {
    let mut insert = |data| {
        let inst = f.insert_inst(InsertPoint::Before(site), data);
        f.first_result(inst)
    };
    (0..pieces.count)
        .map(|index| {
            let mut from = addr;
            if index != 0 {
                let offset = insert(InstData::iconst(Type::I64, (index * pieces.width()) as i64));
                from = insert(InstData::Binary {
                    op: BinaryOp::Ptradd,
                    args: [addr, offset],
                });
            }
            insert(InstData::Load {
                ty: pieces.ty,
                addr: from,
                flags: MemoryFlags::default(),
            })
        })
        .collect()
}
