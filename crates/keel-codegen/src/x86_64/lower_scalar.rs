//! Lowering of scalar constants, addresses, arithmetic, selects,
//! conversions and compares.
use super::*;

impl FunctionCompiler<'_> {
    /// Constants, and the addresses of symbols and stack slots.
    pub(super) fn constant_inst(&mut self, inst: Inst, result: Option<Value>) {
        crate::lowering::lower_constant!(self, inst, result, materialize, {
            InstData::F80const {
                significand,
                sign_exp,
            } => self.f80_constant(result, significand, sign_exp),
            InstData::Fconst { ty, bits } => {
                let d = self.def_freg(result);
                if bits == 0 {
                    self.emit(Opcode::Xorps, [asm_arg(xmm(d)), asm_arg(xmm(d))]);
                } else if self.goal != crate::CodegenGoal::Size {
                    let literal = self.float_literal(ty, bits);
                    let load = if ty == Type::F32 {
                        Opcode::Movss
                    } else {
                        Opcode::Movsd
                    };
                    self.emit(load, [asm_arg(xmm(d)), asm_arg(literal)]);
                } else {
                    self.emit(Opcode::Movabs, [asm_arg(r64(0)), asm_arg(bits)]);
                    self.emit(Opcode::Movq, [asm_arg(xmm(d)), asm_arg(r64(0))]);
                }
                self.def_done(result, d);
            },
        });
    }

    fn stack_address(&mut self, d: u8, slot: keel_ir::StackSlot) {
        let at = self.frame(self.stack_slot_offsets[slot.index()]);
        self.emit(Opcode::Lea, [asm_arg(r64(d)), asm_arg(at)]);
    }

    pub(super) fn materialize_symbol(&mut self, d: u8, symbol: keel_ir::Symbol) {
        let name = self.func.symbol_name(symbol);
        let thread_local = self
            .symbols
            .data_object(name)
            .is_some_and(|d| d.thread_local);
        // A thread's copies of the thread-locals are at fixed
        // offsets from its thread pointer, the base of fs, whose
        // first word points to itself. An executable knows the
        // offsets of its own at link time (local-exec); others, and all
        // of a shared library's, come from the GOT (initial-exec).
        let dso_local = symbol_is_dso_local(self.symbols, name, self.shared_library);
        // Intel operand syntax reserves names such as `offset`, `ptr`
        // and register names. Quoting keeps C symbols unambiguous.
        let name = name.to_owned();
        if !thread_local && self.code_model != CodeModel::PositionIndependent {
            let destination = match self.code_model {
                CodeModel::Small => r32(d),
                CodeModel::Kernel => r64(d),
                CodeModel::PositionIndependent => unreachable!("static address branch"),
            };
            self.emit(
                Opcode::Mov,
                [
                    asm_arg(destination),
                    asm_arg(symbol_address(&name, Modifier::None)),
                ],
            );
        } else if thread_local && dso_local && !self.shared_library {
            self.emit(
                Opcode::Mov,
                [asm_arg(r64(d)), asm_arg(sized(fs_zero(), 64))],
            );
            self.emit(
                Opcode::Lea,
                [
                    asm_arg(r64(d)),
                    asm_arg(symbol_memory(r64(d), &name, Modifier::TpOff)),
                ],
            );
        } else if thread_local {
            self.emit(
                Opcode::Mov,
                [
                    asm_arg(r64(d)),
                    asm_arg(sized(symbol_memory(rip(), &name, Modifier::GotTpOff), 64)),
                ],
            );
            self.emit(
                Opcode::Add,
                [asm_arg(r64(d)), asm_arg(sized(fs_zero(), 64))],
            );
        } else if dso_local {
            self.emit(
                Opcode::Lea,
                [
                    asm_arg(r64(d)),
                    asm_arg(symbol_memory(rip(), &name, Modifier::None)),
                ],
            );
        } else {
            self.emit(
                Opcode::Mov,
                [
                    asm_arg(r64(d)),
                    asm_arg(sized(symbol_memory(rip(), &name, Modifier::GotPcRel), 64)),
                ],
            );
        }
    }

    /// Scalar arithmetic, selects, conversions and compares.
    pub(super) fn scalar_inst(&mut self, inst: Inst, result: Option<Value>) {
        let func = self.func;
        crate::lowering::lower_scalar!(self, inst, result, {
            InstData::Fma { args } if native_fma_legal(self.ty(args[0]), self.features) => {
                self.native_fma(args, result)
            },
            InstData::Fma { args } => {
                let ty = self.ty(args[0]);
                let moves: Vec<(Loc, Loc)> = (0..3)
                    .map(|i| (Loc::FReg(i as u8), self.loc(args[i])))
                    .collect();
                self.parallel_copy(&moves);
                let name = if ty == Type::F32 { "fmaf" } else { "fma" };
                self.call_function(Opcode::Call, name);
                self.call_result(result, None);
            },
            InstData::Binary { .. } if self.selection.division_remainders.contains_key(&inst) => {
                let d = self.def_reg(result);
                self.emit(Opcode::Mov, [asm_arg(r64(d)), asm_arg(r64(S2))]);
                self.def_done(result, d);
            },
            InstData::Select { args }
                if self.ty(args[1]).is_float() && self.selection.select_compares.contains_key(&inst) =>
            {
                self.float_select(self.selection.select_compares[&inst], [args[1], args[2]], result);
            },
            InstData::Select { args }
                if self.ty(args[1]).is_float() || self.ty(args[1]).is_vector() =>
            {
                let d = self.def_freg(result);
                let skip = format!(
                    ".L{}_{inst_name}_select",
                    func.name,
                    inst_name = func.inst_name(inst)
                );
                self.test_condition(inst, args[0]);
                let a = self.use_freg(args[1], FS1);
                let b = self.use_freg(args[2], FS2);
                self.emit_move(Loc::FReg(FS0), Loc::FReg(b));
                self.emit(Opcode::Jcc(4), [asm_arg(&skip)]);
                self.emit_move(Loc::FReg(FS0), Loc::FReg(a));
                self.out.label(skip);
                self.emit_move(Loc::FReg(d), Loc::FReg(FS0));
                self.def_done(result, d);
            },
            // The result register starts as one arm, and the other replaces it.
            // Reading an arm leaves the flags alone, so no arm has to survive
            // the compare in a scratch register.
            InstData::Select { args } => {
                let d = self.def_reg(result);
                let cc = if self.selection.select_flags.contains(&inst) {
                    self.select_condition
                } else if let Some(&compare) = self.selection.select_compares.get(&inst) {
                    self.select_condition = self.compare(compare);
                    self.select_condition
                } else {
                    self.test_condition(inst, args[0]);
                    "ne"
                };
                let (first, second, cc) = if self.loc(args[1]) == Loc::Reg(d) {
                    (args[1], args[2], invert_cond(cc))
                } else {
                    (args[2], args[1], cc)
                };
                self.emit_move(Loc::Reg(d), self.loc(first));
                let scratch = if self.audited_scratch { self.scratch1() } else { S2 };
                let other = self.use_reg(second, scratch);
                self.emit(
                    Opcode::Cmovcc(condition(cc)),
                    [asm_arg(r64(d)), asm_arg(r64(other))],
                );
                self.def_done(result, d);
            },
            InstData::Convert { op, ty, arg } if ty.is_vector() && self.ty(arg).is_vector() && !matches!(op,ConvertOp::Fpext|ConvertOp::Fptrunc) => {
                self.vector_convert(op, ty, arg, result);
            },
            InstData::Convert {
                op: ConvertOp::Trunc | ConvertOp::PtrToInt | ConvertOp::IntToPtr,
                ty,
                arg,
            } if self.size_preset && !func.attrs.optnone
                && !ty.is_float() && !self.ty(arg).is_float() => {
                if let Some(dst) = result.and_then(|value| self.defined(value)) {
                    let src = self.loc(arg);
                    // These conversions need only a location copy. Truncation
                    // can use a shorter 32-bit encoding between low registers.
                    if dst != src
                        && matches!(ty, Type::I8 | Type::I16 | Type::I32)
                        && let (Loc::Reg(d), Loc::Reg(a)) = (dst, src)
                    {
                        self.emit(Opcode::Mov, [asm_arg(r32(d)), asm_arg(r32(a))]);
                    } else {
                        self.emit_move(dst, src);
                    }
                }
            },
        });
    }

    /// `yes` when `compare` holds, else `no`, with no branch. The compare has
    /// the type of the arms.
    fn float_select(&mut self, compare: Inst, [yes, no]: [Value; 2], result: Option<Value>) {
        let func = self.func;
        let InstData::Fcmp { cond, args } = *func.inst_data(compare) else {
            unreachable!("a float compare")
        };
        let ty = self.ty(yes);
        let same = |a: Value, b: Value| {
            let constant = |v| match func.value_def(v) {
                ValueDef::Result(def, _) => match *func.inst_data(def) {
                    InstData::Fconst { bits, .. } => Some(bits),
                    _ => None,
                },
                _ => None,
            };
            let [a, b] = [func.resolve(a), func.resolve(b)];
            a == b || constant(a).is_some_and(|bits| constant(b) == Some(bits))
        };
        // `minsd a, b` is `a < b ? a : b`, also for NaN and for zeros of
        // either sign, and `maxsd a, b` is `a > b ? a : b`.
        let straight = same(yes, args[0]) && same(no, args[1]);
        let crossed = same(yes, args[1]) && same(no, args[0]);
        if matches!(cond, FloatCC::Lt | FloatCC::Gt) && (straight || crossed) {
            let opcode = if straight == (cond == FloatCC::Lt) {
                Opcode::Minsd
            } else {
                Opcode::Maxsd
            };
            let a = self.use_freg(yes, FS0);
            let b = self.use_freg(no, FS1);
            let d = self.def_freg(result);
            self.packed_two_address(scalar(opcode, ty), d, a, b);
            self.def_done(result, d);
            return;
        }
        // SSE has no greater-than predicate.
        let (predicate, swap) = match cond {
            FloatCC::Eq => (0, false),
            FloatCC::Lt => (1, false),
            FloatCC::Le => (2, false),
            FloatCC::Uno => (3, false),
            FloatCC::Ne => (4, false),
            FloatCC::Ord => (7, false),
            FloatCC::Gt => (1, true),
            FloatCC::Ge => (2, true),
        };
        self.vector_stage(args[usize::from(swap)], FS0);
        let b = self.use_freg(args[usize::from(!swap)], FS1);
        self.emit(
            scalar(Opcode::Cmpsd, ty),
            [asm_arg(xmm(FS0)), asm_arg(xmm(b)), asm_arg(predicate)],
        );
        self.vector_stage(yes, FS1);
        let no = self.use_freg(no, FS2);
        self.emit(Opcode::Andps, [asm_arg(xmm(FS1)), asm_arg(xmm(FS0))]);
        self.emit(Opcode::Andnps, [asm_arg(xmm(FS0)), asm_arg(xmm(no))]);
        self.emit(Opcode::Orps, [asm_arg(xmm(FS0)), asm_arg(xmm(FS1))]);
        let d = self.def_freg(result);
        self.emit(Opcode::Movaps, [asm_arg(xmm(d)), asm_arg(xmm(FS0))]);
        self.def_done(result, d);
    }

    fn convert_int(&mut self, op: ConvertOp, ty: Type, arg: Value, d: u8) {
        let from = self.ty(arg);
        // Reload an extended value in place. The reload keeps the width of the
        // spill: a narrower one is slower on Zen 5.
        if op == ConvertOp::Uext
            && let Loc::Stack(slot) = self.loc(arg)
            && (self.zero_extended_narrow(arg) || self.zero_extended_i32(arg))
        {
            crate::backend_profile::count(crate::backend_profile::Counter::Reloads);
            self.load_spill(d, slot);
            return;
        }
        let a = self.use_reg(arg, self.scratch0());
        match op {
            ConvertOp::Sext => match from {
                Type::I32 => self.emit(Opcode::Movsxd, [asm_arg(r64(d)), asm_arg(r32(a))]),
                _ => self.emit(Opcode::Movsx, [asm_arg(wide(d, ty)), asm_arg(reg(a, from))]),
            },
            // Writing a 32-bit register clears the upper 32 bits.
            ConvertOp::Uext if self.zero_extended_narrow(arg) || self.zero_extended_i32(arg) => {
                if d != a {
                    self.emit(Opcode::Mov, [asm_arg(r32(d)), asm_arg(r32(a))]);
                }
            }
            ConvertOp::Uext => match from {
                Type::I32 => self.emit(Opcode::Mov, [asm_arg(r32(d)), asm_arg(r32(a))]),
                _ => self.emit(Opcode::Movzx, [asm_arg(r32(d)), asm_arg(reg(a, from))]),
            },
            // The low bits are already right; upper bits are
            // unspecified. A pointer is a 64-bit address already.
            ConvertOp::Trunc | ConvertOp::PtrToInt | ConvertOp::IntToPtr => {
                if a != d {
                    self.emit(Opcode::Mov, [asm_arg(r64(d)), asm_arg(r64(a))]);
                }
            }
            _ => unreachable!("float conversions are lowered by float_convert"),
        }
    }

    fn compare_result(&mut self, inst: Inst, d: u8) {
        let func = self.func;
        let cc = self.compare(inst);
        if matches!(*func.inst_data(inst), InstData::Fcmp { cond: FloatCC::Eq | FloatCC::Ne, args } if func.resolve(args[0]) != func.resolve(args[1]))
        {
            // Eq/Ne already combined the two flags into canonical al.
            if d != S0 {
                self.emit(Opcode::Mov, [asm_arg(r8(d)), asm_arg(r8(S0))]);
            }
        } else {
            self.emit(Opcode::Setcc(condition(cc)), [asm_arg(r8(d))]);
        }
    }
}
