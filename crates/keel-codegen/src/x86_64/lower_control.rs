//! Lowering of calls, branches, traps and returns.
use super::*;

impl FunctionCompiler<'_> {
    /// A length or tag check can send the original arguments straight to
    /// a tail callee. Only the other path needs the stack frame and moves.
    pub(super) fn guarded_identity_tail(&mut self) -> Option<()> {
        let f = self.func;
        let entry = f.entry_block()?;
        let &[literal, compare, branch] = f.block_insts(entry) else {
            return None;
        };
        let InstData::Iconst { imm, ty } = *f.inst_data(literal) else {
            return None;
        };
        let InstData::Icmp {
            cond,
            args: [arg, bound],
        } = *f.inst_data(compare)
        else {
            return None;
        };
        let InstData::Brif { cond: test, dests } = f.inst_data(branch) else {
            return None;
        };
        if !matches!(ty, Type::I32 | Type::I64)
            || i32::try_from(imm).is_err()
            || f.resolve(bound) != f.first_result(literal)
            || f.resolve(*test) != f.first_result(compare)
            || f.attrs.preserve_memory_faults
        {
            return None;
        }
        let param = f
            .block_params(entry)
            .iter()
            .position(|&v| v == f.resolve(arg))?;
        let ArgLoc::Value(Slot::Regs(Loc::Reg(r), None)) = self.named.locs[param] else {
            return None;
        };
        // Keep the existing fallthrough into the framed body. The tail
        // block must be private to this edge so no framed path can enter it.
        let normal = dests
            .iter()
            .position(|d| Some(&d.block) == self.order.get(1))?;
        let tail = dests[1 - normal].block;
        let callee = crate::lowering::identity_tail_block(f, tail)?;
        if tail == dests[normal].block
            || self.order.last() != Some(&tail)
            || !self.alloc.edits.edge(branch, normal).is_empty()
            || f.layout_insts().any(|(_, i)| {
                i != branch
                    && f.inst_data(i)
                        .branch_dests()
                        .iter()
                        .any(|d| d.block == tail || d.block == entry)
            })
        {
            return None;
        }
        let cc = cond_code(cond);
        let framed = if normal == 0 { cc } else { invert_cond(cc) };
        let label = format!(".L{}_framed", f.name);
        self.emit(Opcode::Cmp, [asm_arg(reg(r, ty)), asm_arg(imm)]);
        self.emit(Opcode::Jcc(condition(framed)), [asm_arg(&label)]);
        self.call_function(Opcode::Jmp, callee);
        self.out.label(label);
        self.order.pop();
        // Still emit all allocated instruction moves on the framed path.
        self.selection.cover(branch);
        Some(())
    }

    /// Calls, tail calls, jumps, branches, switches, traps and returns.
    pub(super) fn control_inst(&mut self, inst: Inst, result: Option<Value>) {
        let func = self.func;
        match *func.inst_data(inst) {
            InstData::Call {
                func: callee,
                ref args,
            } => {
                let decl = func.callee(callee);
                let (sret, inputs) = self.move_args(args, &decl.sig, None, false);
                if self.fold_frame_address_calls
                    && args.is_empty()
                    && frame_address_wrapper(self.symbols, decl)
                {
                    // A SysV call saves an eight-byte return address. The
                    // wrapper then saves rbp and returns that frame address.
                    self.emit(Opcode::Lea, [asm_arg(r64(0)), asm_arg(memory(r64(4), -16))]);
                } else {
                    self.call_function(Opcode::Call, &decl.name);
                    self.record_call_inputs(inputs);
                }
                self.call_results(inst, &decl.sig, result, sret);
            }
            InstData::CallIndirect {
                sig,
                callee,
                ref args,
            } => {
                let (sret, inputs) = self.move_args(args, func.signature(sig), Some(callee), false);
                self.emit(Opcode::Call, [asm_arg(r64(R10))]);
                self.record_call_inputs(inputs);
                self.call_results(inst, func.signature(sig), result, sret);
            }
            // Arguments into registers, then this function's epilogue, then
            // a jump: the callee returns straight to our caller.
            InstData::ReturnCall {
                func: callee,
                ref args,
            } => {
                let decl = func.callee(callee);
                self.move_args(args, &decl.sig, None, true);
                self.epilogue();
                self.call_function(Opcode::Jmp, &decl.name);
                self.resume_frame();
            }
            // The epilogue only restores callee-saved registers and rbp,
            // so the target stays in r10.
            InstData::ReturnCallIndirect {
                sig,
                callee,
                ref args,
            } => {
                self.move_args(args, func.signature(sig), Some(callee), true);
                self.epilogue();
                self.emit(Opcode::Jmp, [asm_arg(r64(R10))]);
                self.resume_frame();
            }
            InstData::Jump { .. } if self.byte_fetches.contains_key(&inst) => {
                assert!(self.emit_dispatch_tail(inst));
            }
            InstData::Jump { ref dest } => self.jump_successor(inst, dest),
            InstData::Brif { cond, ref dests } => {
                // To the else-branch when the condition is zero, or when a
                // fused compare's condition does not hold.
                let not = match (
                    self.selection.asm_memory_flag_branches.get(&inst).copied(),
                    self.fused_branch_source(cond),
                ) {
                    (Some(2), _) => "ae",
                    (Some(3), _) => "b",
                    (Some(4), _) => "ne",
                    (Some(5), _) => "e",
                    _ if let Some(&plan) = self.selection.memory_update_branches.get(&inst) => {
                        self.memory_update(plan.addr, plan.ty, plan.update);
                        // 0 - 1 is the sole decrement that borrows.
                        let is_zero = if plan.borrow { "b" } else { "e" };
                        if plan.compare == IntCC::Eq {
                            invert_cond(is_zero)
                        } else {
                            is_zero
                        }
                    }
                    _ if self.emit_memory_compare_immediate(inst) => "e",
                    _ if self.emit_mask_test(inst) => "e",
                    _ if let Some(&(value, compare)) = self.forwarded_branches.get(&inst) => {
                        invert_cond(self.test_call_result(value, compare))
                    }
                    // A fused compare-and-swap left ZF set when it stored.
                    (_, Some(cas)) if matches!(func.inst_data(cas), InstData::AtomicCas { .. }) => {
                        "ne"
                    }
                    (_, Some(compare)) => invert_cond(self.compare(compare)),
                    _ => {
                        self.test_value(cond);
                        "e"
                    }
                };
                self.brif_edges(inst, dests, not);
            }
            InstData::Switch {
                arg,
                ref dests,
                ref cases,
            } => {
                if self.direct_asm_switch.take() == Some(inst) {
                    let default = &dests[0];
                    self.block_args(default, 0);
                    self.branch_unless_next(default.block);
                } else {
                    self.switch(inst, arg, dests, cases, false, None);
                }
            }
            InstData::Trap => self.emit(Opcode::Ud2, []),
            InstData::Return { ref args } => {
                if self.named.locs.first() == Some(&ArgLoc::SretX87) {
                    let area = self.param_areas[0].expect("planned x87 result object");
                    self.emit(Opcode::Fld, [asm_arg(sized(self.frame(area), 80))]);
                }
                // A struct result in registers is loaded from where the
                // function wrote it; one in memory returns its address.
                if let Some(ArgLoc::SretRegs(regs)) = self.named.locs.first().cloned() {
                    let area = self.param_areas[0].expect("planned");
                    if let Some(ty) = func.sig.params[0].layout().and_then(sysv::register_vector) {
                        self.emit(
                            movs(ty),
                            [
                                asm_arg(simd(0, ty)),
                                asm_arg(sized(self.frame(area), ptr(ty))),
                            ],
                        );
                    } else {
                        for sysv::RegPiece { offset, loc: r } in regs {
                            let at = sized(self.frame(area + offset as usize), 64);
                            match r {
                                Loc::Reg(r) => {
                                    self.emit(Opcode::Mov, [asm_arg(r64(r)), asm_arg(at)])
                                }
                                _ => self
                                    .emit(Opcode::Movsd, [asm_arg(xmm(loc_reg(r))), asm_arg(at)]),
                            }
                        }
                    }
                }
                if let Some(slot) = self.sret_ptr {
                    let at = self.frame(slot);
                    self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(sized(at, 64))]);
                }
                let forwarded = self.forwarded_returns.contains(&inst);
                if args.len() > 1 && !forwarded {
                    self.copy_return_values(args);
                } else if let [value] = args.as_slice()
                    && !forwarded
                {
                    let value = *value;
                    let ty = self.ty(value);
                    if ty == Type::F80 {
                        self.f80_push(value);
                    } else if sysv::scalar_memory_result(&func.sig) {
                        let r = self.use_freg(value, FS0);
                        self.emit(
                            Opcode::Movsd,
                            [asm_arg(sized(memory(r64(RAX), 0), 64)), asm_arg(xmm(r))],
                        );
                    } else {
                        let narrow = self.size_preset && !func.attrs.optnone && narrow_abi_int(ty);
                        self.emit_abi_move(sysv::return_loc(ty), self.loc(value), narrow);
                    }
                    if ty == Type::I128 {
                        self.emit_move(Loc::Reg(RDX), self.hi(value));
                    }
                    let ret = &func.sig.returns[0];
                    self.extend_in_place(RAX, ret.ty, ret.ext);
                }
                let wide_wrapper_return = func.sig.params.first().is_some_and(|p| {
                    matches!(p.purpose, Purpose::Sret(_))
                        && p.layout()
                            .and_then(sysv::register_vector)
                            .is_some_and(|t| t.bytes().is_some_and(|bytes| bytes >= 32))
                });
                if self.wide_vectors
                    && !wide_wrapper_return
                    && !args
                        .first()
                        .is_some_and(|&v| self.ty(v).bytes().is_some_and(|bytes| bytes >= 32))
                {
                    self.emit(Opcode::Vzeroupper, []);
                }
                if let Some(shared) = self.shared_return {
                    let label = format!(".L{}_return", self.func.name);
                    if shared != inst {
                        self.emit(Opcode::Jmp, [asm_arg(label)]);
                        return;
                    }
                    self.out.label(label);
                }
                self.epilogue();
                self.emit(Opcode::Ret, []);
                self.resume_frame();
            }
            _ => unreachable!("not control flow"),
        }
    }

    fn test_call_result(&mut self, value: Value, compare: Option<Inst>) -> &'static str {
        let result = reg(RAX, self.ty(value));
        if let Some(compare) = compare {
            let data = self.func.inst_data(compare);
            let InstData::Icmp { cond, .. } = *data else {
                unreachable!("expected a fused integer compare");
            };
            let (_, immediate) = folded_imm(self.func, data).expect("expected an immediate");
            if immediate != 0 || !self.compact_flags {
                self.emit(Opcode::Cmp, [asm_arg(result), asm_arg(immediate)]);
                return cond_code(cond);
            }
            self.emit(Opcode::Test, [asm_arg(result), asm_arg(result)]);
            return cond_code(cond);
        }
        self.emit(Opcode::Test, [asm_arg(result), asm_arg(result)]);
        "ne"
    }
}

fn frame_address_wrapper(symbols: &crate::symbols::Symbols<'_>, decl: &keel_ir::FuncDecl) -> bool {
    if decl.attrs.noinline
        || decl.attrs.optnone
        || decl.attrs.weak
        || decl.sig.variadic
        || decl.sig.returns_twice
        || !matches!(decl.sig.cc, keel_ir::CallConv::C | keel_ir::CallConv::Fast)
        || !decl.sig.params.is_empty()
        || !decl
            .sig
            .returns
            .iter()
            .map(|param| param.ty)
            .eq([Type::I64])
    {
        return false;
    }
    let Some(body) = symbols.function(&decl.name) else {
        return false;
    };
    if !body.local
        || body.attrs.weak
        || body.weak_odr
        || body.attrs.noinline
        || body.attrs.optnone
        || body.attrs.naked
        || body.attrs.interrupt
        || body.sig != decl.sig
        || body.personality.is_some()
        || body.num_stack_slots() != 0
        || !keel_ir::FunctionPolicy::resolve(&body.attrs).is_ok_and(|p| p.permits_inlining())
    {
        return false;
    }
    let Some(entry) = body.entry_block() else {
        return false;
    };
    let [frame, cast, ret] = body.block_insts(entry) else {
        return false;
    };
    body.blocks().count() == 1
        && matches!(
            body.inst_data(*frame),
            InstData::Intrinsic {
                id: Intrinsic::FrameAddress,
                ..
            }
        )
        && matches!(body.inst_data(*cast),
            InstData::Convert { op: ConvertOp::PtrToInt, arg, .. }
                if body.resolve(*arg) == body.first_result(*frame))
        && matches!(body.inst_data(*ret),
            InstData::Return { args } if args.as_slice() == body.inst_results(*cast))
}
