//! The phases of [`FunctionCompiler::new`], in the order it
//! runs them: preflight checks, the call area at the bottom of the frame,
//! inline assembly plans, the allocation pools, selection and its covers,
//! allocation, and the spill area.
use super::*;
use crate::cover::Cover;
use crate::stack_frame::{reserve, sized_spills};

/// Rejects signatures the target cannot call or return through.
pub(super) fn preflight(
    func: &Function,
    symbols: &crate::symbols::Symbols<'_>,
    linux: bool,
) -> Result<(), String> {
    if linux && func.personality.is_some() {
        return Err("exception handling on AArch64 Linux is not supported yet".into());
    }
    if linux {
        for (_, inst) in func.layout_insts() {
            let feature = match func.inst_data(inst) {
                InstData::Neon { op, ty, .. } => {
                    use keel_ir::NeonIntrinsic::*;
                    match op {
                        Sdot | Udot | SdotLane | UdotLane => "FEAT_DotProd",
                        Smmla | Ummla | Usmmla => "FEAT_I8MM",
                        Bfdot | Bfmmla | Bfcvtn | Bfcvtn2 => "FEAT_BF16",
                        _ if ty.vector().map_or(*ty, |v| v.lane_type()) == Type::F16 => "FEAT_FP16",
                        _ => continue,
                    }
                }
                InstData::Convert {
                    op: ConvertOp::Fptrunc,
                    ty,
                    ..
                } if ty.vector().map_or(*ty, |v| v.lane_type()) == Type::BF16 => "FEAT_BF16",
                _ => continue,
            };
            return Err(format!(
                "{} requires {feature}, which AArch64 Linux targets do not assume",
                func.display_inst(inst)
            ));
        }
    }
    // Every Apple arm64 CPU has FEAT_SHA256. Linux AArch64 does not assume it.
    if linux
        && let Some(id) = func
            .layout_insts()
            .find_map(|(_, i)| match func.inst_data(i) {
                InstData::Intrinsic { id, .. } if id.is_aarch64_target() => Some(*id),
                _ => None,
            })
    {
        return Err(format!(
            "{id} requires FEAT_SHA256, which AArch64 Linux targets do not assume"
        ));
    }
    let (CallConv::C | CallConv::Fast) = func.sig.cc;
    match func.sig.returns.as_slice() {
        [] => {}
        // The C ABI has the callee extend these to 32 bits. Private
        // cc(fast) edges only require the declared narrow value.
        [
            AbiParam {
                ty: Type::I8 | Type::I16,
                ext: ArgExt::None,
                ..
            },
        ] if func.sig.cc == CallConv::C && !linux => {
            return Err(
                "an i8/i16 return value needs `sext` or `uext`: C callers expect 32 bits".into(),
            );
        }
        [_] => {}
        _ => {
            abi::multi_result_locs(&func.sig)?;
        }
    }
    check_callees(func, symbols, linux)?;
    // The target of an indirect call may be an external function.
    for (_, sig) in func.signatures() {
        check_call_signature(|| format!("indirect call {sig}"), sig, !linux)?;
    }
    Ok(())
}

/// Rejects instructions the backend cannot lower: x86 intrinsics and
/// FLAGS regions, and high multiplies of i128.
pub(super) fn check_instructions(
    func: &Function,
    present: crate::kinds::InstKinds,
) -> Result<(), String> {
    for (_, inst) in func.layout_insts().filter(|_| present.intrinsic) {
        if matches!(func.inst_data(inst), InstData::X86RflagsRegion { .. })
            || matches!(func.inst_data(inst), InstData::Intrinsic { id,.. } if id.is_x86_target())
        {
            return Err(
                "x86 architectural intrinsic (including F16C) is not supported on AArch64".into(),
            );
        }
    }

    for (_, inst) in func.layout_insts().filter(|_| present.high_multiply) {
        if let InstData::Binary {
            op: op @ (BinaryOp::Umulhi | BinaryOp::Smulhi),
            args,
        } = func.inst_data(inst)
            && func.value_type(func.resolve(args[0])) == Type::I128
        {
            return Err(format!("{op} on i128 is not supported yet"));
        }
        if let InstData::Overflow {
            op: op @ (OverflowOp::Umul | OverflowOp::Smul),
            args,
        } = func.inst_data(inst)
            && func.value_type(func.resolve(args[0])) == Type::I128
        {
            return Err(format!("{op} on i128 is not supported yet"));
        }
    }
    Ok(())
}

/// A tail call's arguments must all go in registers: the caller's
/// frame, where stack arguments would go, is gone by the jump.
pub(super) fn check_tail_calls(
    facts: &crate::kinds::FunctionFacts<'_>,
    linux: bool,
) -> Result<(), String> {
    let func = facts.func;
    for (inst, args, sig) in facts.tail_calls() {
        let kinds = arg_kinds(func, &sig.params, args);
        let (locs, stack) = abi::arg_locs_for(&kinds, sig.params.len(), linux);
        let in_regs = locs
            .iter()
            .all(|loc| matches!(loc, ArgLoc::Value(Slot::Reg(_))));
        if stack > 0 || !in_regs {
            return Err(format!(
                "`{}` needs stack or struct arguments, which tail calls do not support",
                func.display_inst(inst)
            ));
        }
        // An sret result may have to be loaded into registers on return,
        // which the callee would not do.
        if func
            .sig
            .params
            .iter()
            .any(|p| matches!(p.purpose, Purpose::Sret(_)))
        {
            return Err("a function returning a struct cannot make tail calls".into());
        }
    }
    Ok(())
}

/// The bottom of the frame: what calls need (their stack arguments,
/// copies of big structs passed by value, and a slot for an `sret`
/// address), then this function's parameter memory and Linux variadic
/// save area.
pub(super) struct CallArea {
    pub call_layouts: HashMap<Inst, abi::CallLayout>,
    pub copy_base: usize,
    pub sret_save: Option<usize>,
    pub param_areas: Vec<Option<usize>>,
    pub variadic_area: Option<usize>,
    pub spill_base: usize,
}

impl CallArea {
    pub fn plan(
        func: &Function,
        facts: &crate::kinds::FunctionFacts<'_>,
        param_locs: &[ArgLoc],
        linux: bool,
    ) -> Result<Self, String> {
        let (mut outgoing, mut copies, mut needs_sret_save) = (0, 0u64, false);
        let mut call_layouts = HashMap::default();
        for &inst in &facts.calls {
            let data = func.inst_data(inst);
            if matches!(
                data,
                InstData::ReturnCall { .. } | InstData::ReturnCallIndirect { .. }
            ) {
                continue;
            }
            let (args, sig) = lowering::call_operands(func, inst).expect("recorded call");
            let params = &sig.params;
            // Up to four named scalars take at most eight registers of a
            // class: they need neither stack nor copies.
            if args.len() == params.len()
                && args.len() <= 4
                && params.iter().all(|p| p.purpose == Purpose::Normal)
            {
                continue;
            }
            let kinds = arg_kinds(func, params, args);
            let layout = abi::CallLayout::new(&kinds, params.len(), linux);
            outgoing = outgoing.max(layout.stack_bytes);
            copies = copies.max(layout.copy_bytes);
            needs_sret_save |= layout
                .locations
                .iter()
                .any(|loc| matches!(loc, ArgLoc::SretRegs(_)));
            call_layouts.insert(inst, layout);
        }
        let copy_base = (outgoing as usize).next_multiple_of(16);
        let mut offset = copy_base + copies as usize;
        let sret_save = needs_sret_save.then(|| reserve(&mut offset, 8, 8));
        let param_areas = crate::stack_frame::parameter_homes(
            &func.sig.params,
            param_locs
                .iter()
                .map(|loc| matches!(loc, ArgLoc::InRegs(_) | ArgLoc::SretRegs(_))),
            &mut offset,
        );
        let variadic_area = (linux && func.sig.variadic).then(|| reserve(&mut offset, 16, 192));
        let spill_base = offset.next_multiple_of(8);
        Ok(Self {
            call_layouts,
            copy_base,
            sret_save,
            param_areas,
            variadic_area,
            spill_base,
        })
    }
}

/// Inline assembly plans, and the callee-saved registers the assembly
/// clobbers: saved by the prologue, and never allocated, so no value
/// lives in one across the assembly.
pub(super) struct InlineAsmPlans {
    pub asm_saved: Vec<u8>,
    pub asm_float_saved: Vec<u8>,
    pub has_opaque_asm: bool,
    pub asm_plans: HashMap<Inst, AsmPlan>,
}

impl InlineAsmPlans {
    pub fn plan(
        func: &Function,
        present: crate::kinds::InstKinds,
        moves_sp: bool,
    ) -> Result<Self, String> {
        let (mut asm_saved, mut asm_float_saved) = (Vec::new(), Vec::new());
        let mut has_opaque_asm = false;
        let mut asm_plans = HashMap::default();
        for (_, inst) in func.layout_insts().filter(|_| present.inline_asm) {
            let InstData::InlineAsm { asm, args } = func.inst_data(inst) else {
                continue;
            };
            let at = |message: String| format!("`{}`: {message}", func.display_inst(inst));
            for (&constraint, &arg) in asm.inputs.iter().zip(args) {
                if let AsmOperand::Tied(out) = constraint
                    && func.value_type(func.resolve(arg)) != asm.outputs[out as usize].1
                {
                    return Err(at("different-width asm ties require the x86 backend".into()));
                }
            }
            let plan = AsmPlan::new(func, asm, args).map_err(at)?;
            has_opaque_asm |= !plan.passthrough;
            asm_plans.insert(inst, plan);
            for clobber in &asm.clobbers {
                let AsmClobber::Reg(r) = *clobber else {
                    continue;
                };
                match (r.float, r.num) {
                    (false, 18) => return Err(at("x18 is reserved by the platform".into())),
                    (false, 29) => return Err(at("x29 is the frame pointer".into())),
                    (false, BASE) if moves_sp => {
                        return Err(at(
                            "x19 is the base pointer of a function that allocates stack".into(),
                        ));
                    }
                    (false, n) if REGISTERS.callee_saved.contains(&n) => asm_saved.push(n),
                    (true, n) if REGISTERS.float_callee_saved.contains(&n) => {
                        asm_float_saved.push(n)
                    }
                    _ => {}
                }
            }
        }
        Ok(Self {
            asm_saved,
            asm_float_saved,
            has_opaque_asm,
            asm_plans,
        })
    }
}

/// Whether the function reads a thread-local through the TLS getter.
pub(super) fn has_tls_getter(
    func: &Function,
    symbols: &crate::symbols::Symbols<'_>,
    present: crate::kinds::InstKinds,
) -> bool {
    present.symbol_addr
        && symbols.has_thread_locals()
        && func.layout_insts().any(|(_, i)| match func.inst_data(i) {
            InstData::SymbolAddr { symbol } => symbols
                .data_object(func.symbol_name(*symbol))
                .is_some_and(|data| data.thread_local),
            _ => false,
        })
}

/// Whether caller-save allocation can use x0-x7 with ABI staging. The
/// existing private-leaf bank takes precedence and retains its register order.
/// Custom pools and ABI paths with other fixed-register contracts stay reserved.
/// Inline assembly and landing pads keep values out of the registers they name
/// through [`declare_fixed_gprs`].
pub(super) fn extended_argument_bank(
    func: &Function,
    pools: &Pools,
    has_tls_getter: bool,
    linux: bool,
) -> bool {
    !has_tls_getter
        && !func.attrs.optnone
        && !func.attrs.naked
        && !func.attrs.interrupt
        && !func.sig.returns_twice
        && !func.sig.variadic
        && func.debug_vars.is_empty()
        && pools.caller_saved == REGISTERS.caller_saved
        && pools.callee_saved == REGISTERS.callee_saved
        && !func.layout_insts().any(|(_, i)| {
            matches!(
                func.inst_data(i),
                InstData::VaArg { .. } | InstData::AggregateVaArg { .. }
            ) || linux && matches!(func.inst_data(i), InstData::InlineAsm { .. })
                || lowering::returns_twice(func, func.inst_data(i))
        })
}

/// Names the argument registers that inline assembly works in and the two that
/// hold the exception at a landing pad. The allocator keeps every value that is
/// live there out of them, so that the copies into and out of the assembly can
/// run one after the other.
pub(super) fn declare_fixed_gprs(
    func: &Function,
    asm: &InlineAsmPlans,
    selection: &mut crate::select::Selection,
) {
    for (&inst, plan) in &asm.asm_plans {
        let effect = plan.gprs();
        if effect != 0 {
            selection.declare_gpr_effect(inst, effect);
            selection.fixed_gprs |= effect;
        }
    }
    if func.personality.is_some() {
        selection.landing_pad_gprs = 0b11;
        for (_, inst) in func.layout_insts() {
            if matches!(func.inst_data(inst), InstData::LandingPad { .. }) {
                selection.declare_gpr_effect(inst, selection.landing_pad_gprs);
            }
        }
    }
}

pub(super) fn argument_bank(
    func: &Function,
    module: &Module,
    pools: &Pools,
    incoming: u32,
    has_tls_getter: bool,
    linux: bool,
) -> bool {
    !linux
        && func.sig.cc == CallConv::Fast
        && !has_tls_getter
        && module.files.is_empty()
        && func.personality.is_none()
        && incoming == 0
        && !func
            .layout_insts()
            .any(|(_, i)| matches!(func.inst_data(i), InstData::StackAddr { .. }))
        && func.sig.params.iter().all(|p| p.purpose == Purpose::Normal)
        && pools.caller_saved == REGISTERS.caller_saved
        && pools.callee_saved == REGISTERS.callee_saved
        && pools.float_caller_saved == REGISTERS.float_caller_saved
        && pools.float_callee_saved == REGISTERS.float_callee_saved
        && func
            .blocks()
            .flat_map(|b| {
                func.block_params(b).iter().copied().chain(
                    func.block_insts(b)
                        .iter()
                        .flat_map(|&i| func.inst_results(i).iter().copied()),
                )
            })
            .all(|v| {
                matches!(
                    func.value_type(v),
                    Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr
                )
            })
        && !func.layout_insts().any(|(_, i)| {
            let d = func.inst_data(i);
            is_call(func, d)
                || matches!(d, InstData::ReturnCall { func: callee, .. }
                    if !register_tail_call(&func.callee(*callee).sig))
                || matches!(
                    d,
                    InstData::Intrinsic { .. }
                        | InstData::InlineAsm { .. }
                        | InstData::ReturnCallIndirect { .. }
                        | InstData::LandingPad { .. }
                )
        })
}

/// The registers the allocator may use: the target's pools, widened by
/// the argument bank and narrowed by the base register and inline
/// assembly clobbers.
pub(super) struct AllocationPools {
    private_callers: Vec<u8>,
    callee_saved: Vec<u8>,
    float_callee_saved: Vec<u8>,
}

impl AllocationPools {
    pub fn plan(
        pools: &Pools,
        private_bank: bool,
        extended_bank: bool,
        asm: &InlineAsmPlans,
        moves_sp: bool,
    ) -> Self {
        let mut private_callers = Vec::new();
        if private_bank {
            private_callers.extend(0..8);
        }
        private_callers.extend_from_slice(pools.caller_saved);
        if extended_bank {
            private_callers.extend(0..8);
        }
        let callee_saved: Vec<u8> = (pools.callee_saved.iter().copied())
            .filter(|&r| !(moves_sp && r == BASE) && !asm.asm_saved.contains(&r))
            .collect();
        let float_callee_saved: Vec<u8> = (pools.float_callee_saved.iter().copied())
            .filter(|r| !asm.asm_float_saved.contains(r))
            .collect();
        Self {
            private_callers,
            callee_saved,
            float_callee_saved,
        }
    }

    pub fn pools<'p>(&'p self, pools: &Pools<'p>) -> Pools<'p> {
        Pools {
            caller_saved: &self.private_callers,
            callee_saved: &self.callee_saved,
            float_callee_saved: &self.float_callee_saved,
            ..*pools
        }
    }
}

/// The selection and the AArch64 covers layered on it, each keyed by the
/// instruction it replaces.
pub(super) struct Covers {
    pub selection: crate::select::Selection,
    pub absolute_values: HashMap<Inst, Value>,
    pub absolute_differences: HashMap<Inst, absolute_diff::ExactSabal>,
    pub packed_absolute_values: HashMap<Inst, Value>,
    pub packed_minmax: HashMap<Inst, packed_minmax::MinMax>,
    pub extended_adds: HashMap<Inst, extended_add::ExtendedAdd>,
    pub packed_low_loads: HashMap<Inst, Value>,
    pub replicate_loads: HashMap<Inst, Value>,
    pub shifted_tests: HashMap<Inst, shifted_test::Test>,
    pub constant_shifts: HashMap<Inst, u32>,
    pub widening_adds: HashMap<Inst, vector::WideningAdd>,
    pub fused_compares: HashSet<Value>,
}

impl Covers {
    pub fn select(
        has_opaque_asm: bool,
        pipeline: &crate::CodegenPipeline<'_>,
        facts: &crate::kinds::FunctionFacts<'_>,
        leaf_summaries: &leaf_calls::Summaries,
        inline_copies: bool,
        size: bool,
        linux: bool,
    ) -> Self {
        let func = facts.func;
        let (present, uses) = (facts.kinds, &facts.machine_uses);
        let size_comparisons = size && !func.attrs.optnone;
        let immediate_operand = |data: &InstData| {
            folded_imm(func, data, size_comparisons)
                .map(|(v, _)| v)
                .into_iter()
        };
        let mut selection = {
            backend_scope!(Selection);
            pipeline.selector.select_with_uses(
                func,
                crate::select::Target::Aarch64,
                &|data| {
                    immediate_operand(data)
                        .chain(folded_constants(func, data, linux))
                        .chain(folded_divisor(func, data))
                        .chain(lowering::wide_shift_count(func, data).map(|(v, _)| v))
                        .chain(
                            inline_copies
                                .then(|| intrinsic::inline_copy(func, data))
                                .flatten()
                                .map(|(length, _)| length),
                        )
                        .collect()
                },
                uses,
            )
        };
        selection.omitted_defs = crate::kinds::unused_cas_flags(facts);
        // The Linux exclusive-pair sequences work in x0-x5.
        selection.inline_atomics = !linux;
        if func.num_blocks() >= 64 {
            // A switch-only dispatch block has its own allocation behavior.
            // Qualify a single dense switch that shares a block with work.
            let mut switches = func.blocks().filter_map(|block| {
                let insts = func.block_insts(block);
                let &last = insts.last()?;
                crate::dispatch_tail::is_large_dense_switch(func, last).then_some(insts.len() > 1)
            });
            selection.large_dispatch_allocation =
                switches.next() == Some(true) && switches.next().is_none();
        }
        let on = |cover| selection.enabled(cover);
        let [
            abs,
            abs_diff,
            packed_abs,
            minmax,
            extended_add,
            select_compare,
        ] = [
            Cover::Aarch64Abs,
            Cover::Aarch64AbsDiff,
            Cover::PackedAbs,
            Cover::Aarch64PackedMinmax,
            Cover::Aarch64ExtendedAdd,
            Cover::Aarch64SelectCompare,
        ]
        .map(on);
        let [low, replicate, immediate, widening_add, compare_branch] = [
            Cover::Aarch64PackedLowLoad,
            Cover::Aarch64ReplicateLoad,
            Cover::Aarch64VectorImmediate,
            Cover::Aarch64WideningAdd,
            Cover::CompareBranch,
        ]
        .map(on);
        // Each cover is anchored at an instruction kind; without one it
        // selects nothing and leaves the selection untouched.
        let absolute_values = if present.select && abs {
            crate::absolute::select(facts, &mut selection, crate::absolute::Kind::Scalar)
        } else {
            HashMap::default()
        };
        let absolute_differences = if present.signed_widen_low_i64x2 && abs_diff {
            absolute_diff::select(facts, &mut selection)
        } else {
            HashMap::default()
        };
        let packed_absolute_values = if present.vector_select && packed_abs {
            crate::absolute::select(facts, &mut selection, crate::absolute::Kind::Packed)
        } else {
            HashMap::default()
        };
        let packed_minmax = if present.vector_icmp && minmax {
            packed_minmax::select(facts, &mut selection)
        } else {
            HashMap::default()
        };
        // Inline assembly may observe the leaves; such functions keep them.
        let extended_adds = if present.ptradd && !has_opaque_asm && extended_add {
            extended_add::select(func, &mut selection, uses, size && !func.attrs.optnone)
        } else {
            HashMap::default()
        };
        // TST changes NZCV differently from CMP for non-equality flags.
        // Inline assembly can observe those flags without declaring inputs.
        let branch_masks =
            (size || selection.trees) && !func.attrs.optnone && present.brif && compare_branch;
        if (present.compare || branch_masks)
            && !has_opaque_asm
            && selection.enabled(Cover::Aarch64MaskTest)
        {
            selection.fold_mask_tests(
                func,
                uses,
                Cover::Aarch64MaskTest,
                branch_masks,
                false,
                |ty, mask, branch| {
                    if branch {
                        mask_bit(ty, mask).is_some()
                    } else {
                        native::logical_immediate(mask as u64, if fits_w(ty) { 32 } else { 64 })
                            .is_some()
                    }
                },
            );
        }
        if present.compare && !has_opaque_asm && selection.enabled(Cover::Aarch64CompareChain) {
            compare_chain::select(func, &mut selection, uses);
        }
        // Inline assembly can observe an earlier NZCV definition without a flag input.
        if present.select && select_compare && !has_opaque_asm {
            selection.fuse_aarch64_selects(func, |data| immediate_operand(data).collect(), uses);
        }
        let shifted_tests = if present.select
            && !has_opaque_asm
            && (select_compare || selection.enabled(Cover::Aarch64MaskTest))
        {
            shifted_test::select(func, &mut selection, uses)
        } else {
            HashMap::default()
        };
        let packed_low_loads = if present.vector_splat && low {
            crate::packed_load::select(facts, &mut selection, crate::packed_load::Target::Aarch64)
        } else {
            HashMap::default()
        };
        let replicate_loads = if present.vector_splat && replicate {
            vector::select_replicate_loads(facts, &mut selection)
        } else {
            HashMap::default()
        };
        let constant_shifts = if present.vector_splat && immediate {
            vector::select_constant_operands(facts, &mut selection)
        } else {
            HashMap::default()
        };
        let widening_adds = if present.widen_low && widening_add {
            vector::select_widening_adds(facts, &mut selection)
        } else {
            HashMap::default()
        };
        if present.vector_mul && selection.enabled(Cover::Aarch64VectorMla) {
            vector::select_mla(facts, &mut selection);
        }
        if present.uadd_overflow && !has_opaque_asm && selection.enabled(Cover::Aarch64AddCarry) {
            overflow_branch::select_add_carry(facts, &mut selection);
        }
        overflow_branch::select(func, &mut selection, uses);
        let mut fused_compares = if present.compare && present.brif && compare_branch {
            backend_scope!(CompareFusion);
            selection.fuse_compares(
                func,
                |data| immediate_operand(data).collect(),
                uses,
                crate::fold::CompareSpan::Aarch64,
            )
        } else {
            HashSet::default()
        };
        if present.compare && present.brif && compare_branch && !has_opaque_asm {
            fused_compares.extend(selection.fuse_distant_compares(
                func,
                |data| immediate_operand(data).collect(),
                uses,
            ));
        }
        if (present.atomic_cas || present.compare) && present.brif && compare_branch {
            fused_compares.extend(selection.fuse_flag_branches(func, uses, true));
        }
        if selection.enabled(Cover::Aarch64ExtendedLoad) {
            selection.fold_extended_loads(func, uses, Cover::Aarch64ExtendedLoad);
        }
        for &inst in facts.calls.iter().filter(|_| !leaf_summaries.is_empty()) {
            if let InstData::Call { func: callee, .. } = func.inst_data(inst) {
                let decl = func.callee(*callee);
                if let Some((sig, preserved)) = leaf_summaries.get(&decl.name)
                    && &decl.sig == sig
                {
                    selection.preserved_call_gprs.insert(inst, *preserved);
                }
            }
        }
        Self {
            selection,
            absolute_values,
            absolute_differences,
            packed_absolute_values,
            packed_minmax,
            extended_adds,
            packed_low_loads,
            replicate_loads,
            shifted_tests,
            constant_shifts,
            widening_adds,
            fused_compares,
        }
    }
}

/// A scalar C signature that needs only named integer argument registers.
pub(super) fn scalar_register_signature(sig: &Signature) -> bool {
    sig.cc == CallConv::C
        && !sig.variadic
        && !sig.returns_twice
        && sig.params.len() <= 8
        && sig.returns.len() <= 1
        && sig.params.iter().chain(&sig.returns).all(|p| {
            p.purpose == Purpose::Normal
                && matches!(
                    p.ty,
                    Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr
                )
        })
}

/// Collect scalar ABI register affinities. The allocator still checks
/// interference and clobbers.
pub(super) fn prefer_abi_gprs(
    func: &Function,
    param_locs: &[ArgLoc],
    calls: &CallArea,
    selection: &mut crate::select::Selection,
    linux: bool,
) {
    selection.hints.rank_abi_gprs();
    let register = |loc: &ArgLoc| match *loc {
        ArgLoc::Value(Slot::Reg(register)) => Some(register),
        _ => None,
    };
    lowering::prefer_call_registers(
        func,
        selection,
        param_locs.iter().map(register),
        Loc::Reg(0),
        |sig| abi::multi_result_locs(sig).ok(),
        |selection, inst, args, sig| {
            // These calls only write the named X-register arguments before
            // branching. An indirect target already outside that set can stay in
            // its X register, even if it is part of the argument bank.
            if matches!(func.inst_data(inst), InstData::CallIndirect { .. })
                && !args.has_explicit_abi()
                && args.len() == sig.params.len()
                && scalar_register_signature(sig)
            {
                selection
                    .call_argument_gprs
                    .insert(inst, ((1u16 << args.len()) - 1) as u8);
            }
            let scratch;
            let locations = if let Some(layout) = calls.call_layouts.get(&inst) {
                &layout.locations
            } else {
                scratch =
                    abi::arg_locs_for(&arg_kinds(func, &sig.params, args), sig.params.len(), linux)
                        .0;
                &scratch
            };
            lowering::prefer_argument_registers(
                func,
                selection,
                args,
                locations.iter().map(register),
            );
        },
    );
    // Wide arithmetic works in x0-x7. An operand that waits there goes
    // through the stack, so it is better off in another register.
    if func.value_types().any(|ty| ty == Type::I128) {
        let wide = |v: Value| func.value_type(v) == Type::I128;
        let mut operands = Vec::new();
        for (_, inst) in func.layout_insts() {
            operands.clear();
            selection.for_each_operand(func, inst, |v| operands.push(v));
            if operands
                .iter()
                .chain(func.inst_results(inst))
                .any(|&v| wide(v))
            {
                for &v in &operands {
                    selection.hints.forget_gpr(v);
                }
            }
        }
    }
}

/// What the copy passes after allocation read.
#[derive(Clone, Copy)]
pub(super) struct Copies<'a> {
    pub(super) call_layouts: &'a HashMap<Inst, abi::CallLayout>,
    /// The parameters' entry locations, when arguments keep their registers.
    pub(super) param_locs: Option<&'a [ArgLoc]>,
    /// Whether a constant that is only copied is built at each copy.
    pub(super) constants: bool,
    pub(super) linux: bool,
}

/// Runs the allocator and validates the result.
pub(super) fn allocate(
    func: &Function,
    pools: &Pools,
    selection: &crate::select::Selection,
    pipeline: &crate::CodegenPipeline<'_>,
    bank: Option<crate::regalloc::AllocationTier>,
    inline_copies: bool,
    copies: Copies<'_>,
) -> Result<Allocation, String> {
    let is_call = |data: &InstData| {
        is_call(func, data) && (!inline_copies || intrinsic::inline_copy(func, data).is_none())
    };
    let returns_twice = |data: &InstData| lowering::returns_twice(func, data);
    let input = crate::regalloc::AllocationInput {
        func,
        pools,
        selection,
        is_call: &is_call,
        returns_twice: &returns_twice,
    };
    let mut alloc = if let Some(base) = bank {
        crate::regalloc::call_site::allocate(&input, base, true)
            .unwrap_or_else(|| crate::regalloc::RegisterAllocator::allocate(&base, &input))
    } else {
        pipeline.allocator.allocate(&input)
    };
    alloc.finish(&input);
    alloc.validate(&input)?;
    let call_layouts = copies.call_layouts;
    if let Some(param_locs) = copies.param_locs {
        let local = local_copies::LocalCopies {
            input: &input,
            param_locs,
            call_layouts,
            target: narrow_target(copies.linux),
        };
        local.remove(&mut alloc);
    }
    if copies.constants {
        constant_copies::build_in_place(&input, call_layouts, copies.linux, &mut alloc);
    }
    Ok(alloc)
}

/// Drops the callee-saved registers no instruction names and renames the rest
/// into as few of Darwin's pairs as they fit.
///
/// The allocator hands the registers out in pool order, so its own choice
/// fills the pairs. Later steps empty registers again: a removed local copy,
/// a constant built at its copies, and a stack address or constant folded
/// into every instruction that reads it. `unwritten` tells the values of the
/// last kind whose definition emits nothing; any other value's register counts
/// as named, read or not. A register emptied this way was still saved, and one
/// emptied between two others left a pair holding one register.
///
/// The renaming is a permutation of the pool's registers, applied to every
/// location, so it keeps the allocation's interference. Registers outside the
/// pool stay where they are: those inline assembly clobbers, the base
/// register and the far spill register are `pinned`, and a moved register
/// fills the other half of a pinned register's pair first.
pub(super) fn pack_saved_registers(
    alloc: &mut Allocation,
    pools: &Pools,
    unwritten: impl Fn(Value) -> bool,
    asm_saved: &[u8],
    asm_float_saved: &[u8],
    moves_sp: bool,
) {
    if alloc.callee_saved_used.is_empty() && alloc.float_callee_saved_used.is_empty() {
        return;
    }
    let bit = |r: u8| 1u32.checked_shl(r.into()).unwrap_or(0);
    let mask = |registers: &[u8]| registers.iter().fold(0, |mask, &r| mask | bit(r));
    // The used registers that no location has named yet. Most functions
    // name them all within a few values, and the scan stops there.
    let mut unnamed = (
        mask(&alloc.callee_saved_used),
        mask(&alloc.float_callee_saved_used),
    );
    let names = |unnamed: (u32, u32), loc| match loc {
        Loc::Reg(r) => unnamed.0 & bit(r) != 0,
        Loc::FReg(r) => unnamed.1 & bit(r) != 0,
        Loc::Stack(_) | Loc::Remat(_) => false,
    };
    let name = |unnamed: &mut (u32, u32), loc| match loc {
        Loc::Reg(r) => unnamed.0 &= !bit(r),
        Loc::FReg(r) => unnamed.1 &= !bit(r),
        Loc::Stack(_) | Loc::Remat(_) => {}
    };
    'locations: for half in &alloc.locs {
        for (index, loc) in half.iter().enumerate() {
            if unnamed == (0, 0) {
                break 'locations;
            }
            if let Some(loc) = *loc
                && names(unnamed, loc)
                && !unwritten(Value::new(index))
            {
                name(&mut unnamed, loc);
            }
        }
    }
    if unnamed != (0, 0) {
        alloc
            .edits
            .for_each_binding(|_, loc| name(&mut unnamed, loc));
        alloc.edits.for_each_transfer(|(dst, src)| {
            name(&mut unnamed, dst);
            name(&mut unnamed, src);
        });
    }
    alloc.callee_saved_used.retain(|&r| unnamed.0 & bit(r) == 0);
    alloc
        .float_callee_saved_used
        .retain(|&r| unnamed.1 & bit(r) == 0);

    let mut pinned = bit(BASE) * u32::from(moves_sp);
    pinned |= asm_saved.iter().fold(0, |mask, &r| mask | bit(r));
    let float_pinned = asm_float_saved.iter().fold(0, |mask, &r| mask | bit(r));
    let gpr_renames = fill_pairs(&mut alloc.callee_saved_used, pools.callee_saved, pinned, 19);
    let fpr_renames = fill_pairs(
        &mut alloc.float_callee_saved_used,
        pools.float_callee_saved,
        float_pinned,
        8,
    );
    if gpr_renames.is_empty() && fpr_renames.is_empty() {
        return;
    }
    let rename = |renames: &[(u8, u8)], r: u8| {
        renames
            .iter()
            .find_map(|&(a, b)| (r == a).then_some(b).or((r == b).then_some(a)))
            .unwrap_or(r)
    };
    let map = |loc| match loc {
        Loc::Reg(r) => Loc::Reg(rename(&gpr_renames, r)),
        Loc::FReg(r) => Loc::FReg(rename(&fpr_renames, r)),
        loc => loc,
    };
    for loc in alloc.locs.iter_mut().flatten().flatten() {
        *loc = map(*loc);
    }
    alloc.edits.map_locations(map);
}

/// Moves `used`, registers of `pool`, into the fewest pairs counted from
/// `first`, and gives the registers exchanged. A pair holding a `pinned`
/// register is saved anyway, so its free half is filled first. `used` is
/// left alone when it already takes the fewest pairs.
fn fill_pairs(used: &mut Vec<u8>, pool: &[u8], pinned: u32, first: u8) -> Vec<(u8, u8)> {
    let bit = |r: u8| 1u32.checked_shl(r.into()).unwrap_or(0);
    let mask = |registers: &[u8]| registers.iter().fold(0, |mask, &r| mask | bit(r));
    let partner = |r: u8| first + ((r - first) ^ 1);
    // The lower register of every pair, and the pairs that `registers` or a
    // pinned register take.
    let lower = (first..32).step_by(2).fold(0, |mask, r| mask | bit(r));
    let pairs = |registers: u32| {
        let saved = registers | pinned;
        ((saved | saved >> 1) & lower).count_ones()
    };
    let free_slots = mask(pool) & !pinned & !(bit(first) - 1);
    let free = |r: u8| free_slots & bit(r) != 0;
    let used_mask = mask(used);
    if used.is_empty() || used_mask & !free_slots != 0 {
        return Vec::new();
    }
    // Most frames are packed already: no choice takes fewer pairs than the
    // pinned ones, their free halves filled, and whole pairs for the rest.
    let beside_pinned = (((pinned & lower) << 1) | ((pinned >> 1) & lower)) & free_slots;
    let rest = (used.len() as u32).saturating_sub(beside_pinned.count_ones());
    if pairs(used_mask) <= pairs(0) + rest.div_ceil(2) {
        return Vec::new();
    }
    let mut slots: Vec<u8> = pool.iter().copied().filter(|&r| free(r)).collect();
    slots.sort_unstable_by_key(|&r| {
        let rank = if pinned & bit(partner(r)) != 0 {
            0
        } else if free(partner(r)) {
            1
        } else {
            2
        };
        (rank, r)
    });
    slots.truncate(used.len());
    if pairs(mask(&slots)) >= pairs(used_mask) {
        return Vec::new();
    }
    slots.sort_unstable();
    let renames = (used.iter().filter(|r| !slots.contains(r)))
        .copied()
        .zip(slots.iter().copied().filter(|r| !used.contains(r)))
        .collect();
    *used = slots;
    renames
}

/// Adds the registers inline assembly clobbers, and the base register of
/// a function that moves `sp`, to those the prologue saves.
///
/// With `whole_pairs`, each saved register also brings its partner. Darwin's
/// compact unwind encodings name x19/x20 to x27/x28 and d8/d9 to d14/d15 as
/// pairs only, so a frame that saves half of one would need a DWARF entry.
pub(super) fn add_saved_registers(
    alloc: &mut Allocation,
    mut asm_saved: Vec<u8>,
    asm_float_saved: Vec<u8>,
    moves_sp: bool,
    whole_pairs: bool,
) {
    if moves_sp {
        asm_saved.push(BASE);
    }
    for (used, extra, first) in [
        (&mut alloc.callee_saved_used, asm_saved, 19),
        (&mut alloc.float_callee_saved_used, asm_float_saved, 8),
    ] {
        used.extend(extra);
        if whole_pairs {
            let partners: Vec<u8> = used.iter().map(|r| first + ((r - first) ^ 1)).collect();
            used.extend(partners);
        }
        used.sort_unstable();
        used.dedup();
    }
}

/// The spill slots and the copy temporary, above the call area.
pub(super) struct SpillArea {
    pub vector_spills: HashMap<u32, u32>,
    pub copy_temp: Option<u32>,
    /// The first offset past the area.
    pub end: usize,
}

impl SpillArea {
    pub fn plan(func: &Function, alloc: &Allocation, spill_base: usize) -> Self {
        let (has_vectors, mut vector_spills) =
            sized_spills(func, alloc, |ty| ty.vector().map(|v| v.bytes()));
        let copy_temp =
            (has_vectors && !only_copied_vectors(func, alloc)).then_some(alloc.spill_slots);
        if let Some(slot) = copy_temp {
            vector_spills.insert(slot, 16);
        }
        let offset =
            spill_base + 8 * (alloc.spill_slots as usize + if copy_temp.is_some() { 2 } else { 0 });
        Self {
            vector_spills,
            copy_temp,
            end: offset,
        }
    }
}

/// Whether every wide vector is loaded into a register and only stored from it.
/// D values fit in the ordinary 64-bit parallel-copy temporary.
fn only_copied_vectors(func: &Function, alloc: &Allocation) -> bool {
    let vector = |value: Value| {
        func.value_type(value)
            .vector()
            .is_some_and(|v| v.bytes() > 8)
    };
    alloc.edits.is_empty()
        && func
            .blocks()
            .all(|block| !func.block_params(block).iter().copied().any(vector))
        && func.layout_insts().all(|(_, inst)| {
            let data = func.inst_data(inst);
            let stored = match *data {
                InstData::Store { value, .. } => Some(func.resolve(value)),
                _ => None,
            };
            let mut copied = true;
            data.for_each_operand(|value| {
                let value = func.resolve(value);
                copied &= !vector(value) || stored == Some(value);
            });
            copied
                && func.inst_results(inst).iter().all(|&result| {
                    !vector(result)
                        || (matches!(data, InstData::Load { .. })
                            && !matches!(alloc.loc(result), Some(Loc::Stack(_))))
                })
        })
}

/// A leaf that neither needs nor observes a stack frame.
/// `incoming` is the bytes of stack parameters. C leaves qualify only when
/// `optimized`, meaning Size mode or tree selection. The caller also checks
/// that no struct has a home in the frame: one that arrives or returns in
/// registers has, and one that stays in the caller's memory is only a
/// pointer here.
pub(super) fn frameless(
    func: &Function,
    has_tls_or_debug: bool,
    frame_size: usize,
    incoming: u32,
    alloc: &Allocation,
    optimized: bool,
    inline_copies: bool,
) -> bool {
    !func.attrs.frame_pointer
        && (func.sig.cc == CallConv::Fast
            || (optimized
                && !func.attrs.optnone
                && !func.attrs.naked
                && !func.attrs.interrupt
                && !func.sig.returns_twice))
        && !has_tls_or_debug
        && func.personality.is_none()
        && frame_size == 0
        && incoming == 0
        && alloc.callee_saved_used.is_empty()
        && alloc.float_callee_saved_used.is_empty()
        && !func.layout_insts().any(|(_, i)| {
            let d = func.inst_data(i);
            if inline_copies && intrinsic::inline_copy(func, d).is_some() {
                return false;
            }
            is_call(func, d)
                || matches!(d, InstData::ReturnCall { func: callee, .. }
                    if !register_tail_call(&func.callee(*callee).sig))
                || matches!(
                    d,
                    InstData::Intrinsic { .. }
                        | InstData::InlineAsm { .. }
                        | InstData::ReturnCallIndirect { .. }
                        | InstData::LandingPad { .. }
                )
        })
}

fn register_tail_call(sig: &Signature) -> bool {
    sig.cc == CallConv::Fast
        && !sig.variadic
        && !sig.returns_twice
        && sig.params.len() <= 6
        && sig.params.iter().all(|p| {
            p.purpose == Purpose::Normal
                && matches!(
                    p.ty,
                    Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr
                )
        })
}

#[cfg(test)]
mod tests {
    use super::fill_pairs;

    const POOL: &[u8] = &[19, 20, 21, 22, 23, 24, 25, 26, 27, 28];

    fn filled(used: &[u8], pool: &[u8], pinned: &[u8]) -> (Vec<u8>, Vec<(u8, u8)>) {
        let mut used = used.to_vec();
        let pinned = pinned.iter().fold(0, |mask, &r| mask | 1 << r);
        let renames = fill_pairs(&mut used, pool, pinned, 19);
        (used, renames)
    }

    #[test]
    fn registers_move_only_to_save_a_pair() {
        // A gap closes; the register that stays keeps its place.
        assert_eq!(filled(&[19, 22], POOL, &[]), (vec![19, 20], vec![(22, 20)]));
        assert_eq!(filled(&[20, 23, 26], POOL, &[]).0, [19, 20, 21]);
        // Two pairs for three or four registers are the fewest already, in
        // any two pairs.
        for used in [&[19, 20, 21][..], &[19, 20, 22], &[21, 22, 27, 28], &[23]] {
            assert_eq!(filled(used, POOL, &[]), (used.to_vec(), vec![]));
        }
    }

    #[test]
    fn the_free_half_of_a_pinned_pair_fills_first() {
        // x22 and x28 are saved whatever the allocator used.
        assert_eq!(filled(&[19], POOL, &[22]), (vec![21], vec![(19, 21)]));
        assert_eq!(
            filled(&[19, 20], POOL, &[22, 28]),
            (vec![21, 27], vec![(19, 21), (20, 27)])
        );
        // Three registers and one pinned pair take two pairs either way.
        assert_eq!(filled(&[19, 20, 21], POOL, &[22]).1, []);
        // The base register x19 leaves x20 for the first value.
        let pool: Vec<u8> = (20..=28).collect();
        assert_eq!(filled(&[21], &pool, &[19]), (vec![20], vec![(21, 20)]));
    }

    #[test]
    fn registers_outside_the_pool_are_never_taken() {
        // x21 is not the allocator's, so the pinned x22 stays alone.
        assert_eq!(filled(&[19], &[19, 20], &[22]).1, []);
        // A pool with half of a pair: that half comes after whole pairs.
        assert_eq!(
            filled(&[20, 23], &[20, 22, 23, 24], &[]),
            (vec![23, 24], vec![(20, 24)])
        );
    }
}
