//! The phases of [`FunctionCompiler::new`], in the order it runs them:
//! preflight checks, vector shape, the call area at the bottom of the
//! frame, selection and its covers, allocation, spill homes, the fixed
//! system slots, inline assembly plans, and the frame size.
use super::*;
use crate::cover::Cover;
use crate::stack_frame::{reserve, sized_spills};

/// Scalar and vector formats in the function, and their frame requirements.
pub(super) struct FunctionShape {
    /// The widest vector an ABI wrapper passes in registers, or 0.
    pub wrapper_bytes: u32,
    pub simd_bytes: u32,
    pub simd_bits: u16,
    pub wide_vectors: bool,
    pub has_i128: bool,
    pub has_f80: bool,
    pub frame_align: usize,
    pub frame_register: Option<u8>,
}

impl FunctionShape {
    pub fn of(
        func: &Function,
        facts: &crate::kinds::FunctionFacts<'_>,
        call_alignment: usize,
    ) -> Self {
        let abi_align = |sig: &keel_ir::Signature| {
            sig.params
                .iter()
                .chain(&sig.returns)
                .filter_map(|p| {
                    p.layout()
                        .map(|l| l.align() as usize)
                        .or_else(|| matches!(p.ty, Type::I128 | Type::F80).then_some(16))
                })
                .max()
                .unwrap_or(call_alignment)
        };
        let wrappers = |sig: &keel_ir::Signature| {
            sig.params
                .iter()
                .chain(&sig.returns)
                .filter_map(|p| p.layout())
                .filter_map(
                    |layout| match sysv::aggregate_policy(layout, sig.x86_vector_abi) {
                        sysv::ProducerAggregate::Vector(ty) => Some(ty),
                        _ => None,
                    },
                )
                .map(|t| t.bytes().unwrap())
                .max()
                .unwrap_or(0)
        };
        let wrapper_bytes = std::iter::once(wrappers(&func.sig))
            .chain(func.callees().map(|(_, d)| wrappers(&d.sig)))
            .chain(func.signatures().map(|(_, s)| wrappers(s)))
            .max()
            .unwrap_or(0);
        let mut abi_align = std::iter::once(abi_align(&func.sig))
            .chain(func.callees().map(|(_, d)| abi_align(&d.sig)))
            .chain(func.signatures().map(|(_, s)| abi_align(s)))
            .max()
            .unwrap_or(call_alignment);
        // The strictest alignment of an argument or `va_arg` aggregate.
        for &inst in &facts.calls {
            let args = func.inst_data(inst).call_args().expect("a call");
            for (i, &arg) in args.iter().enumerate() {
                if let Some(layout) = args.abi(i).and_then(|p| p.layout()) {
                    abi_align = abi_align.max(layout.align() as usize);
                } else if call_alignment == 8
                    && matches!(func.value_type(func.resolve(arg)), Type::I128 | Type::F80)
                {
                    abi_align = abi_align.max(16);
                }
            }
        }
        if facts.kinds.aggregate_va_arg {
            for (_, inst) in func.layout_insts() {
                if let InstData::AggregateVaArg { layout, .. } = func.inst_data(inst) {
                    abi_align = abi_align.max(layout.align() as usize);
                }
            }
        }
        // The widest vector parameter or result. Each is in the value table:
        // when nothing there is wider than the floor, the walk cannot raise it.
        let vector_bytes = |value: Value| {
            func.value_type(func.resolve(value))
                .vector()
                .map_or(0, |v| v.bytes())
        };
        let mut vector_align = wrapper_bytes.max(call_alignment as u32);
        let mut has_i128 = false;
        let mut has_f80 = false;
        let mut wider_vector = false;
        for ty in func.value_types() {
            has_i128 |= ty == Type::I128;
            has_f80 |= ty == Type::F80;
            wider_vector |= ty
                .vector()
                .is_some_and(|shape| shape.bytes() > vector_align);
        }
        if wider_vector {
            for block in func.blocks() {
                for &param in func.block_params(block) {
                    vector_align = vector_align.max(vector_bytes(param));
                }
                for &inst in func.block_insts(block) {
                    for &result in func.inst_results(inst) {
                        vector_align = vector_align.max(vector_bytes(result));
                    }
                }
            }
        }
        let simd_bytes = vector_align.max(16);
        let simd_bits = (simd_bytes * 8) as u16;
        let wide_vectors = simd_bytes >= 32;
        // `stack_alloc` promises 16-byte storage, and the variadic SIMD
        // save area is written with MOVAPS.
        let local_minimum =
            if (func.sig.variadic && !func.attrs.x86_no_sse) || facts.kinds.stack_alloc {
                16
            } else {
                call_alignment
            };
        let frame_align = func
            .stack_slots()
            .map(|(_, s)| s.align as usize)
            .max()
            .unwrap_or(local_minimum)
            .max(local_minimum)
            .max(vector_align as usize)
            .max(abi_align);
        let frame_register = (frame_align > call_alignment).then_some(15);
        Self {
            wrapper_bytes,
            simd_bytes,
            simd_bits,
            wide_vectors,
            has_i128,
            has_f80,
            frame_align,
            frame_register,
        }
    }
}

/// Rejects what the backend cannot lower: unsupported signatures and
/// instructions, malformed FLAGS regions, and illegal intrinsics.
pub(super) fn preflight(
    func: &Function,
    features: keel_asm_ir::x86::Features,
) -> Result<(), String> {
    let not_yet = |what: &str| format!("{what} not supported on x86-64 yet");
    if func.attrs.x86_no_x87
        && (func
            .sig
            .params
            .iter()
            .chain(&func.sig.returns)
            .any(|p| p.ty == Type::F80)
            || func.layout_insts().any(|(_, i)| {
                let mut uses_x87 = func
                    .inst_results(i)
                    .iter()
                    .any(|&v| func.value_type(v) == Type::F80);
                func.inst_data(i)
                    .for_each_operand(|v| uses_x87 |= func.value_type(v) == Type::F80);
                uses_x87
            }))
    {
        return Err("x86 x87 register use is disabled".into());
    }
    if let Some(error) =
        func.layout_insts().find_map(|(_, i)| {
            match func.inst_data(i) {
            InstData::VaArg { ty: Type::I128, .. } => {
                Some("va_arg.i128 requires AArch64".into())
            }
            data if !features.cx16 && crate::lowering::wide_atomic(func, data) => Some(
            "i128 atomics require CX16: compile with `--cpu-level v2` or `--target-features cx16`"
                .into(),
        ),
            _ => None,
        }
        })
    {
        return Err(error);
    }
    let (CallConv::C | CallConv::Fast) = func.sig.cc;
    match func.sig.returns.as_slice() {
        [] => {}
        // clang assumes the callee extends these to 32 bits.
        [
            AbiParam {
                ty: Type::I8 | Type::I16,
                ext: ArgExt::None,
                ..
            },
        ] if func.sig.cc == CallConv::C => {
            return Err(
                "an i8/i16 return value needs `sext` or `uext`: C callers expect 32 bits".into(),
            );
        }
        [_] => {}
        _ => {
            sysv::multi_result_locs(&func.sig)?;
        }
    }
    if func.personality.is_some() {
        return Err(not_yet("exceptions are"));
    }
    for (_, inst) in func.layout_insts() {
        if let InstData::X86RflagsRegion { plan, args } = func.inst_data(inst) {
            keel_ir::rflags_region::analyze(plan).map_err(|e| e.to_string())?;
            if args.len() != plan.captures.len()
                || args
                    .iter()
                    .any(|&v| func.value_type(func.resolve(v)) != Type::I64)
                || func.inst_results(inst).len() != plan.observations
                || func
                    .inst_results(inst)
                    .iter()
                    .any(|&v| func.value_type(v) != Type::I64)
            {
                return Err("FLAGS region exact I64 capture/result signature mismatch".into());
            }
        }
        if let InstData::Intrinsic { id, args } = func.inst_data(inst) {
            if id.is_aarch64_target() {
                return Err(format!(
                    "{id} is an AArch64 intrinsic, not supported on x86-64"
                ));
            }
            if let Some(family) = id.x86_family() {
                intrinsic_family::validate(family, func, *id, args, features)?;
            }
        }
        if let Some(what) = unsupported(func, inst) {
            return Err(format!(
                "`{}`: {what} not supported on x86-64 yet",
                func.display_inst(inst)
            ));
        }
    }
    Ok(())
}

/// A tail call jumps to the callee with our caller's return address on
/// the stack, so its stack arguments go where ours came in: they must fit
/// there. Register-only single-vector wrappers also fit.
pub(super) fn check_guaranteed_tails(
    facts: &crate::kinds::FunctionFacts<'_>,
    named: &sysv::Placement,
    call_alignment: usize,
) -> Result<(), String> {
    let func = facts.func;
    for (inst, args, sig) in facts.tail_calls() {
        let placement = sysv::signature_arg_locs(sig, &arg_kinds(func, sig, args));
        if placement.stack > named.stack {
            return Err(format!(
                "`{}`: guaranteed tail outgoing stack area grows from {} to {} bytes",
                func.display_inst(inst),
                named.stack,
                placement.stack
            ));
        }
        let incoming_alignment = named.stack_align(call_alignment as u32);
        let outgoing_alignment = placement.stack_align(call_alignment as u32);
        if outgoing_alignment > incoming_alignment {
            return Err(format!(
                "`{}`: guaranteed tail requires unsupported incoming stack alignment {} (received {})",
                func.display_inst(inst),
                outgoing_alignment,
                incoming_alignment,
            ));
        }
        // Logical void is insufficient: aggregate results may use ST0,
        // GP/SIMD registers, or a hidden RDI pointer. Require the same
        // result layout and placement, and forward the original IR result
        // parameter (also needed when the physical result is in registers).
        let result_param = |s: &keel_ir::Signature| {
            s.params
                .iter()
                .position(|p| matches!(p.purpose, Purpose::Sret(_)))
        };
        let incoming_result = result_param(&func.sig);
        let outgoing_result = result_param(sig);
        let matching_result = match (incoming_result, outgoing_result) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                func.sig.params[a] == sig.params[b]
                    && named.locs[a] == placement.locs[b]
                    && func.entry_block().is_some_and(|entry| {
                        func.resolve(args[b]) == func.resolve(func.block_params(entry)[a])
                    })
            }
            _ => false,
        };
        if !matching_result
            || func.sig.returns != sig.returns
            || sysv::scalar_memory_result(&func.sig) != sysv::scalar_memory_result(sig)
        {
            return Err(format!(
                "`{}`: guaranteed tail return protocol mismatch or non-forwarded sret destination",
                func.display_inst(inst)
            ));
        }
    }
    Ok(())
}

/// The bottom of the frame: what calls need (their stack arguments,
/// staging for struct arguments in registers, and a slot for an `sret`
/// address), then this function's own result and parameter memory.
pub(super) struct CallArea {
    pub outgoing: usize,
    /// Eight-byte staging slots placed after the spill slots.
    pub staging: usize,
    pub scalar_result: Option<usize>,
    pub sret_save: Option<usize>,
    pub sret_ptr: Option<usize>,
    pub param_areas: Vec<Option<usize>>,
    pub reg_save: Option<usize>,
    /// The first offset past the area.
    pub end: usize,
}

impl CallArea {
    pub fn plan(
        func: &Function,
        facts: &crate::kinds::FunctionFacts<'_>,
        named: &sysv::Placement,
        frame_align: usize,
    ) -> Self {
        // An f80 FMA calls `fmal` with its three operands on the stack.
        let f80_fma = facts.kinds.fma
            && func
                .layout_insts()
                .any(|(_, inst)| match func.inst_data(inst) {
                    InstData::Fma { args } => func.value_type(func.resolve(args[0])) == Type::F80,
                    _ => false,
                });
        let (mut outgoing, mut staging, mut needs_sret_save) =
            (if f80_fma { 48 } else { 0 }, 0, false);
        let mut scalar_result = false;
        for &inst in &facts.calls {
            let data = func.inst_data(inst);
            if matches!(data, InstData::Invoke { .. }) {
                continue;
            }
            let (args, sig) = lowering::call_operands(func, inst).expect("recorded call");
            scalar_result |= matches!(data, InstData::Call { .. } | InstData::CallIndirect { .. })
                && sysv::scalar_memory_result(sig);
            let params = &sig.params;
            // Up to three scalars take at most six integer registers: they
            // need neither stack nor staging.
            if !sysv::scalar_memory_result(sig)
                && args.len() <= 3
                && params.iter().all(|p| p.purpose == Purpose::Normal)
                && !(sig.params.len()..args.len())
                    .any(|i| args.abi(i).is_some_and(|p| p.purpose != Purpose::Normal))
                && !args.iter().any(|&v| {
                    matches!(
                        func.value_type(func.resolve(v)),
                        Type::F80 | Type::Vector(keel_ir::VectorType::F64x1)
                    ) || func
                        .value_type(func.resolve(v))
                        .bytes()
                        .is_some_and(|bytes| bytes >= 32)
                })
            {
                continue;
            }
            let placement = sysv::signature_arg_locs(sig, &arg_kinds(func, sig, args));
            outgoing = outgoing.max(placement.stack);
            let mut halves = 0;
            for (i, loc) in placement.locs.iter().enumerate() {
                match loc {
                    ArgLoc::InRegs(regs) => {
                        halves += args
                            .abi(i)
                            .or_else(|| params.get(i))
                            .and_then(|p| p.layout())
                            .and_then(sysv::register_vector)
                            .map_or(regs.len(), |t| (t.bytes().unwrap() / 8) as usize)
                    }
                    ArgLoc::SretRegs(_) | ArgLoc::SretX87 => needs_sret_save = true,
                    _ => {}
                }
            }
            staging = staging.max(halves);
        }
        let outgoing = (outgoing as usize).next_multiple_of(frame_align);
        let mut offset = outgoing;
        let scalar_result = scalar_result.then(|| reserve(&mut offset, 8, 8));
        let sret_save = needs_sret_save.then(|| reserve(&mut offset, 8, 8));
        let sret_ptr = (named.locs.contains(&ArgLoc::SretMemory)
            || sysv::scalar_memory_result(&func.sig))
        .then(|| reserve(&mut offset, 8, 8));
        let param_areas = crate::stack_frame::parameter_homes(
            &func.sig.params,
            named.locs.iter().map(|loc| {
                matches!(
                    loc,
                    ArgLoc::InRegs(_) | ArgLoc::SretRegs(_) | ArgLoc::SretX87
                )
            }),
            &mut offset,
        );
        // `movaps` stores need 16-byte alignment. GPR-only varargs
        // use just the integer portion of the System V save area.
        let reg_save = func.sig.variadic.then(|| {
            let (alignment, bytes) = if func.attrs.x86_no_sse {
                (8, 48)
            } else {
                (16, 176)
            };
            reserve(&mut offset, alignment, bytes)
        });
        Self {
            outgoing,
            staging,
            scalar_result,
            sret_save,
            sret_ptr,
            param_areas,
            reg_save,
            end: offset,
        }
    }
}

fn prefers_dispatch_allocation(func: &Function) -> bool {
    use keel_ir::dominators::{ControlFlowGraph, DominatorTree};

    if func.num_blocks() < 64 {
        return false;
    }
    if func
        .blocks()
        .filter_map(|block| func.block_insts(block).last())
        .any(|&switch| crate::dispatch_tail::is_large_dense_switch(func, switch))
    {
        return true;
    }
    if !func.local || func.num_blocks() < 128 {
        return false;
    }
    // A smaller dispatch benefits when state remains live across a loop
    // backedge. Keep the original policy for smaller one-off switches.
    let mut switches = func.blocks().filter(|&block| {
        let body = func.block_insts(block);
        body.len() > 1
            && body
                .last()
                .is_some_and(|&switch| crate::dispatch_tail::is_dense_switch(func, switch, 24))
    });
    let Some(block) = switches.next() else {
        return false;
    };
    if switches.next().is_some() {
        return false;
    }
    let cfg = ControlFlowGraph::compute(func);
    let dom = DominatorTree::compute(func, &cfg);
    cfg.preds(block)
        .iter()
        .any(|&pred| dom.dominates(block, pred))
}

/// A 32-bit AND already clears the high bits. Carry the destination's
/// register preference back through the extension, then let the extension
/// follow the mask result if the preferred register was unavailable.
fn prefer_masked_keys(func: &Function, hints: &mut crate::select::Hints) {
    for (_, inst) in func.layout_insts() {
        let InstData::Convert {
            op: ConvertOp::Uext,
            ty: Type::I64,
            arg,
        } = *func.inst_data(inst)
        else {
            continue;
        };
        let masked = func.resolve(arg);
        let ValueDef::Result(source, 0) = func.value_def(masked) else {
            continue;
        };
        if func.value_type(masked) != Type::I32
            || !matches!(
                func.inst_data(source),
                InstData::Binary {
                    op: BinaryOp::And,
                    ..
                }
            )
        {
            continue;
        }
        let key = func.first_result(inst);
        if let Some(dest) = hints.get(key)
            && dest != masked
        {
            hints.insert(masked, dest);
        }
        hints.insert(key, masked);
    }
}

pub(super) fn mask_test_type(ty: Type, mask: i64, goal: crate::CodegenGoal) -> Option<Type> {
    let bits = if ty == Type::I32 {
        u64::from(mask as u32)
    } else {
        mask as u64
    };
    // Only ZF is observed. Narrowing the operand is exact when the mask has
    // no set bits above that width. A 64-bit TEST sign-extends its imm32.
    if u8::try_from(bits).is_ok() {
        Some(Type::I8)
    } else if goal == crate::CodegenGoal::Size && u16::try_from(bits).is_ok() {
        // An imm16 stalls the instruction decoder.
        Some(Type::I16)
    } else if u32::try_from(bits).is_ok() {
        Some(Type::I32)
    } else {
        i32::try_from(mask).ok().map(|_| Type::I64)
    }
}

fn fuse_asm_memory_flag_branches(
    func: &Function,
    uses: &[u8],
    selection: &mut crate::select::Selection,
) {
    if func.debug_loc.is_some() || !func.debug_vars.is_empty() || func.first_inst_loc().is_some() {
        return;
    }
    for block in func.blocks() {
        let insts = func.block_insts(block);
        let Some((&branch, before)) = insts.split_last() else {
            continue;
        };
        let InstData::Brif { cond, .. } = *func.inst_data(branch) else {
            continue;
        };
        let cond = func.resolve(cond);
        if !selection.is_free(branch)
            || selection.has_operand_override(branch)
            || uses[cond.index()] != 1
        {
            continue;
        }
        let Some((&last, earlier)) = before.split_last() else {
            continue;
        };
        let (test, compare, flag, invert) = match *func.inst_data(last) {
            InstData::Icmp {
                cond: cc @ (IntCC::Eq | IntCC::Ne),
                args: [flag, zero],
            } if func.first_result(last) == cond
                && crate::fold::iconst(func, zero) == Some(0)
                && selection.is_free(last) =>
            {
                let Some(&test) = earlier.last() else {
                    continue;
                };
                (test, Some(last), func.resolve(flag), cc == IntCC::Eq)
            }
            InstData::InlineAsm { .. } => (last, None, cond, false),
            _ => continue,
        };
        let InstData::InlineAsm { asm, .. } = func.inst_data(test) else {
            continue;
        };
        let Some(cc) = inline_asm::direct_memory_flag(asm) else {
            continue;
        };
        if func.first_result(test) != flag || uses[flag.index()] != 1 || !selection.is_free(test) {
            continue;
        }
        let mut args = selection.operands(func, branch);
        args.remove(0);
        // Adjacent lowering leaves the condition flags live. The allocator's edge copies and
        // rematerializations preserve flags.
        selection.claim(Cover::CompareBranch, branch);
        selection.set_operands(branch, args);
        selection.omitted_defs.insert(flag);
        selection
            .asm_memory_flag_branches
            .insert(branch, cc ^ u8::from(invert));
        if let Some(compare) = compare {
            selection.cover(compare);
        }
    }
}

/// The selection and the x86 covers layered on it, each keyed by the
/// instruction it replaces.
pub(super) struct Covers {
    pub selection: crate::select::Selection,
    pub stack_fields: HashMap<Value, StackField>,
    pub compact_flags: bool,
    pub fused_compares: HashSet<Value>,
    pub packed_absolute_values: HashMap<Inst, Value>,
    pub packed_positive_values: HashMap<Inst, Value>,
    pub packed_sign_values: HashMap<Inst, packed_sign::Plan>,
    pub packed_and_not: HashMap<Inst, [Value; 2]>,
    pub packed_low_loads: HashMap<Inst, Value>,
    pub literal_operands: HashMap<Inst, (Value, u64)>,
    pub wide_integers: wide_integer::Plans,
}

impl Covers {
    pub fn select(
        func: &Function,
        pipeline: &crate::CodegenPipeline<'_>,
        facts: &crate::kinds::FunctionFacts<'_>,
        bounded_speed: bool,
        goal: crate::CodegenGoal,
        size_preset: bool,
        compact_asm_inputs: bool,
    ) -> Self {
        let (present, uses) = (facts.kinds, &facts.machine_uses);
        let mut selection =
            pipeline.selector.select_with_uses(
                func,
                crate::select::Target::X86,
                &|data| {
                    let mut values = folds(func, data);
                    if size_preset && let InstData::InlineAsm { asm, args } = data {
                        // Substitution consumes these literals without a register.
                        values.extend(asm.inputs.iter().zip(args).filter_map(
                            |(&constraint, &arg)| {
                                let value = iconst(func, arg)?;
                                inline_asm::numeric_immediate(constraint, value).then_some(arg)
                            },
                        ));
                    }
                    values
                },
                uses,
            );
        let flags_free = (size_preset || bounded_speed)
            && !present.inline_asm
            && (!present.intrinsic
                || !func.layout_insts().any(|(_, i)| {
                    matches!(func.inst_data(i), InstData::X86RflagsRegion { .. })
                        || matches!(func.inst_data(i), InstData::Intrinsic { id, .. }
                        if matches!(id, Intrinsic::X86RflagsRead | Intrinsic::X86RflagsSwap)
                            || id.x86_string_port_io().is_some_and(|(_, _, _, owned)| owned))
                }));
        let fold_updates = flags_free
            && !func.attrs.preserve_memory_faults
            && func.debug_loc.is_none()
            && func.debug_vars.is_empty();
        // An update has one address operand in place of its load's and store's.
        if (size_preset || fold_updates)
            && !func.attrs.optnone
            && selection.enabled(Cover::X86MemoryIncrement)
        {
            selection.fold_memory_updates(facts, fold_updates, bounded_speed);
        }
        let mut stack_fields = HashMap::default();
        if selection.trees
            && pipeline.allocator.name() != "fast"
            && !size_preset
            && !func.attrs.optnone
            && present.ptradd
        {
            address_folding::fold(func, &mut selection, &mut stack_fields);
            stack_fields.retain(|addr, _| selection.addresses.contains_key(addr));
        } else if size_preset && !func.attrs.optnone {
            stack_fields.extend(selection.addresses.iter().filter_map(
                |(&addr, &(base, offset))| {
                    fixed_stack_offset(func, base, offset).map(|field| (addr, field))
                },
            ));
        }
        if !stack_fields.is_empty() {
            selection.fold_operands(func, |data| match *data {
                InstData::Load { addr, .. } | InstData::Store { addr, .. } => stack_fields
                    .get(&func.resolve(addr))
                    .map(|field| field.base)
                    .into_iter()
                    .collect(),
                _ => Vec::new(),
            });
        }
        if pipeline.allocator.name() != "fast" && !func.attrs.optnone {
            // An indexed access to a stack slot is based on the frame.
            let bases: HashMap<Value, Value> = selection
                .indexed_addresses
                .iter()
                .filter(|(_, address)| stack_slot(func, address.base).is_some())
                .map(|(&addr, address)| (addr, address.base))
                .collect();
            if !bases.is_empty() {
                // A load folded into an operation leaves it the address.
                let folded: HashMap<Value, Value> = selection
                    .binary_memory
                    .iter()
                    .chain(&selection.compare_memory)
                    .filter_map(|(&inst, &addr)| {
                        let base = *bases.get(&func.resolve(addr))?;
                        let mut loaded = None;
                        func.inst_data(inst).for_each_operand(|v| {
                            let v = func.resolve(v);
                            if let ValueDef::Result(load, 0) = func.value_def(v)
                                && selection.covered(load)
                                && matches!(func.inst_data(load), InstData::Load { addr: from, .. }
                                    if func.resolve(*from) == func.resolve(addr))
                            {
                                loaded = Some(v);
                            }
                        });
                        Some((loaded?, base))
                    })
                    .collect();
                selection.fold_operands(func, |data| match data {
                    InstData::Load { addr, .. } | InstData::Store { addr, .. } => bases
                        .get(&func.resolve(*addr))
                        .copied()
                        .into_iter()
                        .collect(),
                    InstData::Binary { op, args } if *op != BinaryOp::Ptradd => args
                        .iter()
                        .find_map(|&v| folded.get(&func.resolve(v)).copied())
                        .into_iter()
                        .collect(),
                    InstData::Icmp { args, .. } => args
                        .iter()
                        .find_map(|&v| folded.get(&func.resolve(v)).copied())
                        .into_iter()
                        .collect(),
                    _ => Vec::new(),
                });
            }
        }
        selection.omitted_defs = crate::kinds::unused_cas_flags(facts);
        if present.atomic {
            selection.omitted_defs.extend(unused_rmw_results(facts));
        }
        selection.large_dispatch_allocation = prefers_dispatch_allocation(func);
        if bounded_speed && selection.large_dispatch_allocation && !func.attrs.optnone {
            prefer_masked_keys(func, &mut selection.hints);
        }
        selection.compact_spill_repair = size_preset && !func.attrs.optnone;
        let on = |cover| selection.enabled(cover);
        let [
            mask_tests,
            compare_branch,
            select_compare,
            packed_abs,
            positive,
            sign,
            and_not,
            low,
            wide,
        ] = [
            Cover::X86MaskTest,
            Cover::CompareBranch,
            Cover::X86SelectCompare,
            Cover::PackedAbs,
            Cover::X86PackedPositive,
            Cover::X86PackedSign,
            Cover::X86PackedAndNot,
            Cover::X86PackedLowLoad,
            Cover::X86PackedWideLoad,
        ]
        .map(on);
        let extended_load = on(Cover::X86ExtendedLoad);
        let compact_flags = size_preset && flags_free;
        let compact_zero_compare = compact_flags && (present.compare || present.brif);
        if compact_zero_compare && selection.enabled(Cover::X86CompareMemory) {
            fold_memory_compare_immediates(func, uses, &mut selection);
        }
        if mask_tests && (present.compare || present.brif || present.select) {
            selection.fold_mask_tests(
                func,
                uses,
                Cover::X86MaskTest,
                present.brif,
                present.select,
                |ty, mask, _| mask_test_type(ty, mask, goal).is_some(),
            );
            if present.brif && !selection.binary_memory.is_empty() {
                fold_byte_matches(facts, &mut selection);
            }
        }
        if size_preset && present.inline_asm && present.brif && compare_branch && compact_asm_inputs
        {
            fuse_asm_memory_flag_branches(func, uses, &mut selection);
        }
        // Each cover is anchored at an instruction kind; without one it
        // selects nothing and leaves the selection untouched.
        let mut fused_compares = if present.compare && present.brif && compare_branch {
            backend_scope!(CompareFusion);
            let span = if bounded_speed && !func.attrs.optnone {
                crate::fold::CompareSpan::X86Setup
            } else if size_preset {
                crate::fold::CompareSpan::LifetimeMarkers
            } else {
                crate::fold::CompareSpan::Adjacent
            };
            selection.fuse_compares(func, |data| folds(func, data), uses, span)
        } else {
            HashSet::default()
        };
        if present.atomic_cas && present.brif && compare_branch {
            fused_compares.extend(selection.fuse_flag_branches(func, uses, false));
        }
        if present.select && select_compare {
            selection.fuse_x86_selects(func, |data| folds(func, data), uses, present.inline_asm);
        }
        let packed_absolute_values = if present.vector_select && packed_abs {
            crate::absolute::select(facts, &mut selection, crate::absolute::Kind::Packed)
        } else {
            HashMap::default()
        };
        let packed_positive_values = if present.vector_splat && positive {
            packed_positive::select(facts, &mut selection)
        } else {
            HashMap::default()
        };
        let packed_sign_values = if present.vector_icmp && sign {
            packed_sign::select(facts, &mut selection)
        } else {
            HashMap::default()
        };
        let packed_and_not = if and_not {
            packed_and_not::select(facts, &mut selection)
        } else {
            HashMap::default()
        };
        let mut packed_low_loads = if present.vector_splat && low {
            packed_load::select(
                facts,
                &mut selection,
                pipeline.selector.x86_features().sse41,
            )
        } else {
            HashMap::default()
        };
        if present.widen_low && wide {
            packed_low_loads.extend(packed_load::select_wide(
                facts,
                &mut selection,
                pipeline.selector.x86_features(),
            ));
        }
        if extended_load {
            selection.fold_extended_loads(func, uses, Cover::X86ExtendedLoad);
        }
        let literal_operands = if present.float_constant
            && goal != crate::CodegenGoal::Size
            && selection.enabled(Cover::X86FloatLiteral)
        {
            fold_float_literals(func, uses, &mut selection)
        } else {
            HashMap::default()
        };
        let wide_integers = wide_integer::select(facts, &mut selection);
        Self {
            selection,
            stack_fields,
            compact_flags,
            fused_compares,
            packed_absolute_values,
            packed_positive_values,
            packed_sign_values,
            packed_and_not,
            packed_low_loads,
            literal_operands,
            wide_integers,
        }
    }
}

/// For x = word XOR load64, (x - ONES) & !x & HIGHS is nonzero iff
/// some byte matches. A borrow can mark extra lanes, so only a branch
/// testing the whole mask may use the packed comparison.
fn fold_byte_matches(facts: &crate::kinds::FunctionFacts<'_>, plan: &mut crate::select::Selection) {
    use crate::select::MaskTestSource;
    const HIGHS: i64 = i64::from_ne_bytes([0x80; 8]);
    const ONES: i64 = i64::from_ne_bytes([1; 8]);
    let func = facts.func;
    if func.attrs.x86_no_sse
        || func.attrs.optnone
        || func.attrs.preserve_memory_faults
        || func.attrs.interrupt
        || func.attrs.naked
        || facts.kinds.inline_asm
        || facts.kinds.intrinsic
    {
        return;
    }
    let binary = |i, expected| match *func.inst_data(i) {
        InstData::Binary { op, args } if op == expected => Some(args.map(|v| func.resolve(v))),
        _ => None,
    };
    let candidates: Vec<_> = plan
        .mask_tests
        .iter()
        .filter_map(|(&branch, &test)| match test {
            (MaskTestSource::Registers(source, _), HIGHS) => Some((branch, source)),
            _ => None,
        })
        .collect();
    for (branch, source) in candidates {
        // The existing covers own the adjacent load/XOR and final AND/branch.
        // Consume only the three intervening register operations.
        let [.., xor, a, b, and, outer, last] = *func.block_insts(func.inst_block(branch)) else {
            continue;
        };
        if last != branch || !plan.covered(outer) || plan.covered(xor) {
            continue;
        }
        let Some(&addr) = plan.binary_memory.get(&xor) else {
            continue;
        };
        let Some([word, _]) = binary(xor, BinaryOp::Xor) else {
            continue;
        };
        let (not, sub) = if matches!(func.inst_data(a), InstData::Unary { .. }) {
            (a, b)
        } else {
            (b, a)
        };
        let InstData::Unary {
            op: UnaryOp::Bnot,
            arg,
        } = *func.inst_data(not)
        else {
            continue;
        };
        let Some([x, ones]) = binary(sub, BinaryOp::Isub) else {
            continue;
        };
        let Some(pair) = binary(and, BinaryOp::And) else {
            continue;
        };
        let result = |i| func.first_result(i);
        if source != result(and)
            || func.resolve(arg) != result(xor)
            || x != result(xor)
            || iconst(func, ones) != Some(ONES)
            || (pair != [result(sub), result(not)] && pair != [result(not), result(sub)])
        {
            continue;
        }
        // Machine use counts saturate at two. A third use needs the actual XOR.
        if facts.raw_uses()[result(xor).index()] != 2
            || [not, sub, and]
                .into_iter()
                .any(|i| !plan.is_free(i) || facts.machine_uses[result(i).index()] != 1)
        {
            continue;
        }
        // Transfer the selected address leaves and preserve both edges' arguments.
        let mut operands = plan.operands(func, branch);
        operands.splice(..2, plan.operands(func, xor));
        plan.set_operands(branch, operands);
        for i in [xor, not, sub, and] {
            plan.cover(i);
        }
        plan.mask_tests
            .insert(branch, (MaskTestSource::EqualBytes { word, addr }, 255));
    }
}

/// The old values of atomic operations that nothing reads. They get no
/// location, which lets the operation be one locked instruction.
fn unused_rmw_results<'a>(
    facts: &'a crate::kinds::FunctionFacts<'_>,
) -> impl Iterator<Item = Value> + 'a {
    let func = facts.func;
    func.layout_insts().filter_map(move |(_, inst)| {
        let InstData::AtomicRmw { args, .. } = *func.inst_data(inst) else {
            return None;
        };
        let result = func.first_result(inst);
        (func.value_type(func.resolve(args[1])) != Type::I128
            && facts.machine_uses[result.index()] == 0)
            .then_some(result)
    })
}

/// Reads a float constant with one use from memory at its arithmetic. Both
/// operand orders of an addition or multiplication give the same value.
fn fold_float_literals(
    func: &Function,
    uses: &[u8],
    selection: &mut crate::select::Selection,
) -> HashMap<Inst, (Value, u64)> {
    let mut literals = HashMap::default();
    for (_, inst) in func.layout_insts() {
        let InstData::Binary { op, args } = *func.inst_data(inst) else {
            continue;
        };
        let commutes = match op {
            BinaryOp::Fadd | BinaryOp::Fmul => true,
            BinaryOp::Fsub | BinaryOp::Fdiv => false,
            _ => continue,
        };
        let args = args.map(|v| func.resolve(v));
        for [other, literal] in [args, [args[1], args[0]]]
            .into_iter()
            .take(1 + usize::from(commutes))
        {
            let ValueDef::Result(fconst, _) = func.value_def(literal) else {
                continue;
            };
            let InstData::Fconst { bits, .. } = *func.inst_data(fconst) else {
                continue;
            };
            if bits != 0
                && uses[literal.index()] == 1
                && selection.is_free(inst)
                && selection.is_free(fconst)
            {
                selection.claim(Cover::X86FloatLiteral, inst);
                selection.cover(fconst);
                selection.set_operands(inst, vec![other]);
                literals.insert(inst, (other, bits));
                break;
            }
        }
    }
    literals
}

fn fold_memory_compare_immediates(
    f: &Function,
    uses: &[u8],
    selection: &mut crate::select::Selection,
) {
    if f.debug_loc.is_some() || !f.debug_vars.is_empty() {
        return;
    }
    for (block, compare) in f.layout_insts() {
        let (value, cond, imm, branch) = match *f.inst_data(compare) {
            InstData::Icmp { cond, args } => {
                let Some((_, imm)) = folded_imm(f, f.inst_data(compare)) else {
                    continue;
                };
                (f.resolve(args[0]), cond, imm, false)
            }
            InstData::Brif { cond, .. }
                if !f.attrs.preserve_memory_faults && !selection.has_operand_override(compare) =>
            {
                (f.resolve(cond), IntCC::Eq, 0, true)
            }
            _ => continue,
        };
        let find = |value: Value| match f.value_def(value) {
            ValueDef::Result(inst, 0)
                if uses[value.index()] == 1
                    && f.inst_block(inst) == block
                    && selection.is_free(inst) =>
            {
                Some(inst)
            }
            _ => None,
        };
        let Some(producer) = find(value) else {
            continue;
        };
        let (load, extension) = match *f.inst_data(producer) {
            InstData::Convert {
                op: op @ (ConvertOp::Uext | ConvertOp::Sext),
                arg,
                ..
            } if branch
                || op == ConvertOp::Uext
                    && matches!(
                        cond,
                        IntCC::Eq | IntCC::Ne | IntCC::Ult | IntCC::Ule | IntCC::Ugt | IntCC::Uge
                    ) =>
            {
                let Some(load) = find(f.resolve(arg)) else {
                    continue;
                };
                (load, Some(producer))
            }
            _ => (producer, None),
        };
        let InstData::Load { addr, ty, flags } = *f.inst_data(load) else {
            continue;
        };
        let width = match ty {
            Type::I8 => 8,
            Type::I16 => 16,
            Type::I32 => 32,
            Type::I64 | Type::Ptr => 64,
            _ => continue,
        };
        if flags.volatile
            || extension.is_some() && (imm < 0 || width == 64 || (imm as u64) >> width != 0)
            || !selection.is_free(compare)
            || f.inst_loc(load).is_some()
            || f.inst_loc(compare).is_some()
        {
            continue;
        }
        let (start, end) = (f.inst_index(load), f.inst_index(compare));
        if end <= start
            || end - start > 4
            || f.block_insts(block)[start + 1..end].iter().any(|&i| {
                Some(i) != extension
                    && (!matches!(f.inst_data(i), InstData::Iconst { .. })
                        || selection.has_constraint(i))
            })
        {
            continue;
        }
        let mut operands = selection.operands(f, load);
        if branch {
            let mut edge_operands = selection.operands(f, compare);
            let Some(condition) = edge_operands.iter().position(|&operand| operand == value) else {
                continue;
            };
            edge_operands.remove(condition);
            operands.extend(edge_operands);
        }
        // The compare reads the address and nothing else. Its immediate is
        // already in the cover, so that fold applies to none of these, even
        // to an address register that holds the same value.
        selection.set_exact_operands(compare, operands);
        selection.claim(Cover::X86CompareMemory, compare);
        selection
            .compare_memory_immediate
            .insert(compare, (addr, ty, imm));
        selection.cover(load);
        if let Some(extension) = extension {
            selection.cover(extension);
        }
    }
}

/// Scalar call gathers are parallel and consume their operands before writing
/// the result registers. Complex ABI forms retain the default scratch effect.
pub(super) fn audit_boundaries(
    func: &Function,
    named: &sysv::Placement,
    selection: &mut crate::select::Selection,
) {
    let word = |ty: Type| !matches!(ty, Type::I128 | Type::F80) && !ty.is_vector();
    let plain = |sig: &keel_ir::Signature| {
        sig.x86_vector_abi.is_none()
            && sig
                .params
                .iter()
                .all(|p| p.purpose == Purpose::Normal && word(p.ty))
            && sig.returns.len() <= 1
            && sig.returns.iter().all(|p| word(p.ty))
    };
    let mut placement = sysv::Placement::default();
    for (_, inst) in func.layout_insts() {
        if selection.covered(inst) {
            continue;
        }
        let audit = match func.inst_data(inst) {
            InstData::Jump { .. } => true,
            InstData::Return { .. } => {
                plain(&func.sig) && named.locs.iter().all(|loc| matches!(loc, ArgLoc::Value(_)))
            }
            InstData::Call { .. }
            | InstData::CallIndirect { .. }
            | InstData::ReturnCall { .. }
            | InstData::ReturnCallIndirect { .. } => {
                let (args, sig) = lowering::call_operands(func, inst).expect("ordinary call");
                if !plain(sig) || args.has_explicit_abi() {
                    false
                } else {
                    placement.fill_signature(sig, arg_kinds(func, sig, args));
                    placement
                        .locs
                        .iter()
                        .all(|loc| matches!(loc, ArgLoc::Value(Slot::Regs(_, None))))
                }
            }
            _ => false,
        };
        if audit {
            selection.declare_gpr_effect(inst, 0);
        }
    }
}

/// Reserve only the fixed registers a scalar sequence can overwrite.
pub(super) fn audit_scalar(
    func: &Function,
    covers: &mut Covers,
    features: keel_asm_ir::x86::Features,
) {
    let selection = &mut covers.selection;
    let ty = |value| func.value_type(func.resolve(value));
    let integer = |ty: Type| matches!(ty, Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr);
    for (_, inst) in func.layout_insts() {
        if selection.covered(inst) || selection.declared_gpr_effect(inst).is_some() {
            continue;
        }
        let effect = {
            // Indexed loads and tests can reload both leaves into R10/R11.
            // A store, ALU accumulator or comparison operand can occupy R10,
            // so those addresses need R11/RDX instead. Charge a fused compare
            // to its consumer, where the address actually gets evaluated.
            let data_effect = |addr| {
                if selection
                    .indexed_addresses
                    .contains_key(&func.resolve(addr))
                {
                    1 << RDX
                } else {
                    0
                }
            };
            let plain_cmp = |i| {
                matches!(func.inst_data(i), InstData::Icmp { args, .. } if integer(ty(args[0])))
                    && !selection.conditions.contains_key(&i)
            };
            let compare_effect = |i| {
                selection
                    .compare_memory
                    .get(&i)
                    .copied()
                    .map_or(0, data_effect)
            };
            match *func.inst_data(inst) {
                InstData::Iconst { ty, .. } if integer(ty) => 0,
                InstData::SymbolAddr { .. } | InstData::StackAddr { .. } => 0,
                InstData::Convert { ty: dest, arg, .. } if integer(dest) && integer(ty(arg)) => 0,
                InstData::Binary { op, args } if integer(ty(args[0])) => match op {
                    BinaryOp::Isub if selection.division_remainders.contains_key(&inst) => 1 << RDX,
                    BinaryOp::Iadd
                    | BinaryOp::Isub
                    | BinaryOp::Imul
                    | BinaryOp::Ptradd
                    | BinaryOp::And
                    | BinaryOp::Or
                    | BinaryOp::Xor => selection
                        .binary_memory
                        .get(&inst)
                        .copied()
                        .map_or(0, data_effect),
                    BinaryOp::Shl
                    | BinaryOp::Ushr
                    | BinaryOp::Sshr
                    | BinaryOp::Rotl
                    | BinaryOp::Rotr => {
                        if folded_imm(func, func.inst_data(inst)).is_some()
                            || features.bmi2
                                && matches!(op, BinaryOp::Shl | BinaryOp::Ushr | BinaryOp::Sshr)
                        {
                            0
                        } else {
                            1 << RCX
                        }
                    }
                    BinaryOp::Smulhi | BinaryOp::Umulhi => {
                        if narrow_bits(ty(args[0])).is_some() {
                            1 << RAX
                        } else {
                            (1 << RAX) | (1 << RDX)
                        }
                    }
                    BinaryOp::Sdiv | BinaryOp::Srem | BinaryOp::Udiv | BinaryOp::Urem
                        if reducible_divisor(func, func.inst_data(inst)).is_none() =>
                    {
                        (1 << RAX) | (1 << RDX)
                    }
                    _ => continue,
                },
                // Keep the original allocation for indexed byte and word
                // loads. Widening those regressed byte-table lookup loops.
                InstData::Load { ty, addr, .. }
                    if !matches!(ty, Type::I128 | Type::F80)
                        && (!matches!(ty, Type::I8 | Type::I16)
                            || !selection
                                .indexed_addresses
                                .contains_key(&func.resolve(addr))) =>
                {
                    0
                }
                InstData::Store { value, addr, .. }
                    if !matches!(ty(value), Type::I128 | Type::F80) =>
                {
                    data_effect(addr)
                }
                InstData::Binary {
                    op: BinaryOp::Fadd | BinaryOp::Fsub | BinaryOp::Fmul | BinaryOp::Fdiv,
                    args,
                } if matches!(ty(args[0]), Type::F32 | Type::F64) => 0,
                InstData::Unary {
                    op: UnaryOp::Ctz,
                    arg,
                } if integer(ty(arg)) => 0,
                InstData::Icmp { .. } if plain_cmp(inst) => compare_effect(inst),
                InstData::Select {
                    args: [cond, yes, _],
                } if integer(ty(cond))
                    && (integer(ty(yes)) || matches!(ty(yes), Type::F32 | Type::F64)) =>
                {
                    match selection.select_compares.get(&inst) {
                        Some(&compare)
                            if matches!(ty(yes), Type::F32 | Type::F64)
                                && matches!(func.inst_data(compare), InstData::Fcmp { .. }) =>
                        {
                            0
                        }
                        Some(&compare) if plain_cmp(compare) => compare_effect(compare),
                        Some(_) => continue,
                        None => 0,
                    }
                }
                InstData::Brif { cond, .. } if integer(ty(cond)) => {
                    let cond = func.resolve(cond);
                    if covers.fused_compares.contains(&cond) {
                        match func.value_def(cond) {
                            ValueDef::Result(compare, _) if plain_cmp(compare) => {
                                compare_effect(compare)
                            }
                            _ => continue,
                        }
                    } else {
                        0
                    }
                }
                InstData::Switch { arg, .. } if integer(ty(arg)) => 0,
                InstData::Trap => 0,
                _ => continue,
            }
        };
        selection.declare_gpr_effect(inst, effect);
    }
}

/// Keep scalar values in their first ABI register when interference permits.
pub(super) fn prefer_abi_gprs(
    func: &Function,
    named: &sysv::Placement,
    selection: &mut crate::select::Selection,
) {
    let register = |loc: &ArgLoc| match *loc {
        ArgLoc::Value(Slot::Regs(register, None)) => Some(register),
        _ => None,
    };
    let mut placement = sysv::Placement::default();
    lowering::prefer_call_registers(
        func,
        selection,
        named.locs.iter().map(register),
        Loc::Reg(RAX),
        |_| None,
        |selection, _, args, sig| {
            placement.fill_signature(sig, arg_kinds(func, sig, args));
            lowering::prefer_argument_registers(
                func,
                selection,
                args,
                placement.locs.iter().map(register),
            );
        },
    );
}

#[derive(Default)]
pub(super) struct SizeImmediates {
    pub stores: HashMap<Inst, keel_ir::Symbol>,
    pub loads: HashMap<Inst, keel_ir::Symbol>,
    pub memory_args: HashMap<Inst, [Option<Value>; 3]>,
}

impl SizeImmediates {
    pub fn select(
        func: &Function,
        symbols: &crate::symbols::Symbols<'_>,
        facts: &crate::kinds::FunctionFacts<'_>,
        shape: &FunctionShape,
        code_model: CodeModel,
        size_preset: bool,
        selection: &mut crate::select::Selection,
    ) -> Self {
        let mut immediates = Self::default();
        // Loads and pointer stores can encode only a sign-extended 32-bit symbol.
        let kernel_symbols = facts.kinds.symbol_addr && code_model == CodeModel::Kernel;
        let asm_loads = size_preset && facts.kinds.inline_asm && facts.kinds.symbol_addr;
        if !kernel_symbols && !asm_loads && (!facts.kinds.intrinsic || shape.wide_vectors) {
            return immediates;
        }
        let static_symbol = |symbol| {
            !symbols
                .data_object(func.symbol_name(symbol))
                .is_some_and(|data| data.thread_local)
        };
        for (block, inst) in func.layout_insts() {
            if selection.covered(inst) || selection.has_constraint(inst) {
                continue;
            }
            let source = |value: Value, selection: &crate::select::Selection| {
                let ValueDef::Result(source, _) = func.value_def(value) else {
                    return None;
                };
                (facts.machine_uses[value.index()] == 1
                    && func.inst_block(source) == block
                    && selection.is_free(source))
                .then_some(source)
            };
            match func.inst_data(inst) {
                InstData::InlineAsm { asm, args } if asm_loads => {
                    let Some(value) = inline_asm::symbolic_load(func, asm, args) else {
                        continue;
                    };
                    let Some(source) = source(func.resolve(value), selection) else {
                        continue;
                    };
                    let InstData::SymbolAddr { symbol } = *func.inst_data(source) else {
                        continue;
                    };
                    if static_symbol(symbol) {
                        selection.set_operands(inst, Vec::new());
                        selection.cover(source);
                    }
                }
                &InstData::Load { addr, ty, .. }
                    if size_preset
                        && kernel_symbols
                        && ty != Type::I128
                        && selection.is_free(inst) =>
                {
                    let addr = func.resolve(addr);
                    let Some(source) = source(addr, selection) else {
                        continue;
                    };
                    let InstData::SymbolAddr { symbol } = *func.inst_data(source) else {
                        continue;
                    };
                    if static_symbol(symbol) {
                        selection.set_operands(inst, Vec::new());
                        selection.cover(source);
                        immediates.loads.insert(inst, symbol);
                    }
                }
                &InstData::Store { value, .. } if kernel_symbols => {
                    let value = func.resolve(value);
                    let Some(source) = source(value, selection) else {
                        continue;
                    };
                    let InstData::SymbolAddr { symbol } = *func.inst_data(source) else {
                        continue;
                    };
                    if !static_symbol(symbol) {
                        continue;
                    }
                    let mut operands = selection.operands(func, inst);
                    let Some(index) = operands.iter().position(|&v| v == value) else {
                        continue;
                    };
                    operands.remove(index);
                    selection.set_operands(inst, operands);
                    selection.cover(source);
                    immediates.stores.insert(inst, symbol);
                }
                InstData::Intrinsic {
                    id:
                        Intrinsic::Memcpy | Intrinsic::Memmove | Intrinsic::Memset | Intrinsic::Memcmp,
                    args,
                } if !shape.wide_vectors && args.len() == 3 => {
                    let mut operands = selection.operands(func, inst);
                    let mut values = [None; 3];
                    for (entry, &arg) in values.iter_mut().zip(args) {
                        let value = func.resolve(arg);
                        let Some(source) = source(value, selection) else {
                            continue;
                        };
                        match *func.inst_data(source) {
                            InstData::Iconst { .. } => {}
                            InstData::SymbolAddr { symbol } if static_symbol(symbol) => {}
                            _ => continue,
                        }
                        let Some(index) = operands.iter().position(|&v| v == value) else {
                            continue;
                        };
                        operands.remove(index);
                        selection.cover(source);
                        *entry = Some(value);
                    }
                    if values.iter().any(Option::is_some) {
                        selection.set_operands(inst, operands);
                        immediates.memory_args.insert(inst, values);
                    }
                }
                _ => {}
            }
        }
        immediates
    }
}

pub(super) struct ForwardedReturn {
    pub call: Inst,
    pub ret: Inst,
}

pub(super) struct ForwardedBranch {
    pub call: Inst,
    pub branch: Inst,
    pub value: Value,
    /// Restore the compare's operand override if allocation needs a transfer.
    original_operands: Option<Vec<Value>>,
    pub compare: Option<Inst>,
}

fn abi_register_returns(sig: &keel_ir::Signature, allow_fast: bool) -> bool {
    (sig.cc == CallConv::C || allow_fast && sig.cc == CallConv::Fast)
        && !sig.returns_twice
        && !sig
            .params
            .iter()
            .any(|p| matches!(p.purpose, Purpose::Sret(_)))
}

/// Use RAX directly when an adjacent branch tests an integer call result
/// or compares it with an immediate. The result has no other uses.
pub(super) fn forwarded_branches(
    func: &Function,
    facts: &crate::kinds::FunctionFacts<'_>,
    covers: &mut Covers,
) -> Vec<ForwardedBranch> {
    let mut sites = Vec::new();
    if !facts.kinds.call || facts.kinds.inline_asm {
        return sites;
    }
    let selection = &mut covers.selection;
    for block in func.blocks() {
        let [before @ .., branch] = func.block_insts(block) else {
            continue;
        };
        let InstData::Brif { cond, .. } = func.inst_data(*branch) else {
            continue;
        };
        let cond = func.resolve(*cond);
        let mut preceding = before;
        let compare = if covers.fused_compares.contains(&cond) {
            let Some((last, rest)) = preceding.split_last() else {
                continue;
            };
            if func.value_def(cond) != ValueDef::Result(*last, 0)
                || !matches!(func.inst_data(*last), InstData::Icmp { .. })
            {
                continue;
            }
            preceding = rest;
            Some(*last)
        } else if selection.has_operand_override(*branch) || !selection.is_free(*branch) {
            continue;
        } else {
            None
        };
        let Some(&call) = preceding.last() else {
            continue;
        };
        let sig = match *func.inst_data(call) {
            InstData::Call { func: callee, .. } => &func.callee(callee).sig,
            InstData::CallIndirect { sig, .. } => func.signature(sig),
            _ => continue,
        };
        let [result] = sig.returns.as_slice() else {
            continue;
        };
        let [value] = func.inst_results(call) else {
            continue;
        };
        if !abi_register_returns(sig, true)
            || result.purpose != Purpose::Normal
            || !matches!(
                result.ty,
                Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr
            )
            || func.resolve(*value) != *value
            || facts.machine_uses[value.index()] != 1
            || selection.omitted_defs.contains(value)
            || !selection.is_free(call)
        {
            continue;
        }
        if let Some(compare) = compare {
            let InstData::Icmp { args, .. } = func.inst_data(compare) else {
                unreachable!();
            };
            // The register-immediate comparison cannot reload another
            // operand or clobber RAX before it reads the call's result.
            if func.resolve(args[0]) != *value
                || folded_imm(func, func.inst_data(compare)).is_none()
            {
                continue;
            }
        } else if cond != *value {
            continue;
        }
        let mut operands = selection.operands(func, *branch);
        let Some(index) = operands.iter().position(|arg| arg == value) else {
            continue;
        };
        let original_operands = selection
            .has_operand_override(*branch)
            .then(|| operands.clone());
        operands.remove(index);
        selection.set_operands(*branch, operands);
        selection.omitted_defs.insert(*value);
        sites.push(ForwardedBranch {
            call,
            branch: *branch,
            value: *value,
            original_operands,
            compare,
        });
    }
    sites
}

impl ForwardedBranch {
    pub(super) fn preserves_result(&self, alloc: &Allocation) -> bool {
        preserves_result(alloc, self.call, self.branch)
            && self.compare.is_none_or(|inst| {
                alloc.edits.instruction_index(inst).is_none_or(|index| {
                    let edit = alloc.edits.instruction(index);
                    edit.before.is_empty() && edit.after.is_empty()
                })
            })
    }

    pub(super) fn restore(self, selection: &mut crate::select::Selection) {
        selection.omitted_defs.remove(&self.value);
        if let Some(operands) = self.original_operands {
            selection.set_operands(self.branch, operands);
        } else {
            selection.clear_operand_override(self.branch);
        }
    }
}

/// Leave single-use call results in their ABI registers across an adjacent return.
pub(super) fn forwarded_returns(
    func: &Function,
    facts: &crate::kinds::FunctionFacts<'_>,
    selection: &mut crate::select::Selection,
    pipeline: &crate::CodegenPipeline<'_>,
    size_preset: bool,
) -> Vec<ForwardedReturn> {
    let mut sites = Vec::new();
    let results = &func.sig.returns;
    let max_results = if size_preset { 2 } else { 1 };
    if !facts.kinds.call
        || !abi_register_returns(&func.sig, size_preset)
        || !(1..=max_results).contains(&results.len())
        || !results.iter().all(|ret| {
            matches!(ret.ty, Type::I32 | Type::I64 | Type::Ptr)
                && ret.ext == ArgExt::None
                && ret.purpose == Purpose::Normal
        })
        || (pipeline.allocator.name() != "compact"
            && pipeline.allocator.call_site_base() != Some(regalloc::AllocationTier::Compact))
    {
        return sites;
    }
    for block in func.blocks() {
        let Some((_, &[call, ret])) = func.block_insts(block).split_last_chunk::<2>() else {
            continue;
        };
        let sig = match *func.inst_data(call) {
            InstData::Call { func: callee, .. } => &func.callee(callee).sig,
            InstData::CallIndirect { sig, .. } => func.signature(sig),
            _ => continue,
        };
        let InstData::Return { args } = func.inst_data(ret) else {
            continue;
        };
        let values = func.inst_results(call);
        // C and Fast have the same register locations for these result types.
        if abi_register_returns(sig, size_preset)
            && sig.returns == *results
            && values.len() == results.len()
            && values.len() == args.len()
            && values.iter().zip(args).all(|(&value, &returned)| {
                func.resolve(returned) == value
                    && func.resolve(value) == value
                    && facts.machine_uses[value.index()] == 1
                    && !selection.omitted_defs.contains(&value)
            })
            && selection.is_free(call)
            && selection.is_free(ret)
            && !selection.has_operand_override(ret)
        {
            selection.omitted_defs.extend(values);
            selection.set_operands(ret, Vec::new());
            sites.push(ForwardedReturn { call, ret });
        }
    }
    sites
}

pub(super) fn preserves_forwarded_returns(alloc: &Allocation, sites: &[ForwardedReturn]) -> bool {
    sites
        .iter()
        .all(|site| preserves_result(alloc, site.call, site.ret))
}

fn preserves_result(alloc: &Allocation, call: Inst, consumer: Inst) -> bool {
    alloc
        .edits
        .instruction_index(call)
        .is_none_or(|i| alloc.edits.instruction(i).after.is_empty())
        && alloc
            .edits
            .instruction_index(consumer)
            .is_none_or(|i| alloc.edits.instruction(i).before.is_empty())
}

/// A full-width trailing-zero count can use BSF alone when its incoming edge
/// proves the same SSA operand nonzero.
pub(super) fn guarded_trailing_zeros(func: &Function) -> HashSet<Inst> {
    let cfg = keel_ir::dominators::ControlFlowGraph::compute(func);
    func.layout_insts()
        .filter_map(|(block, inst)| {
            let InstData::Unary {
                op: UnaryOp::Ctz,
                arg,
            } = *func.inst_data(inst)
            else {
                return None;
            };
            let arg = func.resolve(arg);
            if !matches!(func.value_type(arg), Type::I32 | Type::I64)
                || func.entry_block() == Some(block)
            {
                return None;
            }
            let &[pred] = cfg.preds(block) else {
                return None;
            };
            let &term = func.block_insts(pred).last()?;
            let InstData::Brif { cond, dests } = func.inst_data(term) else {
                return None;
            };
            let cond = func.resolve(*cond);
            let nonzero_arm = if cond == arg {
                0
            } else {
                let ValueDef::Result(compare, 0) = func.value_def(cond) else {
                    return None;
                };
                let InstData::Icmp { cond, args } = *func.inst_data(compare) else {
                    return None;
                };
                if !(0..2)
                    .any(|i| func.resolve(args[i]) == arg && iconst(func, args[1 - i]) == Some(0))
                {
                    return None;
                }
                match cond {
                    IntCC::Ne => 0,
                    IntCC::Eq => 1,
                    _ => return None,
                }
            };
            (dests[nonzero_arm].block == block && dests[1 - nonzero_arm].block != block)
                .then_some(inst)
        })
        .collect()
}

/// The ordered upper branch rules out NaN and positive overflow. The SSE
/// conversion already returns the signed minimum for negative overflow.
pub(super) fn guarded_signed_cast(
    func: &Function,
    cfg: &keel_ir::dominators::ControlFlowGraph,
    cast: Inst,
    arg: Value,
    to: Type,
) -> bool {
    let block = func.inst_block(cast);
    let ([pred], false) = (cfg.preds(block), func.entry_block() == Some(block)) else {
        return false;
    };
    let [.., compare, term] = func.block_insts(*pred) else {
        return false;
    };
    let InstData::Brif { cond, dests } = func.inst_data(*term) else {
        return false;
    };
    if func.value_def(func.resolve(*cond)) != ValueDef::Result(*compare, 0)
        || dests[0].block != block
        || dests[1].block == block
    {
        return false;
    }
    let InstData::Fcmp { cond, args } = *func.inst_data(*compare) else {
        return false;
    };
    let (value, bound, strict) = match cond {
        FloatCC::Lt | FloatCC::Le => (args[0], args[1], cond == FloatCC::Lt),
        FloatCC::Gt | FloatCC::Ge => (args[1], args[0], cond == FloatCC::Gt),
        _ => return false,
    };
    if func.resolve(value) != func.resolve(arg) {
        return false;
    }
    let ValueDef::Result(bound, 0) = func.value_def(func.resolve(bound)) else {
        return false;
    };
    let bound = match *func.inst_data(bound) {
        InstData::Fconst {
            ty: Type::F32,
            bits,
        } => f64::from(f32::from_bits(bits as u32)),
        InstData::Fconst {
            ty: Type::F64,
            bits,
        } => f64::from_bits(bits),
        _ => return false,
    };
    let limit = if to == Type::I64 {
        1u64 << 63
    } else {
        1u64 << 31
    } as f64;
    // The earlier compare also tests this exact input for denormals.
    // Allow only environment-independent materializations before the cast.
    (bound < limit || (strict && bound == limit))
        && func
            .block_insts(block)
            .iter()
            .take_while(|&&i| i != cast)
            .all(|&i| {
                matches!(
                    func.inst_data(i),
                    InstData::Iconst { .. }
                        | InstData::Fconst { .. }
                        | InstData::StackAddr { .. }
                        | InstData::SymbolAddr { .. }
                )
            })
}

/// Bits forced by a few cheap scalar operations used to construct divisors.
/// Only nonzero and unequal-to-minus-one facts are needed by IDIV.
pub(super) fn divisor_facts(func: &Function, divisor: Value) -> (bool, bool) {
    fn binary(func: &Function, value: Value) -> Option<(BinaryOp, [Value; 2])> {
        let ValueDef::Result(inst, 0) = func.value_def(func.resolve(value)) else {
            return None;
        };
        match *func.inst_data(inst) {
            InstData::Binary { op, args } => Some((op, args)),
            _ => None,
        }
    }

    let ty = func.value_type(divisor);
    let top = 1u64 << (8 * ty.bytes().expect("a scalar divisor has a width") - 1);
    let Some((op, args)) = binary(func, divisor) else {
        return (false, false);
    };
    let constant = |v| iconst(func, v).map(|k| k as u64 & mask(ty));
    for (v, other) in [(args[0], args[1]), (args[1], args[0])] {
        if let Some(literal) = constant(v) {
            match op {
                BinaryOp::And => return (false, literal != mask(ty)),
                BinaryOp::Or => {
                    // (1 << n) - 1 always clears the top bit, including
                    // when n wraps to zero under the IR's modulo shift.
                    let clears_top = literal & top == 0
                        && binary(func, other).is_some_and(|(op, [one_hot, one])| {
                            op == BinaryOp::Isub
                                && constant(one) == Some(1)
                                && binary(func, one_hot).is_some_and(|(op, [one, _])| {
                                    op == BinaryOp::Shl && constant(one) == Some(1)
                                })
                        });
                    return (literal != 0, clears_top);
                }
                _ => return (false, false),
            }
        }
    }
    (false, false)
}

/// Every ordinary frame reference sees the same rsp after the prologue.
/// Inline asm operands still use rbp because the template may push registers.
pub(super) fn has_fixed_frame(func: &Function, present: crate::kinds::InstKinds) -> bool {
    !func.sig.returns_twice
        && func.personality.is_none()
        && !present.return_call
        && !present.landing_pad
        && !present.stack_alloc
        && (!present.call && !present.intrinsic
            || func
                .layout_insts()
                .all(|(_, inst)| match func.inst_data(inst) {
                    InstData::Intrinsic { id, .. } => matches!(
                        id,
                        Intrinsic::Memcpy
                            | Intrinsic::Memmove
                            | Intrinsic::Memset
                            | Intrinsic::Memcmp
                            | Intrinsic::LifetimeStart
                            | Intrinsic::LifetimeEnd
                    ),
                    InstData::Invoke { .. } | InstData::X86RflagsRegion { .. } => false,
                    _ => true,
                }))
}

/// The body keeps RSP at its post-prologue value. The outgoing argument
/// area is reserved in the frame, including for guaranteed tail calls.
pub(super) fn rsp_frame_blocker(
    func: &Function,
    facts: &crate::kinds::FunctionFacts<'_>,
    shape: &FunctionShape,
) -> Option<&'static str> {
    if func.attrs.frame_pointer {
        return Some("required frame pointer");
    }
    if func.attrs.optnone || func.attrs.interrupt || func.attrs.naked {
        return Some("function attributes");
    }
    if shape.frame_register.is_some() {
        return Some("stack realignment");
    }
    if func.personality.is_some() || facts.kinds.landing_pad {
        return Some("exception handling");
    }
    if facts.kinds.stack_alloc {
        return Some("dynamic allocation");
    }
    if facts.kinds.inline_asm {
        return Some("inline assembly");
    }
    if func.sig.returns_twice
        || facts
            .calls
            .iter()
            .any(|&inst| lowering::returns_twice(func, func.inst_data(inst)))
    {
        return Some("returns twice");
    }
    if facts.kinds.intrinsic {
        for (_, inst) in func.layout_insts() {
            match func.inst_data(inst) {
                InstData::Intrinsic {
                    id: Intrinsic::FrameAddress | Intrinsic::StackSave | Intrinsic::StackRestore,
                    ..
                } => return Some("frame or stack observer"),
                InstData::Intrinsic {
                    id:
                        Intrinsic::Memcpy
                        | Intrinsic::Memmove
                        | Intrinsic::Memset
                        | Intrinsic::Memcmp
                        | Intrinsic::LifetimeStart
                        | Intrinsic::LifetimeEnd
                        | Intrinsic::VaStart,
                    ..
                } => {}
                InstData::Intrinsic { .. } | InstData::X86RflagsRegion { .. } => {
                    return Some("target or stack intrinsic");
                }
                _ => {}
            }
        }
    }
    None
}

/// A dense switch whose non-default cases fit at most two short tests.
/// Targets identify edges with the same block and copies.
pub(super) fn short_switch_ranges(
    values: &[u64],
    targets: &[usize],
) -> Option<Vec<(u64, u64, usize)>> {
    let mut cases: Vec<_> = values
        .iter()
        .copied()
        .zip(&targets[1..])
        .filter_map(|(value, &target)| (target != 0).then_some((value, target)))
        .collect();
    cases.sort_unstable();
    let mut ranges: Vec<(u64, u64, usize)> = Vec::new();
    for (value, target) in cases {
        if let Some((_, end, previous)) = ranges.last_mut()
            && value == *end + 1
            && target == *previous
        {
            *end = value;
        } else {
            if ranges.len() == 2 {
                return None;
            }
            ranges.push((value, value, target));
        }
    }
    Some(ranges)
}

/// Runs the allocator, places the extended-precision stack homes and
/// validates the result. Gives the allocation and those homes' slots.
pub(super) fn allocate(
    func: &Function,
    pools: &Pools,
    selection: &crate::select::Selection,
    pipeline: &crate::CodegenPipeline<'_>,
) -> Result<(Allocation, HashSet<u32>), String> {
    // Read the features once: the allocator tests every instruction.
    let features = pipeline.selector.x86_features();
    let is_call = |data: &InstData| is_call(func, data, features);
    let returns_twice = |data: &InstData| lowering::returns_twice(func, data);
    let input = crate::regalloc::AllocationInput {
        func,
        pools,
        selection,
        is_call: &is_call,
        returns_twice: &returns_twice,
    };
    let mut alloc = pipeline.allocator.allocate(&input);
    let f80_homes = f80::stack_homes(&input, &mut alloc)?;
    alloc.finish(&input);
    alloc.validate(&input)?;
    f80::validate_homes(&input, &alloc)?;
    Ok((alloc, f80_homes))
}

/// The spill slots, the staging slots after them, and the copy
/// temporary, which starts the area above the call area.
pub(super) struct SpillArea {
    pub vector_spills: HashMap<u32, u16>,
    pub has_vectors: bool,
    pub copy_temp: Option<u32>,
    pub spill_base: usize,
    pub packed_scalar_homes: Vec<(usize, u16)>,
    /// The first offset past the area.
    pub end: usize,
}

impl SpillArea {
    pub fn plan(
        func: &Function,
        alloc: &Allocation,
        f80_homes: HashSet<u32>,
        shape: &FunctionShape,
        calls: &CallArea,
        start: usize,
        pack_scalar_homes: bool,
    ) -> Self {
        let (has_wide_values, mut vector_spills) = sized_spills(func, alloc, |ty| match ty {
            Type::F80 => Some(128),
            Type::Vector(_) => Some(ptr(ty)),
            _ => None,
        });
        let has_vectors = shape.wrapper_bytes != 0 || shape.has_f80 || has_wide_values;
        for slot in f80_homes {
            vector_spills.insert(slot, 128);
        }
        // SIMD copies use reserved registers. Only lane insertion and shuffle
        // stage ordinary 512-bit vectors in memory.
        let needs_copy_temp = has_vectors
            && (shape.has_f80
                || func.layout_insts().any(|(_, i)| match func.inst_data(i) {
                    InstData::VectorInsert { .. } | InstData::VectorShuffle { .. } => {
                        shape.simd_bits == 512
                    }
                    data => intrinsic_needs_frame(data),
                }));
        let copy_temp = needs_copy_temp.then_some(alloc.spill_slots + calls.staging as u32);
        if let Some(slot) = copy_temp {
            vector_spills.insert(slot, shape.simd_bits);
        }
        let spill_base = start.next_multiple_of(if shape.wide_vectors {
            shape.simd_bytes as usize
        } else {
            8
        });
        let mut end = spill_base
            + 8 * (alloc.spill_slots as usize
                + calls.staging
                + if needs_copy_temp {
                    shape.simd_bytes as usize / 8
                } else {
                    0
                });
        let mut packed_scalar_homes = Vec::new();
        if pack_scalar_homes && !has_vectors && alloc.edits.is_empty() && calls.staging == 0 {
            let mut widths = vec![32; alloc.spill_slots as usize];
            for i in 0..func.num_values() {
                let value = Value::new(i);
                if let Some(Loc::Stack(slot)) = alloc.loc(value) {
                    let width = &mut widths[slot as usize];
                    *width = (*width).max(ptr(func.value_type(value)));
                }
            }
            end = spill_base;
            for width in widths {
                let bytes = usize::from(width / 8);
                packed_scalar_homes.push((reserve(&mut end, bytes, bytes), width));
            }
        }
        Self {
            vector_spills,
            has_vectors,
            copy_temp,
            spill_base,
            packed_scalar_homes,
            end,
        }
    }

    /// Put frequently referenced scalar spill homes in shorter frame
    /// displacements. Permuting the locations preserves the allocation and
    /// every transfer even when a caller save owns one of the homes.
    pub fn shorten_displacements(
        &self,
        func: &Function,
        alloc: &mut Allocation,
        selection: &crate::select::Selection,
        frame_top: usize,
        short_frame: bool,
    ) {
        let slots = alloc.spill_slots as usize;
        if slots < 2
            || self.has_vectors
            || !self.packed_scalar_homes.is_empty()
            || (0..func.num_values()).any(|i| func.value_type(Value::new(i)) == Type::I128)
        {
            return;
        }
        let bytes = |slot: usize| {
            let offset = self.spill_base + 8 * slot;
            if frame_top - offset <= 128 {
                1 // disp8 from rbp
            } else if short_frame && offset <= 127 {
                1 + usize::from(offset != 0) // SIB and optional disp8 from rsp
            } else {
                4 // disp32 from rbp
            }
        };
        let mut destinations: Vec<_> = (0..slots).collect();
        destinations.sort_unstable_by_key(|&slot| (bytes(slot), slot));
        if bytes(destinations[0]) == bytes(destinations[slots - 1]) {
            return;
        }

        use regalloc::{OperandKind, ValuePart};
        let mut counts = vec![0usize; slots];
        let mut count = |loc| {
            if let Some(Loc::Stack(slot)) = loc {
                counts[slot as usize] += 1;
            }
        };
        for &block in &alloc.order {
            for &value in func.block_params(block) {
                count(alloc.param_loc(block, ValuePart::low(value)));
            }
            for &inst in func.block_insts(block) {
                if selection.covered(inst) {
                    continue;
                }
                let edit = alloc.edits.instruction_index(inst);
                selection.for_each_operand(func, inst, |value| {
                    count(alloc.operand_loc(edit, ValuePart::low(value), OperandKind::Use));
                });
                for &value in func.inst_results(inst) {
                    count(alloc.operand_loc(edit, ValuePart::low(value), OperandKind::Def));
                }
            }
        }
        alloc.edits.for_each_transfer(|(dst, src)| {
            count(Some(dst));
            count(Some(src));
        });
        let mut sources: Vec<_> = (0..slots).collect();
        sources.sort_unstable_by_key(|&slot| (std::cmp::Reverse(counts[slot]), bytes(slot), slot));
        let old: usize = sources.iter().map(|&s| counts[s] * bytes(s)).sum();
        let new: usize = sources
            .iter()
            .zip(&destinations)
            .map(|(&s, &d)| counts[s] * bytes(d))
            .sum();
        if new >= old {
            return;
        }
        let mut permutation = vec![0; slots];
        for (source, destination) in sources.into_iter().zip(destinations) {
            permutation[source] = destination as u32;
        }
        let map = |loc| match loc {
            Loc::Stack(slot) => Loc::Stack(permutation[slot as usize]),
            loc => loc,
        };
        for loc in alloc.locs.iter_mut().flatten().flatten() {
            *loc = map(*loc);
        }
        alloc.edits.map_locations(map);
    }
}

/// Private slots for MXCSR, the x87 control and status words, a saved
/// RBX, string port I/O and FLAGS regions, each present only when an
/// instruction needs it.
pub(super) struct SystemSlots {
    pub mxcsr_save: Option<usize>,
    pub mxcsr_access: Option<usize>,
    pub x87_state: Option<usize>,
    pub cx16_save: Option<usize>,
    pub string_io_home: Option<usize>,
    pub rflags_home: Option<usize>,
    /// The first offset past the slots.
    pub end: usize,
}

impl SystemSlots {
    pub fn plan(
        func: &Function,
        present: crate::kinds::InstKinds,
        features: keel_asm_ir::x86::Features,
        mut offset: usize,
    ) -> Self {
        let (mut mxcsr, mut x87, mut cx16, mut string_io) = (false, false, false, false);
        let mut rflags_bytes = 0;
        if present.intrinsic || present.atomic {
            for (_, inst) in func.layout_insts() {
                let data = func.inst_data(inst);
                match *data {
                    InstData::Intrinsic { id, .. } => match id {
                        Intrinsic::X86Cpuid
                        | Intrinsic::X86CpuXcr0
                        | Intrinsic::X86Cx16Cmpxchg16b => cx16 = true,
                        Intrinsic::X86SseReadMxcsr | Intrinsic::X86SseSwapMxcsr => mxcsr = true,
                        Intrinsic::X86X87ReadCwNowait
                        | Intrinsic::X86X87ReadSwNowait
                        | Intrinsic::X86X87ReadCwWait
                        | Intrinsic::X86X87ReadSwWait
                        | Intrinsic::X86X87ExchangeCw => x87 = true,
                        _ => string_io |= id.x86_string_port_io().is_some(),
                    },
                    InstData::X86RflagsRegion { ref plan, .. } => {
                        rflags_bytes =
                            rflags_bytes.max(8 * (1 + plan.captures.len() + plan.observations));
                    }
                    _ => cx16 = cx16 || lowering::wide_atomic(func, data),
                }
            }
        }
        // Without SSE4.1, rounding reads MXCSR through this slot.
        let mxcsr_save = (!features.sse41 && present.rounding).then(|| reserve(&mut offset, 1, 4));
        let mxcsr_access = mxcsr.then(|| reserve(&mut offset, 4, 8));
        let x87_state = x87.then(|| reserve(&mut offset, 2, 4));
        let cx16_save = cx16.then(|| reserve(&mut offset, 8, 8));
        let string_io_home =
            string_io.then(|| reserve(&mut offset, 8, string_port_io::FRAME_BYTES));
        let rflags_home = (rflags_bytes != 0).then(|| reserve(&mut offset, 8, rflags_bytes));
        Self {
            mxcsr_save,
            mxcsr_access,
            x87_state,
            cx16_save,
            string_io_home,
            rflags_home,
            end: offset,
        }
    }
}

/// Plans each inline assembly statement. Only inline assembly needs the
/// module index; most functions have none.
pub(super) fn plan_inline_asm(
    symbols: &crate::symbols::Symbols<'_>,
    func: &Function,
    present: crate::kinds::InstKinds,
    shape: &FunctionShape,
    features: keel_asm_ir::x86::Features,
    policy: inline_asm::Policy,
    direct: Option<&inline_asm::DirectContext<'_>>,
) -> Result<HashMap<Inst, inline_asm::Plan>, String> {
    let mut function_index = None;
    let mut inline_asm_plans = HashMap::default();
    if !present.inline_asm {
        return Ok(inline_asm_plans);
    }
    for block in func.blocks() {
        let insts = func.block_insts(block);
        for (index, &inst) in insts.iter().enumerate() {
            if !matches!(func.inst_data(inst), InstData::InlineAsm { .. }) {
                continue;
            }
            let function_index = *function_index.get_or_insert_with(|| {
                symbols
                    .function_index(&func.name)
                    .expect("lowered function keeps its module identity") as u64
            });
            let plan = inline_asm::plan(
                symbols,
                func,
                inst,
                shape,
                inline_asm::PlanOptions {
                    unique: (function_index << 32) | inst.index() as u64,
                    avx512f: features.avx512f,
                    policy,
                    direct,
                    next: insts.get(index + 1).copied(),
                },
            )?;
            inline_asm_plans.insert(inst, plan);
        }
    }
    Ok(inline_asm_plans)
}

/// The callee-saved registers the prologue pushes: those the allocator
/// used, RBX for CX16 and CPUID, those inline assembly clobbers, and the
/// frame register.
pub(super) fn saved_registers(
    alloc: &Allocation,
    cx16_save: bool,
    inline_asm_plans: &HashMap<Inst, inline_asm::Plan>,
    frame_register: Option<u8>,
) -> Vec<u8> {
    let mut saved = alloc.callee_saved_used.clone();
    // A fault can interrupt CX16 while RBX holds desired.low. The normal
    // prologue save/CFI must describe the original caller value even when
    // the allocator never used RBX (including an empty custom pool).
    if cx16_save && !saved.contains(&3) {
        saved.push(3);
    }
    for plan in inline_asm_plans.values() {
        for r in [3, 12, 13, 14, 15] {
            if plan.saved_regs().contains(&r) && !saved.contains(&r) {
                saved.push(r);
            }
        }
    }
    if let Some(r) = frame_register
        && !saved.contains(&r)
    {
        saved.push(r);
    }
    saved
}

/// No call boundary, implicit helper, stack observer or local storage
/// needs RSP alignment in this leaf. Saved-register pushes need only
/// eight-byte slots; keep the incoming/outgoing SysV call contract.
pub(super) fn simple_leaf(
    func: &Function,
    symbols: &crate::symbols::Symbols<'_>,
    present: crate::kinds::InstKinds,
    features: keel_asm_ir::x86::Features,
) -> bool {
    let has_tls_address = present.symbol_addr
        && symbols.has_thread_locals()
        && func.layout_insts().any(|(_, i)| match func.inst_data(i) {
            InstData::SymbolAddr { symbol } => symbols
                .data_object(func.symbol_name(*symbol))
                .is_some_and(|data| data.thread_local),
            _ => false,
        });
    !has_tls_address
        && symbols.module.files.is_empty()
        && func.personality.is_none()
        && !func.layout_insts().any(|(_, i)| {
            let d = func.inst_data(i);
            is_call(func, d, features)
                || intrinsic_needs_frame(d)
                || matches!(
                    d,
                    InstData::X86RflagsRegion { .. }
                        | InstData::InlineAsm { .. }
                        | InstData::ReturnCall { .. }
                        | InstData::ReturnCallIndirect { .. }
                        | InstData::Invoke { .. }
                        | InstData::LandingPad { .. }
                )
        })
}

// Packed FMA uses only SIMD and mask registers, even for a separate merge.
fn intrinsic_needs_frame(data: &InstData) -> bool {
    matches!(data, InstData::Intrinsic { id, .. } if id.x86_avx512_fma_opcode().is_none())
}

/// These scalar bodies use RDX as scratch only for indexed addresses.
/// Leaves can also use R11 for values when the copy temporary moves elsewhere.
pub(super) fn compact_scalar_body(func: &Function, allow_calls: bool) -> bool {
    let scalar = |ty| matches!(ty, Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr);
    !func.sig.variadic
        && func.sig.returns.len() <= 1
        && func
            .sig
            .params
            .iter()
            .chain(&func.sig.returns)
            .all(|p| p.purpose == Purpose::Normal && scalar(p.ty))
        && func.layout_insts().all(|(_, inst)| {
            let data = func.inst_data(inst);
            if allow_calls && let InstData::Call { func: callee, args } = data {
                let sig = &func.callee(*callee).sig;
                // These calls need only register copies and return at most
                // one word in RAX. The allocator handles their clobbers.
                return !sig.variadic
                    && !sig.returns_twice
                    && !args.has_explicit_abi()
                    && sig.params.len() <= 6
                    && sig.returns.len() <= 1
                    && sig
                        .params
                        .iter()
                        .chain(&sig.returns)
                        .all(|p| p.purpose == Purpose::Normal && scalar(p.ty));
            }
            if !matches!(
                data,
                InstData::Iconst { .. }
                    | InstData::Load { .. }
                    | InstData::Store { .. }
                    | InstData::Icmp { .. }
                    | InstData::Convert { .. }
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
                            | BinaryOp::Rotl
                            | BinaryOp::Rotr
                            | BinaryOp::Ptradd,
                        ..
                    }
                    | InstData::Brif { .. }
                    | InstData::Jump { .. }
                    | InstData::Return { .. }
                    | InstData::Trap
            ) {
                return false;
            }
            let mut scalar_operands = true;
            data.for_each_operand(|v| scalar_operands &= scalar(func.value_type(func.resolve(v))));
            scalar_operands
                && func
                    .inst_results(inst)
                    .iter()
                    .all(|&v| scalar(func.value_type(v)))
        })
}

/// What `sub rsp` allocates below the saved registers, given `offset`
/// bytes of frame contents.
pub(super) fn frame_size(
    goal: crate::CodegenGoal,
    shape: &FunctionShape,
    simple_leaf: bool,
    rsp_frame: bool,
    saved: &[u8],
    offset: usize,
    call_alignment: usize,
) -> Result<usize, String> {
    let frame_register = shape.frame_register;
    let frame_size = if (rsp_frame || goal == crate::CodegenGoal::Size)
        && simple_leaf
        && offset == 0
        && frame_register.is_none()
    {
        0
    } else {
        // An RBP frame aligns RSP with its initial push. With an RSP
        // frame the return address counts toward call-site alignment.
        let pushed = 8 * (saved.len() + usize::from(rsp_frame));
        (offset + pushed).next_multiple_of(call_alignment) - pushed
            + if frame_register.is_some() {
                shape.frame_align - 1
            } else {
                0
            }
    };
    if frame_size > i32::MAX as usize / 2 {
        return Err(format!("frame of {frame_size} bytes is too large"));
    }
    Ok(frame_size)
}

/// A Size function without frame storage can keep the CFA relative to RSP.
pub(super) fn register_only_size_frame(
    func: &Function,
    present: crate::kinds::InstKinds,
    named: &sysv::Placement,
    frame_bytes: usize,
) -> bool {
    frame_bytes == 0
        && named.stack == 0
        && !func.attrs.frame_pointer
        && !func.attrs.optnone
        && !func.attrs.naked
        && !func.attrs.interrupt
        && !func.sig.variadic
        && !present.inline_asm
        && has_fixed_frame(func, present)
        && (!present.call
            || !func
                .layout_insts()
                .any(|(_, inst)| crate::lowering::returns_twice(func, func.inst_data(inst))))
}

/// An odd number of saved GPRs aligns RSP for calls without a frame
/// pointer or an additional stack adjustment. Restrict the speed policy
/// to small local pointer wrappers with no stack storage or observers.
pub(super) fn register_only_frame(
    func: &Function,
    facts: &crate::kinds::FunctionFacts<'_>,
    named: &sysv::Placement,
    saved: &[u8],
    offset: usize,
) -> bool {
    let present = facts.kinds;
    offset == 0
        && !func.attrs.frame_pointer
        && func.local
        && (2..=3).contains(&func.sig.params.len())
        && func.sig.params[0].ty == Type::Ptr
        && (func.sig.returns.is_empty()
            || func.sig.returns.len() == 1 && func.sig.returns[0].ty == Type::Ptr)
        && func.blocks().take(19).count() <= 18
        && func.layout_insts().count() <= 160
        && !func.sig.variadic
        && !func.sig.returns_twice
        && !func.attrs.optnone
        && func.personality.is_none()
        && named.stack == 0
        && func.num_stack_slots() == 0
        && saved.len() >= 3
        && saved.len() % 2 == 1
        && present.call
        && !present.return_call
        && !present.intrinsic
        && !present.inline_asm
        && !present.landing_pad
        && func.sig.params.iter().all(|p| p.purpose == Purpose::Normal)
        && facts.calls.iter().all(|&i| {
            let InstData::Call { func: callee, args } = func.inst_data(i) else {
                return false;
            };
            let sig = &func.callee(*callee).sig;
            !sig.variadic
                && !sig.returns_twice
                && !args.has_explicit_abi()
                && args.len() <= 6
                && sig.params.iter().all(|p| p.purpose == Purpose::Normal)
        })
}

/// Size mode and tree selection (`optimized`) also omit eligible C leaf
/// frames, as do vector leaves. Keep frames for stack observers and
/// functions needing frame storage.
pub(super) fn frameless(
    func: &Function,
    optimized: bool,
    simple_leaf: bool,
    has_vectors: bool,
    frame_size: usize,
    named: &sysv::Placement,
    saved: &[u8],
) -> bool {
    !func.attrs.frame_pointer
        && (func.sig.cc == CallConv::Fast
            || (func.sig.cc == CallConv::C && (has_vectors || optimized)))
        && simple_leaf
        && frame_size == 0
        && named.stack == 0
        && saved.is_empty()
        && func.sig.params.iter().all(|p| p.purpose == Purpose::Normal)
}

/// The return site that owns the shared epilogue, in size mode.
///
/// A near JMP costs five bytes. Share only when the epilogue costs more,
/// and use an existing return site to avoid adding a copy or branch there.
pub(super) fn shared_return(
    func: &Function,
    goal: crate::CodegenGoal,
    alloc: &Allocation,
    saved: &[u8],
    register_only_frame: bool,
    frame_size: usize,
) -> Option<Inst> {
    if goal != crate::CodegenGoal::Size || saved.is_empty() {
        return None;
    }
    let pop_bytes: usize = saved.iter().map(|&r| 1 + usize::from(r >= 8)).sum();
    let frame_restore = match (register_only_frame, frame_size) {
        (true, 0) => 0,
        (true, _) => 2,
        (false, _) => 5,
    };
    let epilogue_bytes = pop_bytes + 1 + frame_restore;
    if epilogue_bytes > 5 {
        let mut returns = alloc
            .order
            .iter()
            .flat_map(|&block| func.block_insts(block))
            .copied()
            .filter(|&inst| matches!(func.inst_data(inst), InstData::Return { .. }));
        returns.next().and_then(|_| returns.next_back())
    } else {
        None
    }
}
