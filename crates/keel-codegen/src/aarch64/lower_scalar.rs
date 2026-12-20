//! Lowering of scalar constants, addresses, arithmetic, selects,
//! conversions and compares.
use super::*;

impl FunctionCompiler<'_> {
    /// Constants, and the addresses of symbols and stack slots.
    pub(super) fn constant_inst(&mut self, inst: Inst, result: Option<Value>) {
        crate::lowering::lower_constant!(self, inst, result, materialize_int, {
            InstData::F80const { .. } => unreachable!("f80 rejected before lowering"),
            InstData::Fconst { ty, bits } => {
                let d = self.def_freg(result);
                let fd = freg(d, ty);
                let value = match ty {
                    Type::F32 => Some(f64::from(f32::from_bits(bits as u32))),
                    Type::F64 => Some(f64::from_bits(bits)),
                    _ => None,
                };
                if bits == 0 {
                    self.zero_vector(d);
                } else if let Some(value) = value
                    && let Some(imm8) = fmov_imm8(value)
                {
                    self.native(
                        if ty == Type::F32 {
                            Opcode::FMOV_S_floatimm
                        } else {
                            Opcode::FMOV_D_floatimm
                        },
                        [(FieldId::Rd, d.into()), (FieldId::imm8, imm8)],
                        |out| write!(out, "fmov\t{fd}, #{value:?}"),
                    );
                } else {
                    let is64 = ty == Type::F64;
                    self.materialize(S0, bits, is64);
                    let src = if is64 { Reg::x(S0) } else { Reg::w(S0) };
                    self.mach("fmov", [(fd).into(), (src).into()]);
                }
                self.def_done(result, d);
            },
        });
    }

    fn stack_address(&mut self, d: u8, slot: keel_ir::StackSlot) {
        let offset = self.stack_slot_offsets[slot.index()];
        // `add` takes a 12-bit immediate, optionally shifted by 12.
        self.mach(
            "add",
            [
                (Reg::x(d)).into(),
                (self.base).into(),
                Arg::imm(offset & 0xfff),
            ],
        );
        if offset >> 12 != 0 {
            self.mach(
                "add",
                [
                    (Reg::x(d)).into(),
                    (Reg::x(d)).into(),
                    Arg::imm(offset >> 12),
                    Arg::shift("lsl", 12),
                ],
            );
        }
    }

    fn materialize_int(&mut self, d: u8, imm: i64, ty: Type) {
        // Zero-extended, which `zero_extended_narrow` relies on.
        let bits = extended_constant(ty, imm, false) as u64;
        self.materialize(d, bits, !fits_w(ty));
    }

    pub(super) fn materialize_symbol(&mut self, d: u8, symbol: keel_ir::Symbol) {
        let name = self.func.symbol_name(symbol);
        let thread_local = self
            .symbols
            .data_object(name)
            .is_some_and(|d| d.thread_local);
        if thread_local && self.linux {
            self.linux_tls_address(d, name);
        } else if thread_local {
            // The symbol is the variable's descriptor; calling its
            // getter with the descriptor in x0 returns the address
            // in x0. The getter preserves every register but x0,
            // x16, x17 and x30, none of which hold values.
            self.out.symbolic(Symbolic::PageAddress {
                register: 0,
                kind: PageKind::ThreadLocal,
                target: self.symbol(name),
            });
            self.out.symbolic(Symbolic::PageOffset {
                register: 0,
                base: 0,
                load: true,
                kind: PageKind::ThreadLocal,
                target: self.symbol(name),
            });
            self.mach(
                "ldr",
                [(Reg::x(S0)).into(), Address::base(Reg::x(0)).into()],
            );
            self.mach("blr", [(Reg::x(S0)).into()]);
            self.mach("mov", [(Reg::x(d)).into(), (Reg::x(0)).into()]);
        } else if self.symbols.defines(name) && !self.symbols.exports_weak_odr(name) {
            // dyld may coalesce an exported weak_odr definition with
            // another image's, so code reads its address from the
            // GOT, as an import's.
            self.out.symbolic(Symbolic::PageAddress {
                register: d,
                kind: PageKind::Direct,
                target: self.symbol(name),
            });
            self.out.symbolic(Symbolic::PageOffset {
                register: d,
                base: d,
                load: false,
                kind: PageKind::Direct,
                target: self.symbol(name),
            });
        } else {
            self.out.symbolic(Symbolic::PageAddress {
                register: d,
                kind: PageKind::Got,
                target: self.symbol(name),
            });
            self.out.symbolic(Symbolic::PageOffset {
                register: d,
                base: d,
                load: true,
                kind: PageKind::Got,
                target: self.symbol(name),
            });
        }
    }

    /// Scalar arithmetic, selects, conversions and compares.
    pub(super) fn scalar_inst(&mut self, inst: Inst, result: Option<Value>) {
        crate::lowering::lower_scalar!(self, inst, result, {
            InstData::Fma { args } if self.ty(args[0]).is_vector() => {
                self.neon(
                    keel_ir::NeonIntrinsic::Fmla,
                    self.ty(args[0]),
                    &[args[2], args[0], args[1]],
                    result,
                );
            },
            InstData::Fma { args } => {
                let ty = self.ty(args[0]);
                let d = self.def_freg(result);
                let a = self.use_freg(args[0], FS0);
                let b = self.use_freg(args[1], FS1);
                let c = self.use_freg(args[2], FS2);
                let [fa, fb, fc, fd] = [a, b, c, d].map(|r| freg(r, ty));
                self.mach(
                    "fmadd",
                    [(fd).into(), (fa).into(), (fb).into(), (fc).into()],
                );
                self.def_done(result, d);
            },
            InstData::Select { args } if self.ty(args[1]).is_vector() => {
                let d = self.def_freg(result);
                self.test_value(args[0]);
                let a = self.use_freg(args[1], FS1);
                let b = self.use_freg(args[2], FS2);
                let skip = self.inst_label(inst, "vselect");
                self.move_vector(FS0, b);
                self.conditional("eq", Name::Text(&skip));
                self.move_vector(FS0, a);
                self.out.label(skip);
                self.move_vector(d, FS0);
                self.def_done(result, d);
            },
            InstData::Select { args } if self.ty(args[1]).is_float() => {
                let ty = self.ty(args[1]);
                let d = self.def_freg(result);
                let cc = self.select_test(inst, args[0]);
                let a = self.use_freg(args[1], FS1);
                let b = self.use_freg(args[2], FS2);
                // FCSEL S transports the low halfword without FP16 arithmetic.
                let ty = if ty.bytes() == Some(2) { Type::F32 } else { ty };
                let (a, b, fd) = (freg(a, ty), freg(b, ty), freg(d, ty));
                self.mach(
                    "fcsel",
                    [(fd).into(), (a).into(), (b).into(), Arg::from(cc)],
                );
                self.def_done(result, d);
            },
            InstData::Select { args } => {
                let d = self.def_reg(result);
                let ty = self.ty(args[1]);
                let cc = self.select_test(inst, args[0]);
                if let Some(select) = constant_select(self.func, self.func.inst_data(inst)) {
                    let rd = reg(d, ty);
                    let zero: Arg = if fits_w(ty) { Reg::WZR } else { Reg::XZR }.into();
                    let cc = if select.inverted { invert_cond(cc) } else { cc };
                    match select.kept {
                        Some(kept) => {
                            let kept = reg(self.use_reg(kept, S1), ty);
                            self.mach(select.op, [rd.into(), kept.into(), zero, cc.into()]);
                        }
                        None if select.op == "csinc" => {
                            self.mach("cset", [rd.into(), invert_cond(cc).into()]);
                        }
                        None => self.mach(select.op, [rd.into(), zero, zero, cc.into()]),
                    }
                    self.def_done(result, d);
                    return;
                }
                // CMP uses S0/S1 before either arm is staged. use_reg only
                // loads, moves wide constants, or computes a stack address;
                // all preserve NZCV and the other arm's reserved scratch.
                let a = self.use_reg(args[1], S1);
                let b = self.use_reg(args[2], S2);
                let (a, b, rd) = (reg(a, ty), reg(b, ty), reg(d, ty));
                self.mach("csel", [(rd).into(), (a).into(), (b).into(), Arg::from(cc)]);
                self.def_done(result, d);
            },
            InstData::Convert {
                op: op @ (ConvertOp::SpairwiseAddLong | ConvertOp::UpairwiseAddLong),
                ty,
                arg,
            } => self.vector_pairwise_long(op, ty, arg, result),
            InstData::Convert {
                op: ConvertOp::NarrowLow,
                ty,
                arg,
            } => self.vector_narrow(ty, arg, result),
            InstData::Convert {
                op:
                    op @ (ConvertOp::SwidenLow
                    | ConvertOp::UwidenLow
                    | ConvertOp::SwidenHigh
                    | ConvertOp::UwidenHigh),
                ty,
                arg,
            } => {
                self.vector_widen(op, ty, arg, result);
            },
            InstData::Convert {
                op: ConvertOp::Bitcast,
                ty,
                arg,
            } if ty.is_vector() || self.ty(arg).is_vector() => {
                self.vector_bitcast(ty, arg, result);
            },
        });
    }

    /// Sets the flags for a select unless an earlier one left them, and
    /// returns the condition that takes the true arm.
    fn select_test(&mut self, select: Inst, cond: Value) -> &'static str {
        if self.selection.select_flags.contains(&select) {
            return self.select_condition;
        }
        if let Some(&test) = self.shifted_tests.get(&select) {
            self.select_condition = match test {
                shifted_test::Test::Mask { source, mask } => {
                    let a = self.use_reg(source, S0);
                    self.mach("tst", [reg(a, self.ty(source)).into(), Arg::imm(mask)]);
                    "ne"
                }
                shifted_test::Test::Compare {
                    lhs,
                    rhs,
                    kind,
                    amount,
                    cc,
                } => {
                    let a = self.use_reg(lhs, S0);
                    let b = self.use_reg(rhs, S1);
                    let ty = self.ty(lhs);
                    self.mach(
                        "cmp",
                        [
                            reg(a, ty).into(),
                            reg(b, ty).into(),
                            Arg::shift(kind, amount),
                        ],
                    );
                    cond_code(cc)
                }
            };
            return self.select_condition;
        }
        if let Some(&compare) = self.selection.select_compares.get(&select) {
            self.select_condition = self.compare(compare);
            return self.select_condition;
        }
        self.test_value(cond);
        "ne"
    }

    fn convert_int(&mut self, op: ConvertOp, ty: Type, arg: Value, d: u8) {
        let a = self.use_reg(arg, S0);
        let from = self.ty(arg);
        match op {
            ConvertOp::Sext => match from {
                Type::I8 => self.mach("sxtb", [(reg(d, ty)).into(), (Reg::w(a)).into()]),
                Type::I16 => self.mach("sxth", [(reg(d, ty)).into(), (Reg::w(a)).into()]),
                _ => self.mach("sxtw", [(Reg::x(d)).into(), (Reg::w(a)).into()]),
            },
            // Writing a w register clears the upper 32 bits.
            ConvertOp::Uext if self.zero_extended_narrow(arg) => {
                let target = narrow_target(self.linux);
                let (selection, alloc) = (&self.selection, &self.alloc);
                if d != a || !fold::same_bits_extended(self.func, selection, alloc, arg, ty, target)
                {
                    self.move_gp(d, a, false);
                }
            }
            ConvertOp::Uext => match from {
                Type::I8 => self.mach("uxtb", [(Reg::w(d)).into(), (Reg::w(a)).into()]),
                Type::I16 => self.mach("uxth", [(Reg::w(d)).into(), (Reg::w(a)).into()]),
                _ => self.move_gp(d, a, false),
            },
            // The low bits are already right; upper bits are
            // unspecified. A pointer is a 64-bit address already.
            // Either way the bits just move.
            ConvertOp::Trunc | ConvertOp::PtrToInt | ConvertOp::IntToPtr => {
                if a != d {
                    self.move_gp(d, a, true);
                }
            }
            _ => unreachable!("float conversions are lowered by float_convert"),
        }
    }

    fn compare_result(&mut self, inst: Inst, d: u8) {
        let cc = self.compare(inst);
        self.mach("cset", [(Reg::w(d)).into(), (cc).into()]);
    }

    fn float_unary(&mut self, _inst: Inst, op: UnaryOp, arg: Value, d: u8) {
        let ty = self.ty(arg);
        let a = self.use_freg(arg, FS0);
        let mnemonic = match op {
            UnaryOp::Fneg => "fneg",
            UnaryOp::Fabs => "fabs",
            UnaryOp::Fsqrt => "fsqrt",
            UnaryOp::Fceil => "frintp",
            UnaryOp::Ffloor => "frintm",
            UnaryOp::Ftrunc => "frintz",
            UnaryOp::Fnearest => "frintn",
            _ => unreachable!("integer operation"),
        };
        self.mach(mnemonic, [(freg(d, ty)).into(), (freg(a, ty)).into()]);
    }

    fn float_binary(&mut self, _inst: Inst, op: BinaryOp, args: [Value; 2], d: u8) {
        let ty = self.ty(args[0]);
        let a = self.use_freg(args[0], FS0);
        let b = self.use_freg(args[1], FS1);
        if op == BinaryOp::Fcopysign {
            // Splice the sign bit of the second operand into the first.
            let (bits, ra, rb) = if ty == Type::F32 {
                (31, Reg::w(S0), Reg::w(S1))
            } else {
                (63, Reg::x(S0), Reg::x(S1))
            };
            self.mach("fmov", [(ra).into(), (freg(a, ty)).into()]);
            self.mach("fmov", [(rb).into(), (freg(b, ty)).into()]);
            self.mach(
                "bfxil",
                [(rb).into(), (ra).into(), Arg::imm(0), Arg::imm(bits)],
            );
            self.mach("fmov", [(freg(d, ty)).into(), (rb).into()]);
            return;
        }
        let mnemonic = match op {
            BinaryOp::Fadd => "fadd",
            BinaryOp::Fsub => "fsub",
            BinaryOp::Fmul => "fmul",
            BinaryOp::Fdiv => "fdiv",
            BinaryOp::Fmin => "fmin",
            BinaryOp::Fmax => "fmax",
            _ => unreachable!("integer operation"),
        };
        let (fa, fb, fd) = (freg(a, ty), freg(b, ty), freg(d, ty));
        self.mach(mnemonic, [(fd).into(), (fa).into(), (fb).into()]);
    }
}
