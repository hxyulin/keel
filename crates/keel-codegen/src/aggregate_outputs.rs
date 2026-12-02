//! Pass two-word arguments from SSA when the backend proves the same ABI
//! layout. For Size, load the remaining pairs before the call.
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{
    AbiParam, BinaryOp, Block, FuncRef, Function, InsertPoint, Inst, InstData, Intrinsic,
    MemoryFlags, Purpose, Signature, StackSlot, Type, Value,
};
use std::borrow::Cow;

pub(crate) struct Plan {
    pub signature: Signature,
    pub split: Vec<bool>,
    pub order: Vec<usize>,
    pub load_pairs: bool,
}

impl Plan {
    pub(crate) fn eligible(sig: &Signature) -> bool {
        sig.cc == keel_ir::CallConv::C
            && !sig.variadic
            && !sig.returns_twice
            && sig.x86_vector_abi.is_none()
            && sig.params.iter().any(is_pair)
    }

    pub(crate) fn split_pairs(
        sig: &Signature,
        split: Vec<bool>,
        order: Vec<usize>,
        prefer_loads: bool,
    ) -> Option<Self> {
        if !split.contains(&true) {
            return None;
        }
        // If another byval copy stays implicit, moving loads could change
        // the order of potentially trapping reads.
        let load_pairs = prefer_loads
            && sig
                .params
                .iter()
                .zip(&split)
                .all(|(param, &split)| split || !matches!(param.purpose, Purpose::ByVal(_)));
        let mut signature = sig.clone();
        signature.params.clear();
        for &index in &order {
            if split[index] {
                signature
                    .params
                    .extend([AbiParam::new(Type::I64), AbiParam::new(Type::I64)]);
            } else {
                signature.params.push(sig.params[index].clone());
            }
        }
        Some(Self {
            signature,
            split,
            order,
            load_pairs,
        })
    }
}

pub(crate) fn is_pair(param: &AbiParam) -> bool {
    matches!(&param.purpose, Purpose::ByVal(l) if crate::aggregate_results::is_integer_pair(l))
}

#[derive(Default)]
struct Home {
    insts: Vec<Inst>,
    block: Option<Block>,
    words: [Option<Value>; 2],
    usage: Option<((Inst, usize), [Value; 2])>,
    escaped: bool,
}

impl Home {
    fn observe(&mut self, block: Block, inst: Inst, index: usize) {
        if self.block == Some(block)
            && let [Some(low), Some(high)] = self.words
            && self.usage.is_none()
        {
            self.usage = Some(((inst, index), [low, high]));
        } else {
            self.escaped = true;
        }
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
            plan.load_pairs &= callee.attrs.contract.parameters.is_empty()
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
                    plan.load_pairs = false;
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
                if storage.size == 16 && storage.align >= 8 && func.resolve(value) == value {
                    homes.entry(*slot).or_default().insts.push(inst);
                    addresses.insert(value, (*slot, 0));
                }
            }
            _ => {}
        }
    }
    calls.retain(|(_, callee)| plans.contains_key(callee));
    if calls.is_empty() || homes.is_empty() && plans.values().all(|plan| !plan.load_pairs) {
        return Cow::Borrowed(func);
    }

    for (_, inst) in func.layout_insts() {
        if let InstData::Binary {
            op: BinaryOp::Ptradd,
            args: [base, offset],
        } = *func.inst_data(inst)
            && let Some(&(slot, 0)) = addresses.get(&func.resolve(base))
            && crate::fold::iconst(func, offset) == Some(8)
        {
            let value = func.first_result(inst);
            if func.resolve(value) == value {
                homes.get_mut(&slot).unwrap().insts.push(inst);
                addresses.insert(value, (slot, 1));
            }
        }
    }

    for (block, inst) in func.layout_insts() {
        if let Some(slot) = func.lifetime_marker_slot(inst)
            && let Some(home) = homes.get_mut(&slot)
        {
            home.words = [None; 2];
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
                if !flags.volatile && flags.align <= 8 && func.value_type(*value) == Type::I64 =>
            {
                if let Some(&(slot, word)) = addresses.get(&func.resolve(*addr)) {
                    let home = homes.get_mut(&slot).unwrap();
                    if home.block != Some(block) {
                        home.words = [None; 2];
                        home.block = Some(block);
                    }
                    home.words[word] = Some(func.resolve(*value));
                    home.insts.push(inst);
                }
            }
            InstData::Call { func: callee, args } if plans.contains_key(callee) => {
                for (index, &value) in args.iter().enumerate() {
                    if let Some(&(slot, word)) = addresses.get(&func.resolve(value)) {
                        let home = homes.get_mut(&slot).unwrap();
                        if word == 0 && plans[callee].split[index] {
                            home.observe(block, inst, index);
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
            if plan.load_pairs {
                return func.call_contract(*site).is_some();
            }
            plan.split
                .iter()
                .enumerate()
                .any(|(index, &split)| split && !isolated.contains_key(&(*site, index)))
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
        let mut words = vec![None; plan.split.len()];
        for (index, &arg) in args.iter().enumerate() {
            if !plan.split[index] {
                continue;
            }
            words[index] = if let Some((pair, insts)) = isolated.get(&(site, index)) {
                for &inst in insts {
                    output.remove_inst(inst);
                }
                Some(*pair)
            } else {
                debug_assert!(plan.load_pairs);
                Some(load_pair(&mut output, site, arg))
            };
        }
        let mut values = Vec::with_capacity(plan.signature.params.len());
        for &index in &plan.order {
            if let Some(pair) = words[index] {
                values.extend(pair);
            } else {
                values.push(args[index]);
            }
        }
        let InstData::Call { args, .. } = output.inst_data_mut(site) else {
            unreachable!()
        };
        *args = values.into();
    }
    Cow::Owned(output)
}

fn load_pair(f: &mut Function, site: Inst, addr: Value) -> [Value; 2] {
    let at = InsertPoint::Before(site);
    let load = |addr| InstData::Load {
        ty: Type::I64,
        addr,
        flags: MemoryFlags::default(),
    };
    let low = f.insert_inst(at, load(addr));
    let offset = f.insert_inst(at, InstData::iconst(Type::I64, 8));
    let upper = f.insert_inst(
        at,
        InstData::Binary {
            op: BinaryOp::Ptradd,
            args: [addr, f.first_result(offset)],
        },
    );
    let high = f.insert_inst(at, load(f.first_result(upper)));
    [f.first_result(low), f.first_result(high)]
}
