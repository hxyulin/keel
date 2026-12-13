//! Recognize direct tail calls. A caller whose entire direct-call closure is
//! independent of stack frames converts scalar tail calls to local callees.
//! Any other caller converts a tail call, to any callee, when no value in it
//! can address its own frame and every argument travels in a register.
use keel_ir::fxhash::FxHashMap;
use keel_ir::{Function, InstData, Module, Purpose, Signature, Type};

pub(crate) static TAIL_CALLS: crate::ModulePass = crate::ModulePass::scoped(
    "tail-calls",
    "recognize direct tail calls that cannot observe the caller's frame",
    |module, context| Some(run(module, context.enabled, true)),
);

// On x86-64, Size shares one epilogue among a function's returns; each tail
// call needs its own, so only the closure rule applies there.
pub(crate) static TAIL_CALLS_SIZE: crate::ModulePass = crate::ModulePass::scoped(
    "tail-calls-size",
    "recognize direct tail calls, keeping x86-64 epilogues shared",
    |module, context| {
        let frame_free = context.target != crate::VectorTarget::X86Sse2;
        Some(run(module, context.enabled, frame_free))
    },
);

// Six single-register arguments fit both supported native ABIs, regardless of
// their integer/FP mixture. Exclude vectors, split values and aggregate homes.
fn scalar(ty: Type) -> bool {
    matches!(
        ty,
        Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::F32 | Type::F64
    )
}

fn signature(sig: &Signature) -> bool {
    !sig.variadic
        && !sig.returns_twice
        && sig.x86_vector_abi.is_none()
        && sig.params.len() <= 6
        && sig.returns.len() <= 1
        && sig
            .params
            .iter()
            .chain(&sig.returns)
            .all(|p| p.purpose == Purpose::Normal && scalar(p.ty))
}

fn frame_independent_body(f: &Function) -> bool {
    if !signature(&f.sig)
        || f.attrs.optnone
        || f.attrs.naked
        || f.attrs.interrupt
        || f.personality.is_some()
    {
        return false;
    }
    // Use a positive list: a new instruction must establish that it cannot
    // observe the caller's frame before this pass starts accepting it.
    f.blocks()
        .all(|b| f.block_params(b).iter().all(|&v| scalar(f.value_type(v))))
        && f.layout_insts().all(|(_, i)| {
            f.inst_results(i).iter().all(|&v| scalar(f.value_type(v)))
                && matches!(
                    f.inst_data(i),
                    InstData::Iconst { .. }
                        | InstData::Fconst { .. }
                        | InstData::Unary { .. }
                        | InstData::Binary { .. }
                        | InstData::Overflow { .. }
                        | InstData::Select { .. }
                        | InstData::Convert { .. }
                        | InstData::Icmp { .. }
                        | InstData::Fcmp { .. }
                        | InstData::Jump { .. }
                        | InstData::Brif { .. }
                        | InstData::Switch { .. }
                        | InstData::Return { .. }
                        | InstData::Call { .. }
                        | InstData::ReturnCall { .. }
                        | InstData::Trap
                )
        })
}

fn run(module: &mut Module, enabled: &dyn Fn(&Function) -> bool, frame_free: bool) -> bool {
    let definitions: FxHashMap<_, _> = module
        .functions
        .iter()
        .enumerate()
        .filter(|(_, f)| f.local && !f.attrs.weak && !f.weak_odr)
        .map(|(i, f)| (f.name.clone(), i))
        .collect();
    let mut safe: Vec<_> = module
        .functions
        .iter()
        .map(frame_independent_body)
        .collect();
    let mut callers = vec![Vec::new(); module.functions.len()];
    for (i, f) in module.functions.iter().enumerate() {
        for (_, inst) in f.layout_insts() {
            let callee = match f.inst_data(inst) {
                InstData::Call { func, args } | InstData::ReturnCall { func, args } => {
                    if args.has_explicit_abi() {
                        safe[i] = false;
                    }
                    f.callee(*func)
                }
                _ => continue,
            };
            if let Some(&j) = definitions.get(&callee.name)
                && !callee.attrs.weak
                && callee.sig == module.functions[j].sig
            {
                callers[j].push(i);
            } else {
                safe[i] = false;
            }
        }
    }
    // Propagate uncertainty through cycles as well as acyclic call chains.
    let mut work: Vec<_> = safe
        .iter()
        .enumerate()
        .filter_map(|(i, &s)| (!s).then_some(i))
        .collect();
    while let Some(i) = work.pop() {
        for &caller in &callers[i] {
            if safe[caller] {
                safe[caller] = false;
                work.push(caller);
            }
        }
    }
    let mut changed = false;
    for (index, f) in module.functions.iter_mut().enumerate() {
        // A caller whose closure may observe frames can still branch to a
        // callee when no argument can point into its own frame.
        let frameless_args = frame_free && !safe[index] && frame_free_caller(f);
        if !(safe[index] || frameless_args) || f.attrs.no_sibling_calls || !enabled(f) {
            continue;
        }
        let mut uses = FxHashMap::default();
        for (_, inst) in f.layout_insts() {
            f.inst_data(inst).for_each_operand(|v| {
                *uses.entry(f.resolve(v)).or_insert(0usize) += 1;
            });
        }
        let mut sites = Vec::new();
        for b in f.blocks() {
            let insts = f.block_insts(b);
            let [.., call, ret] = insts else {
                continue;
            };
            let InstData::Call { func, args } = f.inst_data(*call) else {
                continue;
            };
            let InstData::Return { args: results } = f.inst_data(*ret) else {
                continue;
            };
            if f.inst_results(*call)
                .iter()
                .all(|v| uses.get(v) == Some(&1))
                // Both signatures already fit scalar argument registers. C
                // and Fast v1 share result locations; exact return metadata
                // also preserves narrow extension obligations across them.
                && f.callee(*func).sig.returns == f.sig.returns
                && f.call_contract(*call).is_none()
                && (!frameless_args
                    || (!args.has_explicit_abi() && register_signature(&f.callee(*func).sig)))
                && results.len() == f.inst_results(*call).len()
                && results
                    .iter()
                    .zip(f.inst_results(*call))
                    .all(|(&a, &b)| f.resolve(a) == f.resolve(b))
            {
                sites.push((*call, *ret, *func, args.clone()));
            }
        }
        for (call, ret, func, args) in sites {
            *f.inst_data_mut(ret) = InstData::ReturnCall { func, args };
            f.remove_inst(call);
            changed = true;
        }
    }
    changed
}

fn pointer_or_scalar(ty: Type) -> bool {
    ty == Type::Ptr || scalar(ty)
}

// Six single-register arguments and at most one result, as `signature`, but
// pointers too: the caller's frame is gone when the callee runs, and
// `frame_free_caller` proves no argument can point into it.
fn register_signature(sig: &Signature) -> bool {
    !sig.variadic
        && !sig.returns_twice
        && sig.x86_vector_abi.is_none()
        && sig.params.len() <= 6
        && sig.returns.len() <= 1
        && sig
            .params
            .iter()
            .chain(&sig.returns)
            .all(|p| p.purpose == Purpose::Normal && pointer_or_scalar(p.ty))
}

// No value in the function can hold an address in its own frame: it takes no
// stack slot address, allocates no dynamic stack, reads no frame or stack
// pointer, has no variadic save area and runs no inline assembly. A
// `returns_twice` call needs the frame to stay alive. Struct-return and
// by-value parameters keep their ABI handling in the epilogue.
fn frame_free_caller(f: &Function) -> bool {
    use keel_ir::Intrinsic;
    !f.sig.variadic
        && !f.sig.returns_twice
        && f.sig.x86_vector_abi.is_none()
        && f.sig.params.iter().all(|p| p.purpose == Purpose::Normal)
        && !f.attrs.optnone
        && !f.attrs.naked
        && !f.attrs.interrupt
        && f.personality.is_none()
        && f.layout_insts().all(|(_, i)| match f.inst_data(i) {
            InstData::StackAddr { .. }
            | InstData::AggregateVaArg { .. }
            | InstData::InlineAsm { .. }
            | InstData::X86RflagsRegion { .. }
            | InstData::Invoke { .. }
            | InstData::LandingPad { .. }
            | InstData::EhTypeid { .. } => false,
            InstData::Intrinsic { id, .. } => !matches!(
                id,
                Intrinsic::VaStart
                    | Intrinsic::StackAlloc
                    | Intrinsic::StackSave
                    | Intrinsic::StackRestore
                    | Intrinsic::FrameAddress
            ),
            InstData::Call { func, .. } | InstData::ReturnCall { func, .. } => {
                !f.callee(*func).sig.returns_twice
            }
            InstData::CallIndirect { sig, .. } | InstData::ReturnCallIndirect { sig, .. } => {
                !f.signature(*sig).returns_twice
            }
            InstData::Iconst { .. }
            | InstData::Fconst { .. }
            | InstData::F80const { .. }
            | InstData::Unary { .. }
            | InstData::Binary { .. }
            | InstData::VectorSplat { .. }
            | InstData::VectorUnary { .. }
            | InstData::Neon { .. }
            | InstData::VectorReduce { .. }
            | InstData::VectorBinary { .. }
            | InstData::VectorExtract { .. }
            | InstData::VectorInsert { .. }
            | InstData::VectorShuffle { .. }
            | InstData::VectorIcmp { .. }
            | InstData::VectorFcmp { .. }
            | InstData::VectorSelect { .. }
            | InstData::Overflow { .. }
            | InstData::Fma { .. }
            | InstData::Select { .. }
            | InstData::Convert { .. }
            | InstData::Icmp { .. }
            | InstData::Fcmp { .. }
            | InstData::Load { .. }
            | InstData::Store { .. }
            | InstData::AtomicLoad { .. }
            | InstData::AtomicStore { .. }
            | InstData::AtomicRmw { .. }
            | InstData::AtomicCas { .. }
            | InstData::Fence { .. }
            | InstData::VaArg { .. }
            | InstData::SymbolAddr { .. }
            | InstData::Jump { .. }
            | InstData::Brif { .. }
            | InstData::Switch { .. }
            | InstData::Return { .. }
            | InstData::Trap => true,
        })
}
