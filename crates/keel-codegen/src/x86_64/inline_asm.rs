//! GNU inline assembly. Stage inputs/results and preserve GPR/SIMD homes so
//! the operand assignment is independent of allocator choices and scratch regs.
use super::*;
use keel_ir::{AsmArch, AsmClobber, AsmOperand as Constraint, InlineAsm, PhysReg};

#[derive(Clone, Copy)]
struct Home {
    offset: usize,
    bits: u16,
}

pub(super) enum Plan {
    Staged(Staged),
    DirectGoto(DirectGoto),
    DirectLoad { text: String, register: u8 },
    Direct(Direct),
}

impl Plan {
    pub fn bytes(&self) -> usize {
        match self {
            Self::Staged(plan) => plan.bytes,
            Self::DirectGoto(_) | Self::DirectLoad { .. } | Self::Direct(_) => 0,
        }
    }

    pub fn saved_regs(&self) -> &[u8] {
        match self {
            Self::Staged(plan) => &plan.saved_regs,
            Self::DirectGoto(_) | Self::DirectLoad { .. } | Self::Direct(_) => &[],
        }
    }
}

pub(super) struct Staged {
    regs: Vec<Option<PhysReg>>,
    flags: Vec<(usize, u8)>,
    initializers: Vec<(PhysReg, usize)>,
    text: String,
    /// A memory operation whose inputs can use reserved scratch registers.
    direct_memory_flag: Option<u8>,
    /// Registers overwritten by operand staging or the template, in slot order.
    saved_regs: Vec<u8>,
    bytes: usize,
    saved_simd: Vec<u8>,
    simd_home: usize,
    simd_bits: u16,
    /// Staging homes for mixed-register templates. A direct scalar template
    /// reads the original registers from the preserved homes instead.
    inputs: Option<Vec<Home>>,
    outputs: Vec<Home>,
}

pub(super) struct DirectGoto {
    switch: Inst,
    text: String,
    reloads: Vec<(u8, usize)>,
}

/// A template that reads and writes its operands where the allocator put them.
pub(super) struct Direct {
    text: String,
    /// Registers to load with an argument before the template. No destination
    /// is the register of another operand.
    initializers: Vec<(u8, usize)>,
    /// The register and condition of each flag output.
    flags: Vec<(u8, u8)>,
    /// The register that holds each output after the template.
    outputs: Vec<u8>,
}

pub(super) struct PlanOptions<'a> {
    pub unique: u64,
    pub avx512f: bool,
    pub policy: Policy,
    pub direct: Option<&'a DirectContext<'a>>,
    pub next: Option<Inst>,
}

#[derive(Clone, Copy)]
pub(super) struct Policy {
    pub compact_inputs: bool,
    pub size_preset: bool,
}

/// Final allocation facts for templates that can avoid staging.
pub(super) struct DirectContext<'a> {
    pub allocation: &'a Allocation,
    pub facts: &'a crate::kinds::FunctionFacts<'a>,
    pub selection: &'a crate::select::Selection,
    /// No value of the function uses a scratch register.
    pub scratch_unused: bool,
    /// The function also permits the size-only forms.
    pub size_forms: bool,
}

fn available(r: u8, frame: Option<u8>) -> bool {
    r < 16 && r != 4 && r != 5 && frame != Some(r)
}

pub(super) fn numeric_immediate(constraint: Constraint, value: i64) -> bool {
    match constraint {
        Constraint::Imm | Constraint::NumericImm | Constraint::RegImm => true,
        Constraint::RegSignedImm32 => i32::try_from(value).is_ok(),
        Constraint::RegShiftImm5 => (0..=31).contains(&value),
        Constraint::PortImm8 => (0..=255).contains(&value),
        _ => false,
    }
}

pub(super) fn plan(
    symbols: &crate::symbols::Symbols<'_>,
    func: &Function,
    inst: Inst,
    shape: &plan::FunctionShape,
    options: PlanOptions<'_>,
) -> Result<Plan, String> {
    let PlanOptions {
        unique,
        avx512f,
        policy,
        direct,
        next,
    } = options;
    let InstData::InlineAsm { asm, args } = func.inst_data(inst) else {
        unreachable!("inline asm planning requires an inline asm instruction");
    };
    let frame = shape.frame_register;
    for (&constraint, &arg) in asm.inputs.iter().zip(args) {
        if constraint == Constraint::Imm
            && let Some((symbol, _)) = keel_ir::symbolic_immediate(func, arg)
            && symbols
                .data_object(func.symbol_name(symbol))
                .is_some_and(|d| d.thread_local)
        {
            return Err(
                "TLS symbols require a relocation contract not supported by asm immediates".into(),
            );
        }
    }
    let n = asm.outputs.len();
    let mut early = vec![false; n];
    for &out in &asm.early_clobbers {
        if out as usize >= n || early[out as usize] {
            return Err("invalid or duplicate asm early-clobber output".into());
        }
        early[out as usize] = true;
    }
    if args.len() != asm.inputs.len() {
        return Err("asm input arity mismatch".into());
    }
    let stack_input = asm.stack_pointer_input()?;
    if let Some(i) = stack_input
        && !keel_ir::is_stack_pointer_snapshot(func, args[i])
    {
        return Err("reserved-stack asm requires an actual stack-pointer snapshot".into());
    }
    let mut ops: Vec<_> = asm
        .outputs
        .iter()
        .map(|(o, _)| *o)
        .chain(asm.inputs.iter().copied())
        .collect();
    for (op, &arg) in ops.iter_mut().skip(n).zip(args) {
        if matches!(
            *op,
            Constraint::RegImm
                | Constraint::RegSignedImm32
                | Constraint::RegShiftImm5
                | Constraint::PortImm8
        ) {
            let immediate = iconst(func, arg).is_some_and(|value| numeric_immediate(*op, value))
                || *op == Constraint::RegImm
                    && keel_ir::symbolic_immediate(func, arg).is_some_and(|(symbol, _)| {
                        !symbols
                            .data_object(func.symbol_name(symbol))
                            .is_some_and(|d| d.thread_local)
                    });
            // No code-model/range guarantee exists for symbolic e operands.
            // Preserve their value through the register alternative instead.
            *op = if immediate {
                Constraint::Imm
            } else if *op == Constraint::PortImm8 {
                Constraint::Fixed(keel_ir::PhysReg {
                    arch: AsmArch::X86,
                    float: false,
                    num: 2,
                })
            } else {
                Constraint::Reg
            };
        }
    }
    let mut taken = [[false; 32]; 2];
    for c in &asm.clobbers {
        if let AsmClobber::Reg(r) = c {
            if r.arch != AsmArch::X86
                || if r.float {
                    r.num >= if avx512f { 32 } else { 16 }
                } else {
                    !available(r.num, frame)
                }
            {
                return Err(format!("unsupported or reserved x86 asm clobber {r}"));
            }
            taken[usize::from(r.float)][r.num as usize] = true;
        }
    }
    let mut regs = vec![None; ops.len()];
    for (i, op) in ops.iter().enumerate() {
        let ty = if i < n {
            asm.outputs[i].1
        } else {
            func.value_type(func.resolve(args[i - n]))
        };
        let simd = matches!(ty, Type::F32 | Type::F64) || ty.is_vector();
        if !((ty.is_int() && ty != Type::I128) || ty == Type::Ptr || simd) {
            return Err(format!("unsupported x86 asm operand type {ty}"));
        }
        if ty.is_vector() && !matches!(ty.bytes(), Some(8 | 16 | 32 | 64)) {
            return Err("x86 asm supports only 64/128/256/512-bit vectors".into());
        }
        match *op {
            Constraint::Reg if !simd => {}
            Constraint::FloatReg if simd => {}
            Constraint::StackPointer if i >= n && ty == Type::I64 => {}
            Constraint::Flag(cc) if i < n && cc < 16 && ty.is_int() && !early[i] => {}
            Constraint::Mem | Constraint::MemWrite | Constraint::MemReadWrite
                if i >= n && ty == Type::Ptr => {}
            Constraint::Fixed(r) => {
                if r.arch != AsmArch::X86
                    || r.float != simd
                    || if r.float {
                        r.num >= if avx512f { 32 } else { 16 }
                    } else {
                        !available(r.num, frame)
                    }
                {
                    return Err(format!("unsupported or reserved x86 asm operand {r}"));
                }
                // Outputs have overlapping write lifetimes. Fixed inputs may
                // share a non-early output, but never a clobber or early output.
                if taken[usize::from(r.float)][r.num as usize]
                    && (i < n
                        || asm
                            .clobbers
                            .iter()
                            .any(|c| matches!(c, AsmClobber::Reg(clobber) if *clobber == r))
                        || (0..n).any(|out| regs[out] == Some(r) && early[out]))
                {
                    return Err(format!(
                        "asm operand {i}: register {r} overlaps another output, early-clobber or clobber"
                    ));
                }
                taken[usize::from(r.float)][r.num as usize] = true;
                regs[i] = Some(r);
            }
            Constraint::Imm | Constraint::NumericImm
                if i >= n
                    && (iconst(func, args[i - n]).is_some()
                        || (*op == Constraint::Imm
                            && keel_ir::symbolic_immediate(func, args[i - n]).is_some())) => {}
            Constraint::Tied(out)
                if i >= n
                    && (out as usize) < n
                    && !matches!(asm.outputs[out as usize].0, Constraint::Flag(_)) => {}
            _ => {
                return Err(format!(
                    "unsupported x86 asm constraint `{op}` for operand {i}"
                ));
            }
        }
    }
    for (i, op) in ops.iter().enumerate() {
        let float = *op == Constraint::FloatReg;
        if float
            || matches!(
                op,
                Constraint::Reg | Constraint::Mem | Constraint::MemWrite | Constraint::MemReadWrite
            )
        {
            let r = (0..16)
                .find(|&r| (float || available(r, frame)) && !taken[usize::from(float)][r as usize])
                .ok_or("too many x86 asm operands for the free registers")?;
            taken[usize::from(float)][r as usize] = true;
            regs[i] = Some(PhysReg {
                arch: AsmArch::X86,
                float,
                num: r,
            });
        }
    }
    for (i, op) in ops.iter().enumerate().skip(n) {
        if let Constraint::Tied(out) = *op {
            let out = out as usize;
            regs[i] = Some(regs[out].ok_or("asm tie requires a register output")?);
        }
    }
    let initializers = lowering::asm_initializers(
        func,
        args,
        &regs[n..],
        |reg, previous, current| {
            if keel_ir::asm::same_register_input(func, args[previous], args[current]) {
                Ok(())
            } else {
                Err(format!(
                    "asm inputs {previous} and {current} require conflicting or unproven values in {reg}"
                ))
            }
        },
    )?;
    if let Some((context, switch)) = direct
        .filter(|context| context.size_forms && context.scratch_unused)
        .zip(next)
        && let Some(plan) = context.plan_goto(func, inst, &ops, unique, switch)
    {
        return Ok(Plan::DirectGoto(plan));
    }
    if policy.size_preset
        && let Some(context) = direct.filter(|context| context.size_forms && context.scratch_unused)
        && symbolic_load(func, asm, args).is_some()
    {
        let index = context.allocation.edits.instruction_index(inst);
        let dest = context.allocation.operand_loc(
            index,
            regalloc::ValuePart::low(func.first_result(inst)),
            regalloc::OperandKind::Def,
        );
        let register = match dest {
            Some(Loc::Reg(register)) => register,
            _ => S0,
        };
        regs[0] = Some(PhysReg {
            arch: AsmArch::X86,
            float: false,
            num: register,
        });
        let text = substitute(func, asm, &asm.template, args, &regs, unique)?;
        return Ok(Plan::DirectLoad { text, register });
    }
    if !(policy.size_preset && direct_memory_flag(asm).is_some())
        && let Some(plan) = direct.and_then(|context| context.plan_direct(func, inst, &ops, unique))
    {
        return Ok(Plan::Direct(plan));
    }
    let text = substitute(func, asm, &asm.template, args, &regs, unique)?;
    let direct_memory_flag = if !policy.compact_inputs {
        None
    } else if policy.size_preset {
        direct_memory_flag(asm)
    } else if matches!(
        &ops[n..],
        [Constraint::Mem, Constraint::Reg | Constraint::Imm]
    ) {
        asm.x86_memory_bit_test_with_inputs(&ops[n..])
    } else {
        None
    };
    // Staging uses RAX, while operand initialization and template outputs can
    // overwrite their assigned homes. A memory/flags clobber changes no GPR.
    let mut overwritten = [[false; 32]; 2];
    for c in &asm.clobbers {
        if let AsmClobber::Reg(r) = c {
            overwritten[usize::from(r.float)][r.num as usize] = true;
        }
    }
    for &r in regs.iter().flatten() {
        overwritten[usize::from(r.float)][r.num as usize] = true;
    }
    if regs.iter().any(Option::is_some) || n != 0 {
        overwritten[0][S0 as usize] = true;
    }
    if regs.iter().flatten().any(|r| r.float) {
        overwritten[1][FS0 as usize] = true;
    }
    let saved_regs: Vec<_> = (0..16).filter(|&r| overwritten[0][r as usize]).collect();
    let saved_simd: Vec<_> = (0..32).filter(|&r| overwritten[1][r as usize]).collect();
    // High SIMD registers have no legacy/VEX transport. Preserve them through
    // their ZMM aliases so compiler-generated moves need F without VL.
    let simd_bits = if saved_simd.iter().any(|&r| r >= 16) {
        512
    } else {
        shape.simd_bits
    };
    let simd_home = saved_regs.len() * 8;
    let mut bytes = simd_home + saved_simd.len() * usize::from(simd_bits / 8);
    let mut home = |ty: Type, reg: Option<PhysReg>| {
        let bits = ty.bytes().unwrap_or(8).max(8) as u16 * 8;
        let offset = bytes;
        // Narrow explicit high-register inputs/results use a full ZMM move
        // against an allocated 64-byte home. Only the typed prefix is defined.
        bytes += if reg.is_some_and(|r| r.float && r.num >= 16) {
            64
        } else {
            usize::from(bits / 8)
        };
        Home { offset, bits }
    };
    // Scalar inputs can read the original registers from the preserved homes.
    let inputs = (!policy.compact_inputs || !saved_simd.is_empty()).then(|| {
        args.iter()
            .enumerate()
            .map(|(i, &arg)| home(func.value_type(func.resolve(arg)), regs[n + i]))
            .collect()
    });
    let outputs = asm
        .outputs
        .iter()
        .enumerate()
        .map(|(i, &(_, ty))| home(ty, regs[i]))
        .collect();
    if direct_memory_flag.is_some() || saved_regs.is_empty() && saved_simd.is_empty() && n == 0 {
        bytes = 0;
    }
    // Common output validates scoped source with the assembler's stateful
    // frontend before publication. Parsing fragments here would bypass shared
    // GNU preprocessing, numeric local labels and macros.
    Ok(Plan::Staged(Staged {
        regs,
        initializers,
        flags: asm
            .outputs
            .iter()
            .enumerate()
            .filter_map(|(i, (op, _))| match op {
                Constraint::Flag(cc) => Some((i, *cc)),
                _ => None,
            })
            .collect(),
        text,
        direct_memory_flag,
        saved_regs,
        saved_simd,
        simd_bits,
        simd_home,
        inputs,
        outputs,
        bytes,
    }))
}

/// A single move from a direct symbolic address into an unconstrained GPR.
/// The address stays in the template so its relocation semantics are retained.
pub(super) fn symbolic_load(func: &Function, asm: &InlineAsm, args: &[Value]) -> Option<Value> {
    let [arg] = args else {
        return None;
    };
    let [(Constraint::Reg, ty)] = asm.outputs.as_slice() else {
        return None;
    };
    if !asm.clobbers.is_empty() || !asm.early_clobbers.is_empty() || asm.inputs != [Constraint::Imm]
    {
        return None;
    }
    let (op, operands) = asm.template.trim().split_once(char::is_whitespace)?;
    let (address, output) = operands.split_once(',')?;
    if !matches!(
        (op, ty),
        ("movq", Type::I64 | Type::Ptr) | ("movl", Type::I32)
    ) || address.trim() != "%a1"
        || output.trim() != "%0"
    {
        return None;
    }
    keel_ir::symbolic_immediate(func, *arg).map(|_| *arg)
}

// This is the single-label restoration trampoline generated by the C
// frontend. Matching it exactly keeps other InlineAsm templates opaque.
const GOTO_LABEL: &str = ".Lkeel_asm_goto_%=_0";
const GOTO_TRAMPOLINE: &str = concat!(
    "\n\tmovl $0, %k0\n\tjmp .Lkeel_asm_goto_%=_end\n",
    ".Lkeel_asm_goto_%=_0:\n\tmovl $1, %k0\n",
    "\tjmp .Lkeel_asm_goto_%=_end\n.Lkeel_asm_goto_%=_end:\n",
);

impl DirectContext<'_> {
    /// Assigns general-purpose operands to their allocated registers. No value
    /// is live across the template in a scratch register, so those serve
    /// spilled operands, fixed operands and clobbers. `None` when the operands
    /// need any other register.
    fn plan_direct(
        &self,
        func: &Function,
        inst: Inst,
        operands: &[Constraint],
        unique: u64,
    ) -> Option<Direct> {
        let InstData::InlineAsm { asm, args } = func.inst_data(inst) else {
            unreachable!("planning an inline asm")
        };
        const SCRATCH: u16 = (1 << S0) | (1 << S1) | (1 << S2);
        let reserved = self.scratch_unused
            || self.selection.default_gpr_effect & SCRATCH == SCRATCH
                && self.selection.declared_gpr_effect(inst).is_none();
        if !reserved || !self.selection.is_free(inst) || self.selection.has_operand_override(inst) {
            return None;
        }
        let n = asm.outputs.len();
        let edit = self.allocation.edits.instruction_index(inst);
        let mut free = SCRATCH;
        let mut take = |register: u8| {
            let available = free & (1 << register) != 0;
            free &= !(1 << register);
            available
        };
        let mut regs = vec![None; operands.len()];
        for clobber in &asm.clobbers {
            if let AsmClobber::Reg(r) = clobber
                && (r.float || !take(r.num))
            {
                return None;
            }
        }
        for (i, operand) in operands.iter().enumerate() {
            if let Constraint::Fixed(r) = operand {
                // An input may share the register of an output.
                if r.float || !take(r.num) && !regs[..i].contains(&Some(r.num)) {
                    return None;
                }
                regs[i] = Some(r.num);
            }
        }
        // A result can start in a scratch register. Keep it for that result.
        let mut homes = Vec::with_capacity(n);
        for (&result, &fixed) in func.inst_results(inst).iter().zip(&regs) {
            let home = match self.allocation.operand_loc(
                edit,
                regalloc::ValuePart::low(result),
                regalloc::OperandKind::Def,
            ) {
                Some(Loc::Reg(r)) => Some(r),
                Some(Loc::FReg(_)) => return None,
                _ => None,
            };
            if let Some(r) = home
                && SCRATCH & (1 << r) != 0
                && fixed != Some(r)
                && !take(r)
            {
                return None;
            }
            homes.push(home);
        }
        let argument = |i: usize| {
            self.allocation.operand_loc(
                edit,
                regalloc::ValuePart::low(func.resolve(args[i])),
                regalloc::OperandKind::Use,
            )
        };
        // Registers whose incoming value the template reads. Tied arguments
        // are copied out of theirs first, so another copy must not write them.
        let mut read = 0u16;
        let mut copied = vec![0u16; n];
        for (i, operand) in operands.iter().enumerate().skip(n) {
            let Loc::Reg(r) = argument(i - n)? else {
                continue;
            };
            if SCRATCH & (1 << r) != 0 {
                return None;
            }
            match operand {
                Constraint::Reg
                | Constraint::Mem
                | Constraint::MemWrite
                | Constraint::MemReadWrite => {
                    regs[i] = Some(r);
                    read |= 1 << r;
                }
                Constraint::Tied(out) => copied[usize::from(*out)] |= 1 << r,
                Constraint::Fixed(_) => read |= 1 << r,
                _ => {}
            }
        }
        let mut scratch = || {
            let register = free.trailing_zeros() as u8;
            (free != 0).then(|| {
                free &= free - 1;
                register
            })
        };
        for (i, operand) in operands.iter().enumerate().skip(n) {
            match operand {
                Constraint::Reg
                | Constraint::Mem
                | Constraint::MemWrite
                | Constraint::MemReadWrite => {
                    if regs[i].is_none() {
                        regs[i] = Some(scratch()?);
                    }
                }
                Constraint::Fixed(_)
                | Constraint::Tied(_)
                | Constraint::Imm
                | Constraint::NumericImm => {}
                _ => return None,
            }
        }
        let mut flags = Vec::new();
        for (i, operand) in operands[..n].iter().enumerate() {
            let tied = operands[n..].contains(&Constraint::Tied(i as u16));
            let early = asm.early_clobbers.contains(&(i as u16));
            let others = copied
                .iter()
                .enumerate()
                .filter(|&(out, _)| out != i)
                .fold(read, |mask, (_, copied)| mask | copied);
            let home = homes[i].filter(|r| !(tied || early) || others & (1 << r) == 0);
            match operand {
                Constraint::Reg => regs[i] = Some(home.map_or_else(&mut scratch, Some)?),
                Constraint::Flag(cc) => {
                    let register = home.map_or_else(&mut scratch, Some)?;
                    regs[i] = Some(register);
                    flags.push((register, *cc));
                }
                Constraint::Fixed(_) => {}
                _ => return None,
            }
        }
        for (i, operand) in operands.iter().enumerate().skip(n) {
            if let Constraint::Tied(out) = operand {
                regs[i] = regs[usize::from(*out)];
            }
        }
        let outputs = regs[..n].iter().copied().collect::<Option<_>>()?;
        let regs: Vec<_> = regs
            .iter()
            .map(|register| {
                register.map(|num| PhysReg {
                    arch: AsmArch::X86,
                    float: false,
                    num,
                })
            })
            .collect();
        // The caller checked that inputs sharing a register agree.
        let initializers =
            lowering::asm_initializers(func, args, &regs[n..], |_, _, _| Ok(())).ok()?;
        let text = substitute(func, asm, &asm.template, args, &regs, unique).ok()?;
        Some(Direct {
            text,
            initializers: initializers
                .into_iter()
                .map(|(register, input)| (register.num, input))
                .collect(),
            flags,
            outputs,
        })
    }

    fn plan_goto(
        &self,
        func: &Function,
        inst: Inst,
        operands: &[Constraint],
        unique: u64,
        switch: Inst,
    ) -> Option<DirectGoto> {
        let InstData::InlineAsm { asm, args } = func.inst_data(inst) else {
            unreachable!("planning an asm goto")
        };
        let template = asm.template.strip_suffix(GOTO_TRAMPOLINE)?;
        if asm.outputs.as_slice() != [(Constraint::Reg, Type::I32)]
            || asm.early_clobbers.as_slice() != [0]
            || asm.clobbers.iter().any(|c| matches!(c, AsmClobber::Reg(_)))
            || !template.contains(GOTO_LABEL)
            || template.contains("%%")
            || template.contains(".Lkeel_asm_goto_%=_end")
        {
            return None;
        }
        let symbol_byte = |byte: u8| byte.is_ascii_alphanumeric() || b"_.$".contains(&byte);
        if template.match_indices(GOTO_LABEL).any(|(offset, _)| {
            let (prefix, suffix) = template.split_at(offset);
            prefix.bytes().next_back().is_some_and(symbol_byte)
                || suffix
                    .as_bytes()
                    .get(GOTO_LABEL.len())
                    .copied()
                    .is_some_and(symbol_byte)
        }) {
            return None;
        }
        let InstData::Switch { arg, dests, cases } = func.inst_data(switch) else {
            return None;
        };
        let [_, target] = dests.as_slice() else {
            return None;
        };
        let result = func.first_result(inst);
        let edits = &self.allocation.edits;
        let edit = edits.instruction_index(inst);
        if cases.as_slice() != [1]
            || result != *arg
            || self.facts.machine_uses[result.index()] != 1
            || !self.selection.is_free(inst)
            || !self.selection.is_free(switch)
            || self.selection.has_operand_override(switch)
            || !target.args.is_empty()
            || !edits.edge(switch, 1).is_empty()
            || edits.instruction_index(switch).is_some()
            || edit.is_some_and(|i| !edits.instruction(i).after.is_empty())
        {
            return None;
        }
        let mut scratch = [S0, S1, S2].into_iter();
        let mut regs = vec![None]; // The stripped template cannot read the selector.
        let mut reloads = Vec::new();
        for (i, (&operand, &arg)) in operands[1..].iter().zip(args).enumerate() {
            let register = match operand {
                Constraint::Reg
                | Constraint::Mem
                | Constraint::MemWrite
                | Constraint::MemReadWrite => {
                    let part = regalloc::ValuePart::low(func.resolve(arg));
                    let loc =
                        self.allocation
                            .operand_loc(edit, part, regalloc::OperandKind::Use)?;
                    let num = match loc {
                        Loc::Reg(reg) => reg,
                        Loc::Stack(_) | Loc::Remat(_) => {
                            let reg = scratch.next()?;
                            reloads.push((reg, i));
                            reg
                        }
                        Loc::FReg(_) => return None,
                    };
                    Some(PhysReg {
                        arch: AsmArch::X86,
                        float: false,
                        num,
                    })
                }
                Constraint::Imm | Constraint::NumericImm => None,
                _ => return None,
            };
            regs.push(register);
        }
        let target = crate::text::block_label(".L", &func.name, target.block);
        let template = template.replace(GOTO_LABEL, &format!("\"{target}\""));
        let text = substitute(func, asm, &template, args, &regs, unique).ok()?;
        Some(DirectGoto {
            switch,
            text,
            reloads,
        })
    }
}

pub(super) fn direct_memory_flag(asm: &InlineAsm) -> Option<u8> {
    asm.x86_memory_bit_test()
        .or_else(|| asm.x86_memory_subtract_test())
}

fn substitute(
    func: &Function,
    asm: &InlineAsm,
    template: &str,
    args: &[Value],
    regs: &[Option<PhysReg>],
    unique: u64,
) -> Result<String, String> {
    let n = asm.outputs.len();
    lowering::asm_template(template, regs.len(), Some(unique), |text, i, modifier| {
        if i < n && matches!(asm.outputs[i].0, Constraint::Flag(_)) {
            return Err("flag outputs cannot be referenced in an asm template".into());
        }
        if i >= n && asm.inputs[i - n] == Constraint::StackPointer {
            if !matches!(modifier, None | Some('q')) {
                return Err("reserved-stack asm supports only the 64-bit RSP view".into());
            }
            // The input value establishes a dependency, not a value to load
            // into RSP. Printing the physical register is safe only while the
            // template preserves the enclosing frame bases and restores RSP.
            text.push_str("%rsp");
            return Ok(());
        }
        if let Some(r) = regs[i] {
            if i >= n
                && matches!(
                    asm.inputs[i - n],
                    Constraint::Mem | Constraint::MemWrite | Constraint::MemReadWrite
                )
            {
                if modifier.is_some() {
                    return Err("unsupported x86 asm memory modifier".into());
                }
                write!(text, "(%{})", r64(r.num)).unwrap();
                return Ok(());
            }
            let ty = if i < n {
                asm.outputs[i].1
            } else {
                func.value_type(func.resolve(args[i - n]))
            };
            if r.float {
                let bits = match modifier {
                    None => (ty.bytes().unwrap_or(8) as u16 * 8).max(128),
                    Some('x') => 128,
                    Some('t') => 256,
                    Some('g') => 512,
                    _ => return Err("unsupported x86 asm SIMD register modifier".into()),
                };
                if bits == 256 && !matches!(ty.bytes(), Some(32 | 64)) {
                    return Err("asm YMM modifier requires a 256-bit operand".into());
                }
                if bits == 512 && ty.bytes() != Some(64) {
                    return Err("asm ZMM modifier requires a 512-bit operand".into());
                }
                write!(text, "%{}", simd_width(r.num, bits)).unwrap();
                return Ok(());
            }
            let width = match modifier {
                None => {
                    if ty == Type::Ptr {
                        64
                    } else {
                        ty.bytes().ok_or("unsized asm register")? * 8
                    }
                }
                Some('b') => 8,
                Some('w') => 16,
                Some('k') => 32,
                Some('q') => 64,
                Some('a') => match ty {
                    Type::Ptr | Type::I64 => 64,
                    Type::I32 => 32,
                    _ => {
                        return Err(
                            "x86 asm address modifier requires a 32- or 64-bit register".into()
                        );
                    }
                },
                _ => return Err("unsupported x86 asm register modifier".into()),
            };
            if modifier == Some('a') {
                text.push('(');
            }
            write!(
                text,
                "%{}",
                Register {
                    class: RegisterClass::Gpr,
                    number: r.num,
                    width: width as u16,
                    high_byte: false
                }
            )
            .unwrap();
            if modifier == Some('a') {
                text.push(')');
            }
        } else {
            if i < n
                || !matches!(
                    modifier,
                    None | Some('c' | 'a' | 'n' | 'b' | 'w' | 'k' | 'q')
                )
            {
                return Err("unsupported x86 asm immediate modifier".into());
            }
            let arg = args[i - n];
            if matches!(modifier, None | Some('b' | 'w' | 'k' | 'q')) {
                text.push('$');
            }
            if let Some(value) = iconst(func, arg) {
                // GNU negates in the host-wide integer domain, including
                // wrapping INT64_MIN back to itself.
                let value = if modifier == Some('n') {
                    value.wrapping_neg()
                } else {
                    value
                };
                write!(text, "{value}").unwrap();
            } else if let Some((symbol, addend)) = keel_ir::symbolic_immediate(func, arg) {
                if modifier == Some('n') {
                    return Err("x86 asm negation modifier requires a numeric constant".into());
                }
                text.push_str(func.symbol_name(symbol));
                if addend > 0 {
                    write!(text, "+{addend}").unwrap();
                }
                if addend < 0 {
                    write!(text, "{addend}").unwrap();
                }
                if modifier == Some('a') {
                    text.push_str("(%rip)");
                }
            } else {
                return Err("asm immediate requires a constant".into());
            }
        }
        Ok(())
    })
}

impl FunctionCompiler<'_> {
    fn stage_asm_inputs(&mut self, plan: &Staged, inputs: &[Home], args: &[Value], home: usize) {
        let mem = |this: &Self, slot: Home| sized(this.frame(home + slot.offset), slot.bits);
        let n = plan.outputs.len();
        for (i, &arg) in args.iter().enumerate() {
            let Some(reg) = plan.regs[n + i] else {
                continue;
            };
            let dst = mem(self, inputs[i]);
            if reg.float {
                // Sources are snapshotted before any asm register is initialized.
                let bits = inputs[i].bits;
                match self.loc(arg) {
                    Loc::FReg(r) => self.emit(
                        move_bits(bits),
                        [asm_arg(dst), asm_arg(simd_width(r, bits))],
                    ),
                    Loc::Stack(slot) => {
                        self.emit(
                            move_bits(bits),
                            [
                                asm_arg(simd_width(FS0, bits)),
                                asm_arg(sized(self.slot(slot), bits)),
                            ],
                        );
                        self.emit(
                            move_bits(bits),
                            [asm_arg(dst), asm_arg(simd_width(FS0, bits))],
                        );
                    }
                    _ => unreachable!("SIMD asm input has a SIMD location"),
                }
            } else {
                match self.loc(arg) {
                    Loc::Reg(r) => {
                        if let Ok(slot) = plan.saved_regs.binary_search(&r) {
                            self.emit(
                                Opcode::Mov,
                                [
                                    asm_arg(r64(S0)),
                                    asm_arg(sized(self.frame(home + 8 * slot), 64)),
                                ],
                            );
                        } else {
                            self.emit_move(Loc::Reg(S0), Loc::Reg(r));
                        }
                    }
                    src => self.emit_move(Loc::Reg(S0), src),
                }
                self.emit(Opcode::Mov, [asm_arg(dst), asm_arg(r64(S0))]);
            }
        }
        for &(r, i) in &plan.initializers {
            let src = mem(self, inputs[i]);
            if r.float {
                let bits = if r.num >= 16 { 512 } else { inputs[i].bits };
                self.emit(
                    move_bits(bits),
                    [asm_arg(simd_width(r.num, bits)), asm_arg(sized(src, bits))],
                );
            } else {
                self.emit(Opcode::Mov, [asm_arg(r64(r.num)), asm_arg(src)]);
            }
        }
    }

    pub(super) fn native_inline_asm(&mut self, inst: Inst, args: &[Value]) {
        let plan = self
            .inline_asm_plans
            .remove(&inst)
            .expect("asm checked before emission");
        let plan = match plan {
            Plan::Staged(plan) => plan,
            Plan::DirectGoto(plan) => {
                for (register, argument) in plan.reloads {
                    self.emit_move(Loc::Reg(register), self.loc(args[argument]));
                }
                self.out
                    .inline_assembly(&plan.text, self.features, &self.func.name);
                self.direct_asm_switch = Some(plan.switch);
                return;
            }
            Plan::Direct(plan) => {
                for (register, argument) in plan.initializers {
                    let source = self.loc(args[argument]);
                    if source != Loc::Reg(register) {
                        self.emit_move(Loc::Reg(register), source);
                    }
                }
                self.out
                    .inline_assembly(&plan.text, self.features, &self.func.name);
                // Neither form changes the flags that a later output reads.
                for (register, cc) in plan.flags {
                    self.emit(Opcode::Setcc(cc), [asm_arg(r8(register))]);
                    self.emit(
                        Opcode::Movzx,
                        [asm_arg(r32(register)), asm_arg(r8(register))],
                    );
                }
                for (i, register) in plan.outputs.into_iter().enumerate() {
                    if let Some(home) = self.defined(self.func.inst_results(inst)[i])
                        && home != Loc::Reg(register)
                    {
                        self.emit_move(home, Loc::Reg(register));
                    }
                }
                return;
            }
            Plan::DirectLoad { text, register } => {
                self.out
                    .inline_assembly(&text, self.features, &self.func.name);
                self.def_done(Some(self.func.first_result(inst)), register);
                return;
            }
        };
        if let Some(cc) = plan.direct_memory_flag {
            // The only assigned registers are the reserved RAX and RCX.
            // The recognized operation does not write either register.
            for &(register, argument) in &plan.initializers {
                self.emit_move(Loc::Reg(register.num), self.loc(args[argument]));
            }
            self.out
                .inline_assembly(&plan.text, self.features, &self.func.name);
            let result = self.func.first_result(inst);
            if self.defined(result).is_some() {
                let dst = self.def_reg(Some(result));
                self.emit(Opcode::Setcc(cc), [asm_arg(r8(dst))]);
                self.emit(Opcode::Movzx, [asm_arg(r32(dst)), asm_arg(r8(dst))]);
                self.def_done(Some(result), dst);
            }
            return;
        }
        if plan.bytes == 0 {
            self.out
                .inline_assembly(&plan.text, self.features, &self.func.name);
            return;
        }
        let home = self.inline_asm_home.expect("asm frame prepared");
        let mem = |this: &Self, slot: Home| sized(this.frame(home + slot.offset), slot.bits);
        for (slot, &r) in plan.saved_regs.iter().enumerate() {
            self.emit(
                Opcode::Mov,
                [
                    asm_arg(sized(self.frame(home + 8 * slot), 64)),
                    asm_arg(r64(r)),
                ],
            );
        }
        for (slot, &r) in plan.saved_simd.iter().enumerate() {
            let at = home + plan.simd_home + slot * usize::from(plan.simd_bits / 8);
            self.emit(
                move_bits(plan.simd_bits),
                [
                    asm_arg(sized(self.frame(at), plan.simd_bits)),
                    asm_arg(simd_width(r, plan.simd_bits)),
                ],
            );
        }
        if let Some(inputs) = &plan.inputs {
            self.stage_asm_inputs(&plan, inputs, args, home);
        } else {
            for &(register, argument) in &plan.initializers {
                let dst = Loc::Reg(register.num);
                let src = self.loc(args[argument]);
                if src == dst {
                    // Distinct initializers have distinct destinations.
                    continue;
                }
                if let Loc::Reg(r) = src
                    && let Ok(slot) = plan.saved_regs.binary_search(&r)
                {
                    self.emit(
                        Opcode::Mov,
                        [
                            asm_arg(r64(register.num)),
                            asm_arg(sized(self.frame(home + 8 * slot), 64)),
                        ],
                    );
                } else {
                    self.emit_move(dst, src);
                }
            }
        }
        for &(i, _) in &plan.flags {
            self.emit(
                Opcode::Mov,
                [asm_arg(mem(self, plan.outputs[i])), asm_arg(0i64)],
            );
        }
        self.out
            .inline_assembly(&plan.text, self.features, &self.func.name);
        for &(i, cc) in &plan.flags {
            self.emit(
                Opcode::Setcc(cc),
                [asm_arg(sized(self.frame(home + plan.outputs[i].offset), 8))],
            );
        }
        for (i, slot) in plan.outputs.iter().enumerate() {
            let Some(r) = plan.regs[i] else { continue };
            if r.float {
                let bits = if r.num >= 16 { 512 } else { slot.bits };
                self.emit(
                    move_bits(bits),
                    [
                        asm_arg(sized(mem(self, *slot), bits)),
                        asm_arg(simd_width(r.num, bits)),
                    ],
                );
            } else {
                self.emit(
                    Opcode::Mov,
                    [asm_arg(mem(self, *slot)), asm_arg(r64(r.num))],
                );
            }
        }
        for (slot, &r) in plan.saved_regs.iter().enumerate() {
            self.emit(
                Opcode::Mov,
                [
                    asm_arg(r64(r)),
                    asm_arg(sized(self.frame(home + 8 * slot), 64)),
                ],
            );
        }
        for (slot, &r) in plan.saved_simd.iter().enumerate() {
            let at = home + plan.simd_home + slot * usize::from(plan.simd_bits / 8);
            self.emit(
                move_bits(plan.simd_bits),
                [
                    asm_arg(simd_width(r, plan.simd_bits)),
                    asm_arg(sized(self.frame(at), plan.simd_bits)),
                ],
            );
        }
        for (i, &value) in self.func.inst_results(inst).iter().enumerate() {
            if let Some(dst) = self.defined(value) {
                if self.ty(value).is_float() || self.ty(value).is_vector() {
                    self.emit(
                        move_bits(plan.outputs[i].bits),
                        [
                            asm_arg(simd_width(FS0, plan.outputs[i].bits)),
                            asm_arg(mem(self, plan.outputs[i])),
                        ],
                    );
                    match dst {
                        Loc::FReg(r) => self.emit(
                            move_bits(plan.outputs[i].bits),
                            [
                                asm_arg(simd_width(r, plan.outputs[i].bits)),
                                asm_arg(simd_width(FS0, plan.outputs[i].bits)),
                            ],
                        ),
                        Loc::Stack(slot) => self.emit(
                            move_bits(plan.outputs[i].bits),
                            [
                                asm_arg(sized(self.slot(slot), plan.outputs[i].bits)),
                                asm_arg(simd_width(FS0, plan.outputs[i].bits)),
                            ],
                        ),
                        _ => unreachable!("SIMD asm result has a SIMD location"),
                    }
                } else {
                    self.emit(
                        Opcode::Mov,
                        [asm_arg(r64(S0)), asm_arg(mem(self, plan.outputs[i]))],
                    );
                    self.emit_move(dst, Loc::Reg(S0));
                }
            }
        }
    }
}
