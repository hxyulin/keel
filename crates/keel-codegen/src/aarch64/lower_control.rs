//! Lowering of calls, exception handling, branches, traps and returns.
use super::*;
use crate::regalloc::{OperandKind, ValuePart};
use crate::select::MaskTestSource;

impl FunctionCompiler<'_> {
    /// The general registers that [`Self::compare`] reads for a comparison.
    fn compared_registers(&self, compare: Inst) -> Option<u64> {
        if let Some(&(source, _)) = self.selection.conditions.get(&compare) {
            return self.compared_registers(source);
        }
        if self.selection.compare_chains.contains_key(&compare) {
            return None;
        }
        let args = match (
            self.selection.mask_tests.get(&compare),
            self.func.inst_data(compare),
        ) {
            (Some(&(MaskTestSource::Register(value), _)), _) => [value; 2],
            (None, &InstData::Icmp { args, .. } | &InstData::Fcmp { args, .. }) => args,
            _ => return None,
        };
        let registers = args.map(|value| {
            let part = ValuePart::low(self.func.resolve(value));
            match (self.alloc).operand_loc(self.allocation_index, part, OperandKind::Use) {
                Some(Loc::Reg(register)) => 1 << register,
                _ => 0,
            }
        });
        Some(registers[0] | registers[1])
    }

    fn compare_bit_test(&mut self, compare: Inst) -> Option<BrifTest> {
        if !(self.size_optimized || self.selection.trees && !self.func.attrs.optnone)
            || self.has_inline_asm
            || self.selection.conditions.contains_key(&compare)
        {
            return None;
        }
        let InstData::Icmp { cond, args } = *self.func.inst_data(compare) else {
            return None;
        };
        if let Some(&(MaskTestSource::Register(value), mask)) =
            self.selection.mask_tests.get(&compare)
        {
            let bit = mask_bit(self.ty(value), mask)?;
            return Some(self.bit_test(value, bit, cond == IntCC::Ne));
        }
        let literal = |value| crate::fold::iconst(self.func, value);
        let (value, set) = match (cond, literal(args[1]), literal(args[0])) {
            (IntCC::Slt, Some(0), _) | (IntCC::Sle, Some(-1), _) => (args[0], true),
            (IntCC::Sge, Some(0), _) | (IntCC::Sgt, Some(-1), _) => (args[0], false),
            (IntCC::Sgt, _, Some(0)) | (IntCC::Sge, _, Some(-1)) => (args[1], true),
            (IntCC::Sle, _, Some(0)) | (IntCC::Slt, _, Some(-1)) => (args[1], false),
            _ => return None,
        };
        if literal(value).is_some() {
            return None;
        }
        let bit = match self.ty(value) {
            Type::I8 => 7,
            Type::I16 => 15,
            Type::I32 => 31,
            Type::I64 => 63,
            _ => return None,
        };
        Some(self.bit_test(value, bit, set))
    }

    /// An equality test against zero needs no flags.
    fn compare_zero_test(&mut self, compare: Inst) -> Option<BrifTest> {
        if self.has_inline_asm
            || self.selection.conditions.contains_key(&compare)
            || self.selection.mask_tests.contains_key(&compare)
        {
            return None;
        }
        let InstData::Icmp { cond, args } = *self.func.inst_data(compare) else {
            return None;
        };
        let ty = self.ty(args[0]);
        if !(matches!(ty, Type::I32 | Type::I64 | Type::Ptr) || self.zero_extended_narrow(args[0]))
            || crate::fold::iconst(self.func, args[1]) != Some(0)
        {
            return None;
        }
        let test = match cond {
            IntCC::Ne => BrifTest::Zero,
            IntCC::Eq => BrifTest::Nonzero,
            _ => return None,
        };
        Some(test(reg(self.use_reg(args[0], S0), ty)))
    }

    fn bit_test(&mut self, value: Value, bit: u8, set: bool) -> BrifTest {
        BrifTest::Bit {
            register: self.use_reg(value, S0),
            bit,
            set,
        }
    }

    /// Whether `trap` needs no instruction: it follows a call that does not
    /// return, and more code of this function follows it. The last
    /// instruction of the function stays, so that the return address of the
    /// call is an address inside the function.
    fn trap_is_unreachable(&self, trap: Inst) -> bool {
        let func = self.func;
        let insts = func.block_insts(func.inst_block(trap));
        let after_noreturn = insts.len() >= 2
            && matches!(
                *func.inst_data(insts[insts.len() - 2]),
                InstData::Call { func: callee, .. } if func.callee(callee).attrs.noreturn
            );
        after_noreturn && (self.next_block.is_some() || self.uses_trap)
    }

    /// Emits the argument copies of the unwind edges that need them, after
    /// the function's last block. Each runs between the unwinder's jump and
    /// the landing pad, with every source where the call left it: an
    /// argument is live across the call, so it is in a callee-saved register
    /// that the unwinder restored or in the frame. The copies carry the
    /// source line of their invoke. They must keep the exception in x0 and
    /// the selector in x1 for the landing pad. Their scratch registers are
    /// x16, x17 and v18, and no parameter is in x0 or x1:
    /// [`plan::declare_fixed_gprs`] names both at every landing pad.
    pub(super) fn unwind_stubs(&mut self) {
        let func = self.func;
        self.next_block = None;
        for (label, inst) in std::mem::take(&mut self.eh.stubs) {
            let InstData::Invoke { ref dests, .. } = *func.inst_data(inst) else {
                unreachable!("only an invoke has an unwind edge")
            };
            self.current_inst = Some(inst);
            self.allocation_index = self.alloc.edits.instruction_index(inst);
            for &param in func.block_params(dests[1].block) {
                for part in [ValuePart::low(param), ValuePart::high(param)] {
                    let loc = self.alloc.param_loc(dests[1].block, part);
                    assert!(
                        !matches!(loc, Some(Loc::Reg(0 | 1))),
                        "a landing pad parameter in a register that holds the exception"
                    );
                }
            }
            self.out.label(label);
            if self.debug {
                let prefix = self.local_prefix();
                self.source_locs
                    .emit(&mut self.out, &func.name, prefix, func.inst_loc(inst));
            }
            self.block_args(&dests[1], 1);
            self.jump_edge(BranchTarget::Block(dests[1].block));
        }
    }

    /// Calls, invokes and landing pads, tail calls, jumps, branches, switches,
    /// traps and returns.
    pub(super) fn control_inst(&mut self, inst: Inst, result: Option<Value>) {
        let func = self.func;
        match *func.inst_data(inst) {
            InstData::Call {
                func: callee,
                ref args,
            } => {
                let decl = func.callee(callee);
                if let Some(setup) = &mut self.call_setup {
                    setup.begin_call();
                }
                let sret = self.move_args(args, &decl.sig.params);
                let call_at = self.call_setup.as_ref().map(|_| self.out.position());
                self.branch_to_function(true, &decl.name);
                if let (Some(start), Some(setup)) = (call_at, &mut self.call_setup) {
                    setup.end_call(start, self.out.position(), &decl.name);
                }
                self.call_results(inst, &decl.sig, result, sret);
            }
            // Only the call itself can throw, so the call-site entry
            // covers just the `bl`.
            InstData::Invoke {
                func: callee,
                ref args,
                ref dests,
            } => {
                let decl = func.callee(callee);
                let sret = self.move_args(args, &decl.sig.params);
                let site = format!(
                    "{}{}_{}",
                    self.local_prefix(),
                    func.name,
                    func.inst_name(inst)
                );
                let through = self.load_function(&decl.name);
                self.out.label(format!("{site}_begin"));
                self.branch_through(true, through, &decl.name);
                self.out.label(format!("{site}_end"));
                // The unwinder jumps straight to the label the call site
                // names, so an unwind edge that copies arguments lands on
                // the copies, which then branch to the pad.
                let pad = if self.block_args_noop(&dests[1], 1) {
                    self.block_label(dests[1].block)
                } else {
                    let stub = format!("{site}_unwind");
                    self.eh.stubs.push((stub.clone(), inst));
                    stub
                };
                self.eh.sites.push((site, pad, dests[1].block));
                self.call_results(inst, &decl.sig, result, sret);
                self.block_args(&dests[0], 0);
                self.branch_unless_next(dests[0].block);
            }
            // The unwinder enters with the exception in x0 and the selector
            // in x1, and the callee-saved registers restored. The copies of
            // an unwind edge have run by now and left x0 and x1 alone; see
            // `unwind_stubs`.
            InstData::LandingPad { .. } => {
                let results = func.inst_results(inst);
                let (exception, selector) = (results[0], results[1]);
                if let Some(loc) = self.defined(exception) {
                    self.emit_move(loc, Loc::Reg(0));
                }
                if let Some(loc) = self.defined(selector) {
                    self.emit_move(loc, Loc::Reg(1));
                }
            }
            InstData::EhTypeid { typeinfo } => {
                let d = self.def_reg(result);
                let index = self.eh.type_index(Some(typeinfo));
                self.materialize(d, index, false);
                self.def_done(result, d);
            }
            // Arguments into registers, then this function's epilogue, then
            // a jump: the callee returns straight to our caller.
            InstData::ReturnCall {
                func: callee,
                ref args,
            } => {
                let decl = func.callee(callee);
                self.move_args(args, &decl.sig.params);
                self.epilogue();
                self.branch_to_function(false, &decl.name);
                self.resume_frame();
            }
            InstData::ReturnCallIndirect {
                sig,
                callee,
                ref args,
            } => {
                self.move_args(args, &func.signature(sig).params);
                // The epilogue restores callee-saved registers, which may
                // hold the target, so it moves to x16 first.
                let target = self.use_reg(callee, S0);
                self.move_gp(S0, target, true);
                self.epilogue();
                self.mach("br", [(Reg::x(S0)).into()]);
                self.resume_frame();
            }
            InstData::CallIndirect {
                sig,
                callee,
                ref args,
            } => {
                let sret = self.move_args(args, &func.signature(sig).params);
                // Allocation keeps the target in a register left alone by
                // argument setup, or stages it in a spill slot. Reload after
                // argument setup, when x16 is free.
                let target = self.use_reg(callee, S0);
                self.mach("blr", [(Reg::x(target)).into()]);
                self.call_results(inst, func.signature(sig), result, sret);
            }
            InstData::Jump { ref dest } => self.jump_successor(inst, dest),
            InstData::Brif { cond, ref dests } => {
                // Take the same false edge, with the same landing pads and
                // edge copies, whether testing a register or a comparison.
                let mut early = None;
                let test = if let Some(&(MaskTestSource::Register(value), mask)) =
                    self.selection.mask_tests.get(&inst)
                {
                    let bit = mask_bit(self.ty(value), mask).expect("selected single-bit mask");
                    self.bit_test(value, bit, true)
                } else if let Some(&(producer, inverted)) =
                    self.selection.overflow_branches.get(&inst)
                {
                    let InstData::Overflow { op, .. } = *func.inst_data(producer) else {
                        unreachable!("overflow branch producer")
                    };
                    let code = match op {
                        OverflowOp::Uadd => "hs",
                        OverflowOp::Usub => "lo",
                        OverflowOp::Sadd | OverflowOp::Ssub => "vs",
                        _ => unreachable!("selected add/sub overflow"),
                    };
                    BrifTest::Flags(if inverted { code } else { invert_cond(code) })
                } else {
                    match self.fused_branch_source(cond) {
                        // A fused compare-and-swap left eq when it stored.
                        Some(cas) if matches!(func.inst_data(cas), InstData::AtomicCas { .. }) => {
                            BrifTest::Flags("ne")
                        }
                        // A fused wide compare already set the flags.
                        Some(compare) => match self.wide_compare(compare) {
                            Some(cond) => {
                                let (cond, _) = lowering::wide_compare(cond);
                                BrifTest::Flags(invert_cond(cond_code(cond)))
                            }
                            None => self
                                .compare_bit_test(compare)
                                .or_else(|| self.compare_zero_test(compare))
                                .unwrap_or_else(|| {
                                    // A core can fuse a compare with the branch
                                    // behind it, so the copies go first.
                                    early = self
                                        .compared_registers(compare)
                                        .and_then(|read| self.early_edge(inst, dests, read));
                                    if let Some(edge) = early {
                                        self.block_args(&dests[edge], edge);
                                    }
                                    BrifTest::Flags(invert_cond(self.compare(compare)))
                                }),
                        },
                        // CBZ reads the whole register, so a narrow value
                        // needs known zero bits above its width.
                        _ if !self.has_inline_asm
                            && (matches!(self.ty(cond), Type::I32 | Type::I64 | Type::Ptr)
                                || self.zero_extended_narrow(cond)) =>
                        {
                            let c = self.use_reg(cond, S0);
                            BrifTest::Zero(reg(c, self.ty(cond)))
                        }
                        _ => {
                            self.test_value(cond);
                            BrifTest::Flags("eq")
                        }
                    }
                };
                if early.is_none() {
                    let read = match test {
                        BrifTest::Flags(_) => 0,
                        BrifTest::Zero(tested) | BrifTest::Nonzero(tested) => 1 << tested.number,
                        BrifTest::Bit { register, .. } => 1 << register,
                    };
                    early = self.early_edge(inst, dests, read);
                    if let Some(edge) = early {
                        self.block_args(&dests[edge], edge);
                    }
                }
                if let Some(edge) = early {
                    let target = BranchTarget::Block(dests[edge].block);
                    self.conditional_edge(test, edge == 0, target);
                    self.block_args(&dests[1 - edge], 1 - edge);
                    self.branch_unless_next(dests[1 - edge].block);
                } else {
                    self.brif_edges(inst, dests, test);
                }
            }
            InstData::Switch {
                arg,
                ref dests,
                ref cases,
            } => self.switch(inst, arg, dests, cases, dispatch_tail::SwitchSite::Original),
            InstData::Trap => {
                if !self.trap_is_unreachable(inst) {
                    self.mach("brk", [Arg::imm(1)]);
                }
            }
            InstData::Return { ref args } => {
                // A struct result in registers is loaded from where the
                // function wrote it.
                if let Some(Purpose::Sret(layout)) = func.sig.params.first().map(|p| &p.purpose)
                    && let Some(area) = self.param_areas[0]
                {
                    self.load_struct_regs(layout, area);
                }
                if args.len() > 1 {
                    self.copy_return_values(args);
                } else if let Some(&value) = args.first() {
                    let src = self.loc(value);
                    self.emit_move(return_loc(self.ty(value)), src);
                    if self.ty(value) == Type::I128 {
                        let hi = self.hi(value);
                        self.emit_move(Loc::Reg(1), hi);
                    }
                    let ret = &func.sig.returns[0];
                    if ret.ext != ArgExt::Uext || !self.zero_extended_narrow(value) {
                        self.extend_in_place(0, ret.ty, ret.ext);
                    }
                }
                self.return_epilogue();
            }
            _ => unreachable!("not control flow"),
        }
    }

    fn return_epilogue(&mut self) {
        // Return values already occupy the ABI registers. Every ordinary
        // return has the same frame restoration, independent of its value.
        if self.share_returns && !self.debug {
            let label = [self.local_prefix(), &self.func.name, "_return_epilogue"].concat();
            if self.return_epilogue_emitted {
                self.out.branch_name(false, Name::Text(&label));
                return;
            }
            self.out.label(label);
            self.return_epilogue_emitted = true;
        }
        self.epilogue();
        self.native(Opcode::RET_64R_branch_reg, [(FieldId::Rn, 30)], |out| {
            out.write_str("ret")
        });
        self.resume_frame();
    }
}

impl FunctionCompiler<'_> {
    /// A call (`link`) or tail call to the global function `name`.
    pub(super) fn branch_to_function(&mut self, link: bool, name: &str) {
        let through = self.load_function(name);
        self.branch_through(link, through, name);
    }

    /// With replaceable functions, loads `name`'s address from the GOT into
    /// x16, which no argument uses, and returns true.
    pub(super) fn load_function(&mut self, name: &str) -> bool {
        if !self.replaceable_functions {
            return false;
        }
        self.out.symbolic(Symbolic::PageAddress {
            register: S0,
            kind: PageKind::Got,
            target: self.symbol(name),
        });
        self.out.symbolic(Symbolic::PageOffset {
            register: S0,
            base: S0,
            load: true,
            kind: PageKind::Got,
            target: self.symbol(name),
        });
        true
    }

    /// The branch after [`Self::load_function`].
    pub(super) fn branch_through(&mut self, link: bool, through: bool, name: &str) {
        if through {
            self.mach(if link { "blr" } else { "br" }, [Reg::x(S0).into()]);
        } else if self.linux {
            self.out.branch_name(link, Name::Text(name));
        } else {
            self.out.branch_name(link, Name::Symbol(name));
        }
    }
}
