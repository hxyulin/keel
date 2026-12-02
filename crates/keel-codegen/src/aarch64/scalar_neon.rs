//! Scalar Advanced SIMD with explicit low-lane transport and state effects.
use super::*;
use keel_ir::NeonIntrinsic as N;
impl FunctionCompiler<'_> {
    pub(super) fn neon_scalar(&mut self, op: N, ty: Type, args: &[Value], result: Option<Value>) {
        let scalar = ty.vector().map_or(ty, |v| v.lane_type());
        let bytes = scalar.bytes().unwrap();
        let (opcode, fixed) = super::neon_encoding::scalar(op, bytes);
        let name = super::neon::mnemonic(op);
        let immediate = op.immediate_range(ty).map(|range| {
            super::neon::shift_immediate(
                self.func,
                *args.last().unwrap(),
                bytes * 8,
                *range.start() == 0,
            )
        });
        let values = &args[..args.len() - usize::from(immediate.is_some())];
        for (i, &arg) in values.iter().enumerate() {
            let scratch = [FS0, FS1, FS2][i];
            if self.ty(arg).is_int() {
                let r = self.use_reg(arg, S0);
                self.mach("fmov", [Reg::d(scratch).into(), Reg::x(r).into()]);
            } else {
                let r = self.use_freg(arg, scratch);
                self.move_vector(scratch, r);
            }
        }
        let accumulating = matches!(
            op,
            N::Fmla
                | N::Fmls
                | N::Suqadd
                | N::Usqadd
                | N::Sqdmlal
                | N::Sqdmlsl
                | N::Ssra
                | N::Usra
                | N::Srsra
                | N::Ursra
                | N::Sli
                | N::Sri
        );
        let narrow = matches!(
            op,
            N::Sqxtn
                | N::Uqxtn
                | N::Sqxtun
                | N::Sqshrn
                | N::Uqshrn
                | N::Sqrshrn
                | N::Uqrshrn
                | N::Sqshrun
                | N::Sqrshrun
        );
        let long = matches!(op, N::Sqdmull | N::Sqdmlal | N::Sqdmlsl);
        let pair = matches!(op, N::Faddp | N::Fminp | N::Fmaxp | N::Fminnmp | N::Fmaxnmp);
        let float = scalar.is_float() || op.is_float_comparison() || op.is_conversion();
        let mut fields = vec![
            (FieldId::Rd, FS0.into()),
            (FieldId::Rn, if accumulating { FS1 } else { FS0 }.into()),
        ];
        let indexed_fma = matches!(op, N::Fmla | N::Fmls);
        if indexed_fma {
            // Lane zero holds the scalar multiplicand. The by-element scalar
            // opcode performs the exact architectural fused operation and its
            // FPCR/FPSR effects, including FMLS operand/NaN ordering.
            fields.extend([
                (FieldId::sz, u32::from(bytes == 8)),
                (FieldId::L, 0),
                (FieldId::H, 0),
                (FieldId::M, (FS2 >> 4).into()),
                (FieldId::Rm, (FS2 & 15).into()),
            ]);
        } else if values.len() - usize::from(accumulating) == 2 {
            fields.push((FieldId::Rm, if accumulating { FS2 } else { FS1 }.into()));
        }
        if let Some((_, fields_i)) = immediate {
            fields.extend(fields_i);
        } else if !fixed && op != N::Fcvtxn {
            fields.push(if float {
                (FieldId::sz, u32::from(bytes == 8))
            } else {
                (FieldId::size, bytes.trailing_zeros() - u32::from(long))
            });
        }
        let class = |n: u32| match n {
            1 => 'b',
            2 => 'h',
            4 => 's',
            8 => 'd',
            _ => unreachable!(),
        };
        let dc = class(bytes);
        let sc = class(if narrow {
            bytes * 2
        } else if long {
            bytes / 2
        } else if op == N::Fcvtxn {
            8
        } else {
            bytes
        });
        let left = if accumulating { FS1 } else { FS0 };
        let right = if accumulating { FS2 } else { FS1 };
        self.out.native(
            || keel_asm_ir::Instruction::new(opcode, fields),
            |out| {
                write!(out, "{name}\t{dc}{FS0}, ")?;
                if pair {
                    write!(out, "v{left}.{}", if bytes == 4 { "2s" } else { "2d" })?;
                } else {
                    write!(out, "{sc}{left}")?;
                }
                if values.len() - usize::from(accumulating) == 2 {
                    if indexed_fma {
                        write!(out, ", v{right}.{sc}[0]")?;
                    } else {
                        write!(out, ", {sc}{right}")?;
                    }
                }
                if let Some((imm, _)) = immediate {
                    write!(out, ", #{imm}")?;
                }
                Ok(())
            },
        );
        if ty.is_int() {
            let d = self.def_reg(result);
            self.mach("fmov", [Reg::x(d).into(), Reg::d(FS0).into()]);
            self.def_done(result, d);
        } else {
            let d = self.def_freg(result);
            self.move_vector(d, FS0);
            self.def_done(result, d);
        }
    }
}
