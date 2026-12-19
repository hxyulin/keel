//! Explicit architectural SIMD intrinsics. Never fused, floated or scalarized.
use super::neon_encoding::vector as vector_opcode;
use super::*;
use keel_ir::NeonIntrinsic as N;

impl FunctionCompiler<'_> {
    pub(super) fn neon(&mut self, op: N, ty: Type, args: &[Value], result: Option<Value>) {
        if op.is_ml() {
            self.neon_ml(op, args, result);
            return;
        }
        if op.is_integer_misc() {
            self.neon_integer_misc(op, ty, args, result);
            return;
        }
        if op.is_status() {
            let fpsr = matches!(op, N::ReadFpsr | N::SwapFpsr);
            let name = if fpsr { "fpsr" } else { "fpcr" };
            if let Some(&arg) = args.first() {
                let source = self.use_reg(arg, S1);
                self.move_gp(S1, source, true);
            }
            let d = self.def_reg(result);
            let fields = [
                (FieldId::CRm, 4),
                (FieldId::CRn, 4),
                (FieldId::o0, 1),
                (FieldId::op1, 3),
                (FieldId::op2, u32::from(fpsr)),
                (FieldId::Rt, d.into()),
            ];
            self.native(Opcode::MRS_RS_systemmove, fields, |out| {
                write!(out, "mrs\tx{d}, {name}")
            });
            if !args.is_empty() {
                let mut fields = fields;
                fields[5] = (FieldId::Rt, S1.into());
                self.native(Opcode::MSR_SR_systemmove, fields, |out| {
                    write!(out, "msr\t{name}, x{S1}")
                });
            }
            self.def_done(result, d);
            return;
        }
        if self.neon_float_zero(op, ty, args, result) {
            return;
        }
        let scalar_ty = ty.vector().map_or(ty, |v| v.lane_type());
        if op.accepts_scalar(scalar_ty) && (!ty.is_vector() || ty.vector().unwrap().lanes() == 1) {
            self.neon_scalar(op, ty, args, result);
            return;
        }
        if op.is_table() {
            self.neon_table(op, args, result);
            return;
        }
        if op.is_conversion() {
            self.neon_convert(op, ty, args, result);
            return;
        }
        if op.is_reduction() {
            self.neon_reduce(op, ty, args, result);
            return;
        }
        if op.immediate_range(ty).is_some() {
            self.neon_immediate(op, ty, args, result);
            return;
        }
        if op.changes_width() {
            self.neon_width(op, ty, args, result);
            return;
        }
        let shape = ty.vector().unwrap();
        let arrangement = full_arrangement(ty);
        let float = shape.lane_type().is_float() || op.is_float_comparison();
        let field = if matches!(op, N::Urecpe | N::Ursqrte) {
            (FieldId::sz, 0)
        } else if float {
            (FieldId::sz, u32::from(shape.lane_type().bytes() == Some(8)))
        } else {
            (
                FieldId::size,
                shape.lane_type().bytes().unwrap().trailing_zeros(),
            )
        };
        let half = shape.lane_type() == Type::F16;
        let opcode = if half {
            match op {
                N::Fadd => Opcode::FADD_asimdsamefp16_only,
                N::Fsub => Opcode::FSUB_asimdsamefp16_only,
                N::Fmul => Opcode::FMUL_asimdsamefp16_only,
                N::Fmla => Opcode::FMLA_asimdsamefp16_only,
                N::Fmls => Opcode::FMLS_asimdsamefp16_only,
                N::Fmax => Opcode::FMAX_asimdsamefp16_only,
                N::Fmin => Opcode::FMIN_asimdsamefp16_only,
                _ => unreachable!(),
            }
        } else {
            vector_opcode(op)
        };
        let name = mnemonic(op);
        // Explicit accumulator forms always compute in reserved FS0. Capture
        // every input first; none of these instructions may overwrite a live
        // allocated input merely because an allocator reuses the destination.
        let a = self.use_freg(args[0], FS0);
        let b = args.get(1).map(|&v| self.use_freg(v, FS1));
        let c = args.get(2).map(|&v| self.use_freg(v, FS2));
        let d = self.def_freg(result);
        let accumulating = matches!(op, N::Fmla | N::Fmls | N::Suqadd | N::Usqadd);
        let work = if accumulating {
            // A native FMA can write the final register directly unless that
            // would destroy a multiplicand before the instruction reads it.
            let work = if matches!(op, N::Fmla | N::Fmls) && b != Some(d) && c != Some(d) {
                d
            } else {
                FS0
            };
            self.move_vector(work, a);
            work
        } else {
            d
        };
        let (left, right) = if let Some(c) = c {
            (b.unwrap(), Some(c))
        } else if accumulating {
            (b.unwrap(), c)
        } else {
            (a, b)
        };
        if half {
            let right = right.unwrap();
            self.native(opcode,[(FieldId::Q,u32::from(shape.bytes()==16)),(FieldId::Rd,work.into()),(FieldId::Rn,left.into()),(FieldId::Rm,right.into())],
                |out|write!(out,"{name}\tv{work}.{arrangement}, v{left}.{arrangement}, v{right}.{arrangement}"));
        } else if let Some(right) = right {
            self.native(
                opcode,
                [
                    (FieldId::Q, u32::from(shape.bytes() == 16)),
                    field,
                    (FieldId::Rd, work.into()),
                    (FieldId::Rn, left.into()),
                    (FieldId::Rm, right.into()),
                ],
                |out| {
                    write!(
                        out,
                        "{name}\tv{work}.{arrangement}, v{left}.{arrangement}, v{right}.{arrangement}"
                    )
                },
            );
        } else {
            self.native(
                opcode,
                [
                    (FieldId::Q, u32::from(shape.bytes() == 16)),
                    field,
                    (FieldId::Rd, work.into()),
                    (FieldId::Rn, left.into()),
                ],
                |out| write!(out, "{name}\tv{work}.{arrangement}, v{left}.{arrangement}"),
            );
        }
        self.move_vector(d, work);
        self.def_done(result, d);
    }
}

/// Most AdvSIMD operations use the IR spelling without its prefix and form suffix.
pub(super) fn mnemonic(op: N) -> &'static str {
    op.name()["neon_".len()..].split('_').next().unwrap()
}

pub(super) fn shift_immediate(
    func: &Function,
    value: Value,
    width: u32,
    left: bool,
) -> (i64, [(FieldId, u32); 2]) {
    let imm = iconst(func, value).expect("verified immediate");
    let encoded = if left {
        width + imm as u32
    } else {
        width * 2 - imm as u32
    };
    (
        imm,
        [(FieldId::immh, encoded >> 3), (FieldId::immb, encoded & 7)],
    )
}

fn full_arrangement(ty: Type) -> &'static str {
    match ty.vector().unwrap() {
        keel_ir::VectorType::I8x8 => "8b",
        keel_ir::VectorType::F16x4 | keel_ir::VectorType::I16x4 => "4h",
        keel_ir::VectorType::I32x2 | keel_ir::VectorType::F32x2 => "2s",
        keel_ir::VectorType::I64x1 | keel_ir::VectorType::F64x1 => "1d",
        keel_ir::VectorType::I8x16 => "16b",
        keel_ir::VectorType::F16x8 | keel_ir::VectorType::I16x8 => "8h",
        keel_ir::VectorType::I32x4 | keel_ir::VectorType::F32x4 => "4s",
        keel_ir::VectorType::I64x2 | keel_ir::VectorType::F64x2 => "2d",
        _ => unreachable!("SIMD width validated before AArch64 lowering"),
    }
}
fn half_arrangement(ty: Type) -> &'static str {
    match ty.vector().unwrap() {
        keel_ir::VectorType::I8x8 | keel_ir::VectorType::I8x16 => "8b",
        keel_ir::VectorType::I16x4 | keel_ir::VectorType::I16x8 => "4h",
        keel_ir::VectorType::I32x2 | keel_ir::VectorType::I32x4 => "2s",
        _ => unreachable!(),
    }
}
impl FunctionCompiler<'_> {
    fn neon_width(&mut self, op: N, ty: Type, args: &[Value], result: Option<Value>) {
        let opcode = vector_opcode(op);
        let name = mnemonic(op);
        let narrowing = matches!(
            op,
            N::Sqxtn | N::Uqxtn | N::Sqxtun | N::Addhn | N::Raddhn | N::Subhn | N::Rsubhn
        );
        let wide = matches!(op, N::Saddw | N::Uaddw | N::Ssubw | N::Usubw);
        let accumulator = args.len() == 3;
        let a = self.use_freg(args[0], FS0);
        let b = args.get(1).map(|&v| self.use_freg(v, FS1));
        let c = args.get(2).map(|&v| self.use_freg(v, FS2));
        let d = self.def_freg(result);
        let work = if accumulator {
            self.move_vector(FS0, a);
            FS0
        } else {
            d
        };
        let size = ty
            .vector()
            .unwrap()
            .lane_type()
            .bytes()
            .unwrap()
            .trailing_zeros()
            - u32::from(!narrowing);
        let dest_arr = if narrowing {
            half_arrangement(ty)
        } else {
            full_arrangement(ty)
        };
        let source_ty = if accumulator {
            self.ty(args[1])
        } else {
            self.ty(args[0])
        };
        let source_arr = if narrowing || wide {
            full_arrangement(source_ty)
        } else {
            half_arrangement(source_ty)
        };
        let left = if accumulator { b.unwrap() } else { a };
        let right = if accumulator { c } else { b };
        if let Some(right) = right {
            let right_ty = if accumulator {
                self.ty(args[2])
            } else {
                self.ty(args[1])
            };
            let right_arr = if narrowing {
                full_arrangement(right_ty)
            } else {
                half_arrangement(right_ty)
            };
            self.native(
                opcode,
                [
                    (FieldId::Q, 0),
                    (FieldId::size, size),
                    (FieldId::Rd, work.into()),
                    (FieldId::Rn, left.into()),
                    (FieldId::Rm, right.into()),
                ],
                |out| {
                    write!(
                        out,
                        "{name}\tv{work}.{dest_arr}, v{left}.{source_arr}, v{right}.{right_arr}"
                    )
                },
            );
        } else {
            self.native(
                opcode,
                [
                    (FieldId::Q, 0),
                    (FieldId::size, size),
                    (FieldId::Rd, work.into()),
                    (FieldId::Rn, left.into()),
                ],
                |out| write!(out, "{name}\tv{work}.{dest_arr}, v{left}.{source_arr}"),
            );
        }
        self.move_vector(d, work);
        self.def_done(result, d);
    }
}

impl FunctionCompiler<'_> {
    fn neon_immediate(&mut self, op: N, ty: Type, args: &[Value], result: Option<Value>) {
        let opcode = vector_opcode(op);
        let name = mnemonic(op);
        let narrow = op.changes_width();
        let accumulating = matches!(
            op,
            N::Sli | N::Sri | N::Ssra | N::Usra | N::Srsra | N::Ursra
        );
        let first = self.use_freg(args[0], FS0);
        let source = if accumulating {
            self.use_freg(args[1], FS1)
        } else {
            first
        };
        let d = self.def_freg(result);
        let work = if accumulating {
            self.move_vector(FS0, first);
            FS0
        } else {
            d
        };
        let width = ty.vector().unwrap().lane_type().bytes().unwrap() * 8;
        let range = op.immediate_range(ty).expect("verified immediate range");
        let (imm, [high, low]) =
            shift_immediate(self.func, *args.last().unwrap(), width, *range.start() == 0);
        let dest_arr = if narrow {
            half_arrangement(ty)
        } else {
            full_arrangement(ty)
        };
        let source_arr = full_arrangement(self.ty(if accumulating { args[1] } else { args[0] }));
        self.native(
            opcode,
            [
                (FieldId::Q, u32::from(!narrow && ty.bytes() == Some(16))),
                high,
                low,
                (FieldId::Rd, work.into()),
                (FieldId::Rn, source.into()),
            ],
            |out| {
                write!(
                    out,
                    "{name}\tv{work}.{dest_arr}, v{source}.{source_arr}, #{imm}"
                )
            },
        );
        self.move_vector(d, work);
        self.def_done(result, d);
    }
}

impl FunctionCompiler<'_> {
    pub(super) fn neon_convert(&mut self, op: N, ty: Type, args: &[Value], result: Option<Value>) {
        if args.len() == 2 {
            self.neon_immediate(op, ty, args, result);
            return;
        }
        let source = self.use_freg(args[0], FS0);
        let d = self.def_freg(result);
        let source_arr = full_arrangement(self.ty(args[0]));
        if matches!(op, N::Fcvtl | N::Fcvtn | N::Fcvtxn | N::Fcvthl | N::Fcvthn) {
            let (opcode, name, dest_arr, source_arr, sz) = match op {
                N::Fcvtl => (Opcode::FCVTL_asimdmisc_L, "fcvtl", "2d", "2s", Some(1)),
                N::Fcvtn => (Opcode::FCVTN_asimdmisc_N, "fcvtn", "2s", "2d", Some(1)),
                N::Fcvtxn => (Opcode::FCVTXN_asimdmisc_N, "fcvtxn", "2s", "2d", None),
                N::Fcvthl => (Opcode::FCVTL_asimdmisc_L, "fcvtl", "4s", "4h", Some(0)),
                N::Fcvthn => (Opcode::FCVTN_asimdmisc_N, "fcvtn", "4h", "4s", Some(0)),
                _ => unreachable!(),
            };
            let base = [
                (FieldId::Q, 0),
                (FieldId::Rd, d.into()),
                (FieldId::Rn, source.into()),
            ];
            let text = |out: &mut crate::text::Text| {
                write!(out, "{name}\tv{d}.{dest_arr}, v{source}.{source_arr}")
            };
            if let Some(sz) = sz {
                self.native(opcode, [base[0], base[1], base[2], (FieldId::sz, sz)], text);
            } else {
                self.native(opcode, base, text);
            }
        } else {
            let opcode = vector_opcode(op);
            let name = mnemonic(op);
            let sz = u32::from(ty.vector().unwrap().lane_type().bytes() == Some(8));
            self.native(
                opcode,
                [
                    (FieldId::Q, u32::from(ty.bytes() == Some(16))),
                    (FieldId::sz, sz),
                    (FieldId::Rd, d.into()),
                    (FieldId::Rn, source.into()),
                ],
                |out| {
                    write!(
                        out,
                        "{name}\tv{d}.{}, v{source}.{}",
                        full_arrangement(ty),
                        source_arr
                    )
                },
            );
        }
        self.def_done(result, d);
    }
    pub(super) fn neon_ml(&mut self, op: N, args: &[Value], result: Option<Value>) {
        use FieldId::{H, L, M, Q, Rd, Rm, Rn, size};
        let a = self.use_freg(args[0], FS0);
        let d = self.def_freg(result);
        let name = mnemonic(op);
        if matches!(op, N::Bfcvtn | N::Bfcvtn2) {
            let high = op == N::Bfcvtn2;
            let n = if high { self.use_freg(args[1], FS1) } else { a };
            if high {
                self.move_vector(FS0, a);
            }
            let lanes = if high { 8 } else { 4 };
            self.native(
                Opcode::BFCVTN_asimdmisc_4S,
                [(Q, high.into()), (Rn, n.into()), (Rd, FS0.into())],
                |out| write!(out, "{name}\tv{FS0}.{lanes}h, v{n}.4s"),
            );
        } else {
            let n = self.use_freg(args[1], FS1);
            let m = self.use_freg(args[2], FS2);
            self.move_vector(FS0, a);
            let rd = (Rd, FS0.into());
            let rn = (Rn, n.into());
            let rm = (Rm, m.into());
            match op {
                N::SdotLane | N::UdotLane => {
                    let lane = iconst(self.func, args[3]).unwrap() as u32;
                    let code = if op == N::SdotLane {
                        Opcode::SDOT_asimdelem_D
                    } else {
                        Opcode::UDOT_asimdelem_D
                    };
                    self.native(
                        code,
                        [
                            rd,
                            rn,
                            (Rm, (m & 15).into()),
                            (M, (m >> 4).into()),
                            (Q, 1),
                            (size, 2),
                            (L, lane & 1),
                            (H, lane >> 1),
                        ],
                        |out| write!(out, "{name}\tv{FS0}.4s, v{n}.16b, v{m}.4b[{lane}]"),
                    );
                }
                N::Sdot | N::Udot => {
                    let code = if op == N::Sdot {
                        Opcode::SDOT_asimdsame2_D
                    } else {
                        Opcode::UDOT_asimdsame2_D
                    };
                    self.native(code, [rd, rn, rm, (Q, 1), (size, 2)], |out| {
                        write!(out, "{name}\tv{FS0}.4s, v{n}.16b, v{m}.16b")
                    });
                }
                N::Bfdot => self.native(Opcode::BFDOT_asimdsame2_D, [rd, rn, rm, (Q, 1)], |out| {
                    write!(out, "bfdot\tv{FS0}.4s, v{n}.8h, v{m}.8h")
                }),
                _ => {
                    let (code, arr) = match op {
                        N::Smmla => (Opcode::SMMLA_asimdsame2_G, "16b"),
                        N::Ummla => (Opcode::UMMLA_asimdsame2_G, "16b"),
                        N::Usmmla => (Opcode::USMMLA_asimdsame2_G, "16b"),
                        N::Bfmmla => (Opcode::BFMMLA_asimdsame2_E, "8h"),
                        _ => unreachable!(),
                    };
                    self.native(code, [rd, rn, rm], |out| {
                        write!(out, "{name}\tv{FS0}.4s, v{n}.{arr}, v{m}.{arr}")
                    });
                }
            }
        }
        self.move_vector(d, FS0);
        self.def_done(result, d);
    }

    fn neon_reduce(&mut self, op: N, ty: Type, args: &[Value], result: Option<Value>) {
        let source = self.use_freg(args[0], FS0);
        let source_arr = full_arrangement(self.ty(args[0]));
        if ty == Type::F16 {
            use FieldId::{Q, Rd, Rm, Rn};
            let d = self.def_freg(result);
            for n in [source, FS0] {
                self.native(
                    Opcode::FADDP_asimdsamefp16_only,
                    [(Q, 1), (Rd, FS0.into()), (Rn, n.into()), (Rm, n.into())],
                    |out| write!(out, "faddp\tv{FS0}.8h, v{n}.8h, v{n}.8h"),
                );
            }
            self.native(
                Opcode::FADDP_asisdpair_only_H,
                [(Rd, d.into()), (Rn, FS0.into())],
                |out| write!(out, "faddp\th{d}, v{FS0}.2h"),
            );
            self.def_done(result, d);
        } else if op == N::Faddv {
            use FieldId::{Q, Rd, Rm, Rn, sz};
            let d = self.def_freg(result);
            self.native(
                Opcode::FADDP_asimdsame_only,
                [
                    (Q, 1),
                    (sz, 0),
                    (Rd, FS0.into()),
                    (Rn, source.into()),
                    (Rm, source.into()),
                ],
                |out| write!(out, "faddp\tv{FS0}.4s, v{source}.4s, v{source}.4s"),
            );
            self.native(
                Opcode::FADDP_asisdpair_only_SD,
                [(sz, 0), (Rd, d.into()), (Rn, FS0.into())],
                |out| write!(out, "faddp\ts{d}, v{FS0}.2s"),
            );
            self.def_done(result, d);
        } else if ty == Type::F32 {
            let (opcode, name) = match op {
                N::Fminv => (Opcode::FMINV_asimdall_only_SD, "fminv"),
                N::Fmaxv => (Opcode::FMAXV_asimdall_only_SD, "fmaxv"),
                N::Fminnmv => (Opcode::FMINNMV_asimdall_only_SD, "fminnmv"),
                N::Fmaxnmv => (Opcode::FMAXNMV_asimdall_only_SD, "fmaxnmv"),
                _ => unreachable!(),
            };
            let d = self.def_freg(result);
            self.native(
                opcode,
                [(FieldId::Rd, d.into()), (FieldId::Rn, source.into())],
                |out| write!(out, "{name}\ts{d}, v{source}.4s"),
            );
            self.def_done(result, d);
        } else {
            let (opcode, name) = if op == N::Saddlv {
                (Opcode::SADDLV_asimdall_only, "saddlv")
            } else {
                (Opcode::UADDLV_asimdall_only, "uaddlv")
            };
            let bytes = ty.bytes().unwrap();
            let element = match bytes {
                2 => "h",
                4 => "s",
                8 => "d",
                _ => unreachable!(),
            };
            self.native(
                opcode,
                [
                    (FieldId::Q, 1),
                    (FieldId::size, bytes.trailing_zeros() - 1),
                    (FieldId::Rd, FS2.into()),
                    (FieldId::Rn, source.into()),
                ],
                |out| write!(out, "{name}\t{element}{FS2}, v{source}.{}", source_arr),
            );
            let d = self.def_reg(result);
            let (opcode, gpr) = if bytes == 8 {
                (Opcode::UMOV_asimdins_X_x, "x")
            } else {
                (Opcode::UMOV_asimdins_W_w, "w")
            };
            self.native(
                opcode,
                [
                    (FieldId::imm5, bytes),
                    (FieldId::Rn, FS2.into()),
                    (FieldId::Rd, d.into()),
                ],
                |out| write!(out, "umov\t{gpr}{d}, v{FS2}.{element}[0]"),
            );
            self.def_done(result, d);
        }
    }
}

impl FunctionCompiler<'_> {
    fn neon_table(&mut self, op: N, args: &[Value], result: Option<Value>) {
        let extension = matches!(op, N::Tbx1 | N::Tbx2 | N::Tbx3 | N::Tbx4);
        let start = usize::from(extension);
        let tables = args.len() - start - 1;
        if extension {
            let fallback = self.use_freg(args[0], FS0);
            self.move_vector(FS2, fallback);
        } else {
            self.native(
                Opcode::EOR_asimdsame_only,
                [
                    (FieldId::Q, 1),
                    (FieldId::Rd, FS2.into()),
                    (FieldId::Rn, FS2.into()),
                    (FieldId::Rm, FS2.into()),
                ],
                |out| write!(out, "eor\tv{FS2}.16b, v{FS2}.16b, v{FS2}.16b"),
            );
        }
        // Single-register TBX stages preserve every original table and index,
        // including when all are spilled or the destination aliases any input.
        // Subtraction wraps at 8 bits; indices outside each 16-byte window
        // cannot wrap into that window for the baseline maximum four tables.
        for i in 0..tables {
            let index = self.use_freg(*args.last().unwrap(), FS1);
            let index = if i == 0 {
                index
            } else {
                let offset = i * 16;
                self.mach("mov", [Reg::w(S0).into(), Arg::imm(offset as i64)]);
                self.native(
                    Opcode::DUP_asimdins_DR_r,
                    [
                        (FieldId::Q, 1),
                        (FieldId::imm5, 1),
                        (FieldId::Rd, FS0.into()),
                        (FieldId::Rn, S0.into()),
                    ],
                    |out| write!(out, "dup\tv{FS0}.16b, w{S0}"),
                );
                self.native(
                    Opcode::SUB_asimdsame_only,
                    [
                        (FieldId::Q, 1),
                        (FieldId::size, 0),
                        (FieldId::Rd, FS1.into()),
                        (FieldId::Rn, index.into()),
                        (FieldId::Rm, FS0.into()),
                    ],
                    |out| write!(out, "sub\tv{FS1}.16b, v{index}.16b, v{FS0}.16b"),
                );
                FS1
            };
            let table = self.use_freg(args[start + i], FS0);
            let (opcode, name) = if tables == 1 && !extension {
                (Opcode::TBL_asimdtbl_L1_1, "tbl")
            } else {
                (Opcode::TBX_asimdtbl_L1_1, "tbx")
            };
            let arr = full_arrangement(self.ty(*args.last().unwrap()));
            self.native(
                opcode,
                [
                    (
                        FieldId::Q,
                        u32::from(self.ty(*args.last().unwrap()).bytes() == Some(16)),
                    ),
                    (FieldId::Rd, FS2.into()),
                    (FieldId::Rn, table.into()),
                    (FieldId::Rm, index.into()),
                ],
                |out| {
                    write!(
                        out,
                        "{name}\tv{FS2}.{arr}, {{v{table}.16b}}, v{index}.{arr}"
                    )
                },
            );
        }
        let d = self.def_freg(result);
        self.move_vector(d, FS2);
        self.def_done(result, d);
    }
}
