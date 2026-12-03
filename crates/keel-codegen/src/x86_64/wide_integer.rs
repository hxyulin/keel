//! `i128` operations that need only part of their operands: values extended
//! from a register, literal shift counts and a truncated right shift.
use super::*;
use crate::cover::Cover;

/// The operands of an `i128` operation that it reads before their extension.
#[derive(Clone, Copy)]
pub(super) struct Extended {
    sources: [Option<Source>; 2],
    /// Both operands of a multiplication are sign-extended. All other
    /// extensions are zero-extensions.
    signed: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Source {
    Value(Value),
    /// A literal, sign-extended to 128 bits.
    Literal(i64),
}

/// A truncated right shift: the `i128` operand, the count and whether the
/// sign fills the high bits.
#[derive(Clone, Copy)]
pub(super) struct Extract {
    value: Value,
    count: u8,
    signed: bool,
}

#[derive(Default)]
pub(super) struct Plans {
    pub extended: HashMap<Inst, Extended>,
    pub extracts: HashMap<Inst, Extract>,
}

/// The literal count of an `i128` shift or rotation. Its low seven bits count.
pub(super) fn literal_count(func: &Function, data: &InstData) -> Option<(Value, u8)> {
    let InstData::Binary {
        op: BinaryOp::Shl | BinaryOp::Ushr | BinaryOp::Sshr | BinaryOp::Rotl | BinaryOp::Rotr,
        args,
    } = *data
    else {
        return None;
    };
    let ValueDef::Result(count, 0) = func.value_def(func.resolve(args[1])) else {
        return None;
    };
    match *func.inst_data(count) {
        InstData::Iconst { imm, .. } if func.value_type(func.resolve(args[0])) == Type::I128 => {
            Some((args[1], (imm & 127) as u8))
        }
        _ => None,
    }
}

/// The operations on the low and high halves.
pub(super) fn pair_opcodes(op: BinaryOp) -> Option<(Opcode, Opcode)> {
    Some(match op {
        BinaryOp::Iadd => (Opcode::Add, Opcode::Adc),
        BinaryOp::Isub => (Opcode::Sub, Opcode::Sbb),
        BinaryOp::And => (Opcode::And, Opcode::And),
        BinaryOp::Or => (Opcode::Or, Opcode::Or),
        BinaryOp::Xor => (Opcode::Xor, Opcode::Xor),
        _ => return None,
    })
}

pub(super) fn select(
    facts: &crate::kinds::FunctionFacts<'_>,
    selection: &mut crate::select::Selection,
) -> Plans {
    let func = facts.func;
    let mut plans = Plans::default();
    if !facts.kinds.wide_convert {
        return plans;
    }
    let uses = facts.raw_uses();
    // How many uses of each extension read its source instead.
    let mut folded = HashMap::<Value, u8>::default();
    for (_, inst) in func.layout_insts() {
        match *func.inst_data(inst) {
            InstData::Binary { op, args }
                if func.value_type(func.first_result(inst)) == Type::I128
                    && selection.is_free(inst)
                    && !selection.has_operand_override(inst) =>
            {
                let args = args.map(|v| func.resolve(v));
                let source = |v: Value, extension| {
                    let ValueDef::Result(i, 0) = func.value_def(v) else {
                        return None;
                    };
                    match *func.inst_data(i) {
                        InstData::Convert { op, arg, .. }
                            if op == extension
                                && selection.is_free(i)
                                && !selection.has_operand_override(i) =>
                        {
                            Some(Source::Value(func.resolve(arg)))
                        }
                        InstData::Iconst { imm, .. } => Some(Source::Literal(imm)),
                        _ => None,
                    }
                };
                let mut sources = args.map(|v| source(v, ConvertOp::Uext));
                let mut signed = false;
                match op {
                    BinaryOp::Imul => {
                        let nonnegative =
                            |s: &Source| !matches!(s, Source::Literal(imm) if *imm < 0);
                        sources = sources.map(|s| s.filter(nonnegative));
                        let sign = args.map(|v| source(v, ConvertOp::Sext));
                        if sources.contains(&None) && !sign.contains(&None) {
                            (sources, signed) = (sign, true);
                        }
                    }
                    BinaryOp::Iadd | BinaryOp::And | BinaryOp::Or | BinaryOp::Xor => {}
                    BinaryOp::Isub => sources[0] = None,
                    _ => continue,
                }
                if sources == [None; 2] {
                    continue;
                }
                let mut operands = Vec::new();
                for (arg, source) in args.into_iter().zip(sources) {
                    match source {
                        None => operands.push(arg),
                        Some(Source::Value(value)) => operands.push(value),
                        Some(Source::Literal(_)) => {}
                    }
                    if source.is_some() {
                        let count = folded.entry(arg).or_default();
                        *count = count.saturating_add(1);
                    }
                }
                selection.claim(Cover::X86WideExtend, inst);
                selection.set_operands(inst, operands);
                plans.extended.insert(inst, Extended { sources, signed });
            }
            InstData::Convert {
                op: ConvertOp::Trunc,
                arg,
                ..
            } => {
                let arg = func.resolve(arg);
                let ValueDef::Result(shift, 0) = func.value_def(arg) else {
                    continue;
                };
                let data = func.inst_data(shift);
                let InstData::Binary {
                    op: op @ (BinaryOp::Ushr | BinaryOp::Sshr),
                    args: [value, _],
                } = *data
                else {
                    continue;
                };
                if let Some((_, count)) = literal_count(func, data)
                    && uses[arg.index()] == 1
                    && selection.is_free(inst)
                    && selection.is_free(shift)
                {
                    let value = func.resolve(value);
                    selection.claim(Cover::X86WideExtract, inst);
                    selection.set_operands(inst, vec![value]);
                    selection.cover(shift);
                    let signed = op == BinaryOp::Sshr;
                    let extract = Extract {
                        value,
                        count,
                        signed,
                    };
                    plans.extracts.insert(inst, extract);
                }
            }
            _ => {}
        }
    }
    for (value, count) in folded {
        let ValueDef::Result(extension, 0) = func.value_def(value) else {
            unreachable!("extended value")
        };
        if count == uses[value.index()] && count != u8::MAX && selection.is_free(extension) {
            selection.cover(extension);
        }
    }
    plans
}

impl FunctionCompiler<'_> {
    /// The low half of `source` as an operand, which may be `scratch`, and
    /// the high half of its zero extension or of its literal.
    fn extended_halves(
        &mut self,
        source: Source,
        signed: bool,
        immediate: bool,
        scratch: u8,
    ) -> [AsmOperand; 2] {
        match source {
            Source::Value(value) => [
                self.extended_operand(value, signed, scratch),
                asm_arg(0i128),
            ],
            Source::Literal(imm) => {
                let high = asm_arg(imm >> 63);
                if immediate && i32::try_from(imm).is_ok() {
                    [asm_arg(imm), high]
                } else {
                    self.materialize_preserving_flags(scratch, imm as u64);
                    [asm_arg(r64(scratch)), high]
                }
            }
        }
    }

    /// The 64 low bits of `value`, extended from its type, as an operand.
    /// Only a value without a full-width home uses `scratch`.
    fn extended_operand(&mut self, value: Value, signed: bool, scratch: u8) -> AsmOperand {
        let ty = self.ty(value);
        match self.loc(value) {
            loc @ (Loc::Reg(_) | Loc::Stack(_)) if ty == Type::I64 => self.operand(loc),
            _ => {
                let source = self.use_reg(value, scratch);
                let low = r64(scratch);
                match (ty, signed) {
                    (Type::I64, _) => return asm_arg(r64(source)),
                    (Type::I32, true) => {
                        self.emit(Opcode::Movsxd, [asm_arg(low), asm_arg(r32(source))])
                    }
                    (Type::I32, false) => {
                        self.emit(Opcode::Mov, [asm_arg(r32(scratch)), asm_arg(r32(source))])
                    }
                    (_, true) => self.emit(Opcode::Movsx, [asm_arg(low), asm_arg(reg(source, ty))]),
                    (_, false) => self.emit(
                        Opcode::Movzx,
                        [asm_arg(r32(scratch)), asm_arg(reg(source, ty))],
                    ),
                }
                asm_arg(low)
            }
        }
    }

    /// `args[0] op args[1]`, where `extended` gives the operands whose high
    /// halves are known.
    pub(super) fn extended_i128(
        &mut self,
        op: BinaryOp,
        mut args: [Value; 2],
        extended: Extended,
        result: Option<Value>,
    ) {
        let Extended {
            mut sources,
            signed,
        } = extended;
        // An extended operand goes second: it has no high half to change.
        if sources[1].is_none() {
            args.swap(0, 1);
            sources.swap(0, 1);
        }
        let opcodes = pair_opcodes(op);
        let b = sources[1].expect("an extended operand");
        let [b, b1] = self.extended_halves(b, signed, opcodes.is_some(), S1);
        let a = match sources[0] {
            Some(a) => self.extended_halves(a, signed, false, S0),
            None => self.halves(args[0]),
        };
        if let Some(opcodes) = opcodes {
            self.pair_arithmetic(opcodes, a, [b, b1], result);
            return;
        }
        let [a0, a1] = a;
        let (rax, rcx, rdx) = (asm_arg(r64(S0)), asm_arg(r64(S1)), asm_arg(r64(S2)));
        if a0 != rax {
            self.emit(Opcode::Mov, [rax, a0]);
        }
        let multiply = if signed { Opcode::Imul } else { Opcode::Mul };
        self.emit(multiply, [asm_arg(&b)]);
        // Only the high half of the first operand adds a cross product.
        if sources[0].is_none() {
            if b != rcx {
                self.emit(Opcode::Mov, [asm_arg(&rcx), b]);
            }
            self.emit(Opcode::Imul, [asm_arg(&rcx), a1]);
            self.emit(Opcode::Add, [rdx, rcx]);
        }
        self.pair_out(result);
    }

    /// `a op b` by halves, where the low halves' carry feeds the high ones.
    pub(super) fn pair_arithmetic(
        &mut self,
        (lo, hi): (Opcode, Opcode),
        [a0, a1]: [AsmOperand; 2],
        [b0, b1]: [AsmOperand; 2],
        result: Option<Value>,
    ) {
        let unchanged = matches!(hi, Opcode::Or | Opcode::Xor) && b1 == asm_arg(0i128);
        // The result can overwrite the first operand in its registers.
        if let Some(value) = result
            && let (Some(Loc::Reg(d0)), Some(Loc::Reg(d1))) =
                (self.defined(value), self.defined_hi(value))
            && (asm_arg(r64(d0)), asm_arg(r64(d1))) == (a0.clone(), a1.clone())
            && b1 != a0
        {
            self.emit(lo, [a0, b0]);
            if !unchanged {
                self.emit(hi, [a1, b1]);
            }
            return;
        }
        let (rax, rdx) = (asm_arg(r64(S0)), asm_arg(r64(S2)));
        if a0 != rax {
            self.emit(Opcode::Mov, [asm_arg(&rax), a0]);
        }
        self.emit(lo, [rax, b0]);
        // `mov` keeps the carry.
        self.emit(Opcode::Mov, [asm_arg(&rdx), a1]);
        if !unchanged {
            self.emit(hi, [rdx, b1]);
        }
        self.pair_out(result);
    }

    /// The low 64 bits of an `i128` shifted right by a literal.
    pub(super) fn wide_extract(&mut self, extract: Extract, result: Option<Value>) {
        let Extract {
            value,
            count,
            signed,
        } = extract;
        let [lo, hi] = self.halves(value);
        let d = self.def_reg(result);
        if count >= 64 {
            self.emit(Opcode::Mov, [asm_arg(r64(d)), hi]);
            if count > 64 {
                let shift = if signed { Opcode::Sar } else { Opcode::Shr };
                self.emit(shift, [asm_arg(r64(d)), asm_arg(count - 64)]);
            }
        } else {
            self.emit(Opcode::Mov, [asm_arg(r64(S0)), lo]);
            if count != 0 {
                self.emit(Opcode::Mov, [asm_arg(r64(S2)), hi]);
                self.emit(
                    Opcode::Shrd,
                    [asm_arg(r64(S0)), asm_arg(r64(S2)), asm_arg(count)],
                );
            }
            self.emit(Opcode::Mov, [asm_arg(r64(d)), asm_arg(r64(S0))]);
        }
        self.def_done(result, d);
    }

    /// An `i128` shifted or rotated by a literal count below 128, into rdx:rax.
    pub(super) fn shift_i128(&mut self, op: BinaryOp, [a0, a1]: [AsmOperand; 2], count: u8) {
        let (rax, rdx) = (r64(S0), r64(S2));
        let rotate = matches!(op, BinaryOp::Rotl | BinaryOp::Rotr);
        let left = matches!(op, BinaryOp::Shl | BinaryOp::Rotl);
        let part = count % 64;
        if count >= 64 && !rotate {
            // One half of the result is the other input half, shifted.
            let (kept, source, other, shift) = match op {
                BinaryOp::Shl => (S2, a0, S0, Opcode::Shl),
                BinaryOp::Ushr => (S0, a1, S2, Opcode::Shr),
                _ => (S0, a1, S2, Opcode::Sar),
            };
            self.emit(Opcode::Mov, [asm_arg(r64(kept)), source]);
            if op == BinaryOp::Sshr {
                self.emit(Opcode::Mov, [asm_arg(r64(other)), asm_arg(r64(kept))]);
                self.emit(Opcode::Sar, [asm_arg(r64(other)), asm_arg(63i128)]);
            } else {
                self.emit(Opcode::Xor, [asm_arg(r32(other)), asm_arg(r32(other))]);
            }
            if part != 0 {
                self.emit(shift, [asm_arg(r64(kept)), asm_arg(part)]);
            }
            return;
        }
        // Rotating by 64 swaps the halves.
        let [lo, hi] = if count >= 64 { [a1, a0] } else { [a0, a1] };
        self.emit(Opcode::Mov, [asm_arg(rax), lo]);
        self.emit(Opcode::Mov, [asm_arg(rdx), hi]);
        if part == 0 {
            return;
        }
        let (joined, other, join) = if left {
            (S2, S0, Opcode::Shld)
        } else {
            (S0, S2, Opcode::Shrd)
        };
        let part = asm_arg(part);
        if rotate {
            self.emit(Opcode::Mov, [asm_arg(r64(S1)), asm_arg(r64(joined))]);
        }
        self.emit(
            join,
            [asm_arg(r64(joined)), asm_arg(r64(other)), part.clone()],
        );
        match op {
            BinaryOp::Rotl | BinaryOp::Rotr => {
                self.emit(join, [asm_arg(r64(other)), asm_arg(r64(S1)), part])
            }
            BinaryOp::Shl => self.emit(Opcode::Shl, [asm_arg(rax), part]),
            BinaryOp::Ushr => self.emit(Opcode::Shr, [asm_arg(rdx), part]),
            _ => self.emit(Opcode::Sar, [asm_arg(rdx), part]),
        }
    }
}
