//! Explicit numerical operations. Ordinary floating multiply/add never enters
//! this module: fused rounding requires an explicit IR `fma`.
use super::*;
impl FunctionCompiler<'_> {
    pub(super) fn native_fma(&mut self, args: [Value; 3], result: Option<Value>) {
        let ty = self.ty(args[0]);
        // Capture every operand before publishing, including allocated aliases
        // and spilled inputs. All three scratch indices are reserved.
        for (arg, scratch) in args.into_iter().zip([FS0, FS1, FS2]) {
            let r = self.use_freg(arg, scratch);
            if r != scratch {
                self.emit(movs(ty), [asm_arg(simd(scratch, ty)), asm_arg(simd(r, ty))]);
            }
        }
        let evex = |mnemonic| Opcode::Evex(EvexOpcode::new(mnemonic));
        let wide = ty.vector().is_some_and(|shape| shape.bytes() == 64);
        let op = match ty {
            Type::F32 => op::VFMADD213SS,
            Type::F64 => op::VFMADD213SD,
            Type::Vector(s) if s.lane_type() == Type::F32 && wide => {
                evex(EvexMnemonic::Vfmadd213ps)
            }
            Type::Vector(s) if s.lane_type() == Type::F32 => op::VFMADD213PS,
            Type::Vector(_) if wide => evex(EvexMnemonic::Vfmadd213pd),
            Type::Vector(_) => op::VFMADD213PD,
            _ => unreachable!("verified FMA shape"),
        };
        self.emit(
            op,
            [
                asm_arg(simd(FS0, ty)),
                asm_arg(simd(FS1, ty)),
                asm_arg(simd(FS2, ty)),
            ],
        );
        self.def_vector_from_fs0(result, ty);
    }
}

impl FunctionCompiler<'_> {
    pub(super) fn native_f16c(&mut self, id: Intrinsic, args: &[Value], result: Option<Value>) {
        // AVX512F+VL provides the same unmasked conversion when F16C is disabled.
        let (from_half, to_half) = if self.features.f16c {
            (op::VCVTPH2PS, op::VCVTPS2PH)
        } else {
            (
                Opcode::Evex(EvexOpcode::new(EvexMnemonic::Vcvtph2ps)),
                Opcode::Evex(EvexOpcode::new(EvexMnemonic::Vcvtps2ph)),
            )
        };
        match id {
            Intrinsic::X86F16cPhToPs128 | Intrinsic::X86F16cPhToPs256 => {
                if id == Intrinsic::X86F16cPhToPs128 {
                    let r = self.use_reg(args[0], S0);
                    self.emit(Opcode::Movq, [asm_arg(xmm(FS1)), asm_arg(r64(r))]);
                } else {
                    let r = self.use_freg(args[0], FS1);
                    if r != FS1 {
                        self.emit(Opcode::Movups, [asm_arg(xmm(FS1)), asm_arg(xmm(r))]);
                    }
                }
                let ty = self.func.value_type(result.unwrap());
                let d = self.def_freg(result);
                self.emit(from_half, [asm_arg(simd(d, ty)), asm_arg(xmm(FS1))]);
                self.def_done(result, d);
            }
            Intrinsic::X86F16cPsToPh128 | Intrinsic::X86F16cPsToPh256 => {
                let r = self.use_freg(args[0], FS1);
                let mode = iconst(self.func, args[1]).expect("validated rounding");
                self.emit(
                    to_half,
                    [
                        asm_arg(xmm(FS0)),
                        asm_arg(simd(r, self.ty(args[0]))),
                        asm_arg(mode),
                    ],
                );
                if id == Intrinsic::X86F16cPsToPh128 {
                    let d = self.def_reg(result);
                    self.emit(Opcode::Movq, [asm_arg(r64(d)), asm_arg(xmm(FS0))]);
                    self.def_done(result, d);
                } else {
                    let d = self.def_freg(result);
                    if d != FS0 {
                        self.emit(Opcode::Movups, [asm_arg(xmm(d)), asm_arg(xmm(FS0))]);
                    }
                    self.def_done(result, d);
                }
            }
            _ => unreachable!("F16C operation"),
        }
    }
}

impl FunctionCompiler<'_> {
    pub(super) fn native_bmi(&mut self, id: Intrinsic, args: &[Value], result: Option<Value>) {
        let ty = self.ty(args[0]);
        for (arg, scratch) in args.iter().copied().zip([S0, S1]) {
            let r = self.use_reg(arg, scratch);
            if r != scratch {
                self.emit(
                    Opcode::Mov,
                    [asm_arg(reg(scratch, ty)), asm_arg(reg(r, ty))],
                );
            }
        }
        let name = id.info().name;
        let opcode = if name.contains("bextr") {
            Opcode::Bextr
        } else if name.contains("pdep") {
            Opcode::Pdep
        } else {
            Opcode::Pext
        };
        self.emit(
            opcode,
            [
                asm_arg(reg(S0, ty)),
                asm_arg(reg(S0, ty)),
                asm_arg(reg(S1, ty)),
            ],
        );
        let d = self.def_reg(result);
        if d != S0 {
            self.emit(Opcode::Mov, [asm_arg(reg(d, ty)), asm_arg(reg(S0, ty))]);
        }
        self.def_done(result, d);
    }
}

impl FunctionCompiler<'_> {
    pub(super) fn native_raw_fp_convert(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let from = self.ty(args[0]);
        let to = self.func.value_type(result.unwrap());
        let legacy = id.x86_legacy_raw_fp_opcode();
        let opcode = legacy.or_else(|| id.x86_raw_fp_opcode()).unwrap();
        if from.is_int() || legacy.is_some() && !to.is_int() {
            let source = if from.is_int() {
                asm_arg(reg(self.use_reg(args[0], S0), from))
            } else {
                asm_arg(xmm(self.use_freg(args[0], FS1)))
            };
            let scratch = asm_arg(xmm(FS0));
            if legacy.is_some() {
                // Destructive SSE conversions merge into scratch.
                self.emit(Opcode::Xorps, [scratch.clone(), scratch.clone()]);
                self.emit(opcode, [scratch, source]);
            } else {
                self.emit(
                    Opcode::Vxorps,
                    [scratch.clone(), scratch.clone(), scratch.clone()],
                );
                self.emit(opcode, [scratch.clone(), scratch, source]);
            }
            self.def_vector_from_fs0(result, to);
            return;
        }

        let r = self.use_freg(args[0], FS1);
        let destination = if to.is_int() {
            let d = self.def_reg(result);
            self.emit(opcode, [asm_arg(reg(d, to)), asm_arg(xmm(r))]);
            d
        } else {
            let d = self.def_freg(result);
            if from.is_float() {
                self.emit(opcode, [asm_arg(xmm(d)), asm_arg(xmm(r)), asm_arg(xmm(r))]);
            } else {
                self.emit(opcode, [asm_arg(simd(d, to)), asm_arg(simd(r, from))]);
            }
            d
        };
        self.def_done(result, destination);
    }
}

impl FunctionCompiler<'_> {
    pub(super) fn native_fp_compare(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let ty = self.ty(args[0]);
        for (arg, scratch) in args[..2].iter().copied().zip([FS1, FS2]) {
            let r = self.use_freg(arg, scratch);
            if r != scratch {
                self.emit(movs(ty), [asm_arg(simd(scratch, ty)), asm_arg(simd(r, ty))]);
            }
        }
        self.emit(
            id.x86_fp_compare_opcode().unwrap(),
            [
                asm_arg(simd(FS0, ty)),
                asm_arg(simd(FS1, ty)),
                asm_arg(simd(FS2, ty)),
                asm_arg(iconst(self.func, args[2]).unwrap()),
            ],
        );
        let target = self.func.value_type(result.unwrap());
        if target.is_int() {
            let d = self.def_reg(result);
            self.emit(
                if target == Type::I32 {
                    Opcode::Movd
                } else {
                    Opcode::Movq
                },
                [asm_arg(reg(d, target)), asm_arg(xmm(FS0))],
            );
            self.def_done(result, d);
        } else {
            self.def_vector_from_fs0(result, target);
        }
    }
}

impl FunctionCompiler<'_> {
    pub(super) fn native_pure_bits(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let ty = self.ty(args[0]);
        let opcode = id
            .x86_pure_bits_opcode()
            .or_else(|| id.x86_legacy_sign_mask_opcode())
            .or_else(|| id.is_x86_legacy_ptest().then_some(op::PTEST))
            .unwrap();
        for (arg, scratch) in args.iter().copied().zip([FS1, FS2]) {
            let t = self.ty(arg);
            let r = self.use_freg(arg, scratch);
            if r != scratch {
                self.emit(movs(t), [asm_arg(simd(scratch, t)), asm_arg(simd(r, t))]);
            }
        }
        let cross_lane = matches!(opcode, op::VPERMD | op::VPERMPS);
        if cross_lane || matches!(opcode, op::VPERMILPS | op::VPERMILPD) {
            self.emit(
                opcode,
                [
                    asm_arg(simd(FS0, ty)),
                    asm_arg(simd(if cross_lane { FS2 } else { FS1 }, ty)),
                    asm_arg(simd(if cross_lane { FS1 } else { FS2 }, ty)),
                ],
            );
            self.def_vector_from_fs0(result, ty);
        } else if matches!(
            opcode,
            op::VMOVMSKPS
                | op::VMOVMSKPD
                | op::VPMOVMSKB
                | Opcode::Movmskps
                | Opcode::Movmskpd
                | Opcode::Pmovmskb
        ) {
            let d = self.def_reg(result);
            self.emit(opcode, [asm_arg(r32(d)), asm_arg(simd(FS1, ty))]);
            self.def_done(result, d);
        } else {
            self.emit(opcode, [asm_arg(simd(FS1, ty)), asm_arg(simd(FS2, ty))]);
            // Capture both flags before any ALU instruction changes them.
            self.emit(Opcode::Setcc(2), [asm_arg(r8(S0))]);
            self.emit(Opcode::Setcc(4), [asm_arg(r8(S1))]);
            self.emit(Opcode::Movzx, [asm_arg(r32(S0)), asm_arg(r8(S0))]);
            self.emit(Opcode::Movzx, [asm_arg(r32(S1)), asm_arg(r8(S1))]);
            self.emit(Opcode::Shl, [asm_arg(r32(S1)), asm_arg(6)]);
            self.emit(Opcode::Or, [asm_arg(r32(S0)), asm_arg(r32(S1))]);
            let d = self.def_reg(result);
            if d != S0 {
                self.emit(Opcode::Mov, [asm_arg(r32(d)), asm_arg(r32(S0))]);
            }
            self.def_done(result, d);
        }
    }
}

impl FunctionCompiler<'_> {
    pub(super) fn emit_fp_compare_flags(&mut self, opcode: Opcode, result: Option<Value>) {
        self.emit(opcode, [asm_arg(xmm(FS1)), asm_arg(xmm(FS2))]);
        // Snapshot carry, parity and zero before packing changes the flags.
        for (cc, r) in [(2, S0), (10, S1), (4, S2)] {
            self.emit(Opcode::Setcc(cc), [asm_arg(r8(r))]);
        }
        for r in [S0, S1, S2] {
            self.emit(Opcode::Movzx, [asm_arg(r32(r)), asm_arg(r8(r))]);
        }
        self.emit(Opcode::Shl, [asm_arg(r32(S1)), asm_arg(2)]);
        self.emit(Opcode::Shl, [asm_arg(r32(S2)), asm_arg(6)]);
        self.emit(Opcode::Or, [asm_arg(r32(S0)), asm_arg(r32(S1))]);
        self.emit(Opcode::Or, [asm_arg(r32(S0)), asm_arg(r32(S2))]);
        let d = self.def_reg(result);
        if d != S0 {
            self.emit(Opcode::Mov, [asm_arg(r32(d)), asm_arg(r32(S0))]);
        }
        self.def_done(result, d);
    }

    pub(super) fn native_fp_misc(&mut self, id: Intrinsic, args: &[Value], result: Option<Value>) {
        let ty = self.ty(args[0]);
        let opcode = id
            .x86_fp_misc_opcode()
            .or_else(|| id.x86_fp_horizontal_dot_opcode())
            .unwrap();
        for (arg, scratch) in args
            .iter()
            .copied()
            .filter(|&v| !self.ty(v).is_int())
            .zip([FS1, FS2])
            .collect::<Vec<_>>()
        {
            let r = self.use_freg(arg, scratch);
            if r != scratch {
                self.emit(movs(ty), [asm_arg(simd(scratch, ty)), asm_arg(simd(r, ty))]);
            }
        }
        if matches!(
            opcode,
            op::VCOMISS | Opcode::Vucomiss | op::VCOMISD | Opcode::Vucomisd
        ) {
            self.emit_fp_compare_flags(opcode, result);
            return;
        }
        let mut operands = vec![asm_arg(simd(FS0, ty))];
        if args.len() == 2 && !id.has_x86_round_control() || id.has_x86_dot_control() {
            operands.extend([asm_arg(simd(FS1, ty)), asm_arg(simd(FS2, ty))]);
        } else {
            if ty.is_float() {
                operands.push(asm_arg(xmm(FS1)));
            }
            operands.push(asm_arg(simd(FS1, ty)));
        }
        if id.has_x86_dot_control() {
            operands.push(asm_arg(iconst(self.func, args[2]).unwrap()));
        }
        if id.has_x86_round_control() {
            operands.push(asm_arg(iconst(self.func, args[1]).unwrap()));
        }
        match operands.len() {
            2 => self.emit(opcode, <[AsmOperand; 2]>::try_from(operands).unwrap()),
            3 => self.emit(opcode, <[AsmOperand; 3]>::try_from(operands).unwrap()),
            4 => self.emit(opcode, <[AsmOperand; 4]>::try_from(operands).unwrap()),
            _ => unreachable!(),
        }
        self.def_vector_from_fs0(result, ty);
    }
}

impl FunctionCompiler<'_> {
    pub(super) fn native_legacy_fp_misc(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let ty = self.ty(args[0]);
        let compare = id.is_x86_legacy_fp_compare();
        let opcode = id
            .x86_legacy_fp_misc_opcode()
            .or_else(|| id.x86_legacy_fp_compare_opcode())
            .or_else(|| id.x86_legacy_fp_v2_opcode())
            .unwrap();
        for (arg, scratch) in args
            .iter()
            .copied()
            .take(if compare {
                2
            } else {
                id.x86_legacy_fp_v2_control().map_or(args.len(), |c| c.0)
            })
            .zip([FS1, FS2])
        {
            let r = self.use_freg(arg, scratch);
            if r != scratch {
                self.emit(movs(ty), [asm_arg(xmm(scratch)), asm_arg(xmm(r))]);
            }
        }
        if matches!(
            opcode,
            Opcode::Comiss | Opcode::Ucomiss | Opcode::Comisd | Opcode::Ucomisd
        ) {
            self.emit_fp_compare_flags(opcode, result);
            return;
        }
        // All legacy two-address operations consume only scratch copies, even
        // when source and result allocation or the two SSA inputs alias.
        self.emit(movs(ty), [asm_arg(xmm(FS0)), asm_arg(xmm(FS1))]);
        if let Some((index, _)) = id.x86_legacy_fp_v2_control() {
            self.emit(
                opcode,
                [
                    asm_arg(xmm(FS0)),
                    asm_arg(xmm(if index == 1 { FS1 } else { FS2 })),
                    asm_arg(iconst(self.func, args[index]).unwrap()),
                ],
            );
        } else if compare {
            self.emit(
                opcode,
                [
                    asm_arg(xmm(FS0)),
                    asm_arg(xmm(FS2)),
                    asm_arg(iconst(self.func, args[2]).unwrap()),
                ],
            );
        } else {
            self.emit(
                opcode,
                [
                    asm_arg(xmm(FS0)),
                    asm_arg(xmm(if args.len() == 2 { FS2 } else { FS1 })),
                ],
            );
        }
        let target = self.func.value_type(result.unwrap());
        if target.is_int() {
            let d = self.def_reg(result);
            self.emit(
                if target == Type::I32 {
                    Opcode::Movd
                } else {
                    Opcode::Movq
                },
                [asm_arg(reg(d, target)), asm_arg(xmm(FS0))],
            );
            self.def_done(result, d);
        } else {
            let d = self.def_freg(result);
            if d != FS0 {
                self.emit(movs(target), [asm_arg(xmm(d)), asm_arg(xmm(FS0))]);
            }
            self.def_done(result, d);
        }
    }
}

impl FunctionCompiler<'_> {
    pub(super) fn native_crc32(&mut self, args: &[Value], result: Option<Value>) {
        let ty = self.ty(args[1]);
        let seed = self.use_reg(args[0], S0);
        if seed != S0 {
            self.emit(Opcode::Mov, [asm_arg(r32(S0)), asm_arg(r32(seed))]);
        } else {
            self.emit(Opcode::Mov, [asm_arg(r32(S0)), asm_arg(r32(S0))]);
        }
        let source = self.use_reg(args[1], S1);
        if source != S1 {
            self.emit(
                Opcode::Mov,
                [asm_arg(reg(S1, ty)), asm_arg(reg(source, ty))],
            );
        }
        self.emit(
            op::CRC32,
            [
                asm_arg(reg(
                    S0,
                    if ty == Type::I64 {
                        Type::I64
                    } else {
                        Type::I32
                    },
                )),
                asm_arg(reg(S1, ty)),
            ],
        );
        let d = self.def_reg(result);
        if d != S0 {
            self.emit(Opcode::Mov, [asm_arg(r32(d)), asm_arg(r32(S0))]);
        }
        self.def_done(result, d);
    }
}

impl FunctionCompiler<'_> {
    // SSE2 handles one or four lanes. Widen by interleaving zero low words.
    pub(super) fn bfloat_convert(&mut self, a: u8, d: u8, widen: bool) {
        let (x, y, z) = (xmm(FS0), xmm(FS1), xmm(FS2));
        if widen {
            self.emit(Opcode::Xorps, [asm_arg(y), asm_arg(y)]);
            self.emit(Opcode::Punpcklwd, [asm_arg(y), asm_arg(xmm(a))]);
        } else {
            if a != FS0 {
                self.emit(Opcode::Movaps, [asm_arg(x), asm_arg(xmm(a))]);
            }
            // Quiet NaNs and clear their discarded bits so rounding preserves sign and payload.
            self.emit(Opcode::Movaps, [asm_arg(y), asm_arg(x)]);
            self.emit(Opcode::Cmpps, [asm_arg(y), asm_arg(y), asm_arg(3i64)]);
            self.emit(Opcode::Movaps, [asm_arg(z), asm_arg(y)]);
            self.emit(Opcode::Psrld, [asm_arg(y), asm_arg(16i64)]);
            self.emit(Opcode::Andnps, [asm_arg(y), asm_arg(x)]);
            self.emit(Opcode::Psrld, [asm_arg(z), asm_arg(31i64)]);
            self.emit(Opcode::Pslld, [asm_arg(z), asm_arg(22i64)]);
            self.emit(Opcode::Orps, [asm_arg(y), asm_arg(z)]);
            // Add 0x7fff + bit 16 for round-to-nearest, ties-to-even.
            self.emit(Opcode::Movaps, [asm_arg(x), asm_arg(y)]);
            self.emit(Opcode::Pslld, [asm_arg(x), asm_arg(15i64)]);
            self.emit(Opcode::Psrld, [asm_arg(x), asm_arg(31i64)]);
            self.emit(Opcode::Pcmpeqd, [asm_arg(z), asm_arg(z)]);
            self.emit(Opcode::Psrld, [asm_arg(z), asm_arg(17i64)]);
            self.emit(Opcode::Paddd, [asm_arg(y), asm_arg(z)]);
            self.emit(Opcode::Paddd, [asm_arg(y), asm_arg(x)]);
            self.emit(Opcode::Psrad, [asm_arg(y), asm_arg(16i64)]);
            self.emit(Opcode::Packssdw, [asm_arg(y), asm_arg(y)]);
        }
        if d != FS1 {
            self.emit(Opcode::Movaps, [asm_arg(xmm(d)), asm_arg(y)]);
        }
    }
}

impl FunctionCompiler<'_> {
    pub(super) fn bfloat_narrow_avx2(&mut self, a: u8, d: u8) {
        let [src, x, y, z] = [a, FS0, FS1, FS2].map(|r| simd_width(r, 256));
        self.emit(
            op::VCMPPS,
            [asm_arg(y), asm_arg(src), asm_arg(src), asm_arg(3i64)],
        );
        self.emit(op::VPSRLD, [asm_arg(z), asm_arg(y), asm_arg(16i64)]);
        self.emit(op::VPANDN, [asm_arg(x), asm_arg(z), asm_arg(src)]);
        self.emit(op::VPSRLD, [asm_arg(y), asm_arg(y), asm_arg(31i64)]);
        self.emit(op::VPSLLD, [asm_arg(y), asm_arg(y), asm_arg(22i64)]);
        self.emit(op::VPOR, [asm_arg(x), asm_arg(x), asm_arg(y)]);
        self.emit(op::VPSLLD, [asm_arg(y), asm_arg(x), asm_arg(15i64)]);
        self.emit(op::VPSRLD, [asm_arg(y), asm_arg(y), asm_arg(31i64)]);
        self.emit(op::VPCMPEQD, [asm_arg(z), asm_arg(z), asm_arg(z)]);
        self.emit(op::VPSRLD, [asm_arg(z), asm_arg(z), asm_arg(17i64)]);
        self.emit(op::VPADDD, [asm_arg(x), asm_arg(x), asm_arg(z)]);
        self.emit(op::VPADDD, [asm_arg(x), asm_arg(x), asm_arg(y)]);
        self.emit(op::VPSRAD, [asm_arg(x), asm_arg(x), asm_arg(16i64)]);
        // PACKSSDW operates separately in each 128-bit half. Gather qwords 0 and 2.
        self.emit(op::VPACKSSDW, [asm_arg(x), asm_arg(x), asm_arg(x)]);
        self.emit(
            op::VPERMQ,
            [asm_arg(simd_width(d, 256)), asm_arg(x), asm_arg(0xd8i64)],
        );
    }
}
