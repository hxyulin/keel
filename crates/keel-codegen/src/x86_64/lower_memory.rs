//! Lowering of loads, stores, atomics and fences.
use super::*;

impl FunctionCompiler<'_> {
    pub(super) fn memory_update(
        &mut self,
        addr: Value,
        ty: Type,
        update: crate::select::MemoryUpdate,
    ) {
        use crate::select::MemoryUpdate;
        // No data register is needed for an immediate. An indexed update
        // at a branch can use both address scratches without claiming RDX.
        let scratch = if self.audited_scratch { R10 } else { S1 };
        let at = self.mem(addr, scratch, ty);
        match update {
            MemoryUpdate::Increment => self.emit(Opcode::Inc, [asm_arg(at)]),
            MemoryUpdate::Decrement => self.emit(Opcode::Dec, [asm_arg(at)]),
            MemoryUpdate::Immediate(opcode, imm) => self.emit(opcode, [asm_arg(at), asm_arg(imm)]),
        }
    }

    /// Read exactly two bytes and clear the unused XMM lanes.
    pub(super) fn load_half(&mut self, d: u8, a: Memory) {
        self.emit(Opcode::Xorps, [asm_arg(xmm(d)), asm_arg(xmm(d))]);
        self.emit(Opcode::Pinsrw, [asm_arg(xmm(d)), asm_arg(a), asm_arg(0i64)]);
    }

    /// Loads, stores, atomic operations and fences.
    pub(super) fn memory_inst(&mut self, inst: Inst, result: Option<Value>) {
        let func = self.func;
        match *func.inst_data(inst) {
            InstData::Load { ty, addr, .. } if ty.is_float() || ty.is_vector() => {
                let d = self.def_freg(result);
                let a = self.load_memory(inst, addr, ty);
                if matches!(ty, Type::F16 | Type::BF16) {
                    self.load_half(d, a);
                } else {
                    self.emit(movs(ty), [asm_arg(simd(d, ty)), asm_arg(a)]);
                }
                self.def_done(result, d);
            }
            // A narrow load zero-extends to 32 bits, which avoids writing
            // part of a register (and depending on its old value).
            InstData::Load { ty, addr, .. } => {
                let d = self.def_reg(result);
                let a = self.load_memory(inst, addr, ty);
                match ty {
                    Type::I8 | Type::I16 => self.emit(Opcode::Movzx, [asm_arg(r32(d)), asm_arg(a)]),
                    _ => self.emit(Opcode::Mov, [asm_arg(reg(d, ty)), asm_arg(a)]),
                }
                self.def_done(result, d);
            }
            InstData::Store { value, addr, .. }
                if self.ty(value).is_float() || self.ty(value).is_vector() =>
            {
                let ty = self.ty(value);
                let v = self.use_freg(value, FS0);
                let a = self.mem(addr, self.scratch1(), ty);
                if matches!(ty, Type::F16 | Type::BF16) {
                    let tmp = self.scratch0();
                    self.emit(Opcode::Movd, [asm_arg(r32(tmp)), asm_arg(xmm(v))]);
                    self.emit(Opcode::Mov, [asm_arg(a), asm_arg(r16(tmp))]);
                } else {
                    self.emit(movs(ty), [asm_arg(a), asm_arg(simd(v, ty))]);
                }
            }
            InstData::Store { value, addr, .. } => {
                let ty = self.ty(value);
                if let Some(&update) = self.selection.memory_update_stores.get(&inst) {
                    self.memory_update(addr, ty, update);
                    return;
                }
                let v = if let Some(symbol) = self.size_immediates.stores.get(&inst) {
                    asm_arg(symbol_address(func.symbol_name(*symbol), Modifier::None))
                } else if let Some((_, k)) = folded_imm(func, func.inst_data(inst)) {
                    asm_arg(k)
                } else {
                    asm_arg(reg(self.use_reg(value, self.scratch0()), ty))
                };
                let a = self.cached_base_memory(addr, self.scratch1(), ty);
                self.emit(Opcode::Mov, [asm_arg(a), asm_arg(v)]);
            }
            // x86 is strongly ordered: every load is an acquire and every
            // store a release. Only a sequentially consistent store needs
            // more, so that later loads cannot pass it: `xchg` with memory
            // is locked, a full barrier.
            InstData::AtomicLoad { ty, addr, .. } => {
                let d = self.def_reg(result);
                let a = self.use_reg(addr, self.scratch0());
                let src = sized(memory(r64(a), 0), ptr(ty));
                match ty {
                    Type::I8 | Type::I16 => {
                        self.emit(Opcode::Movzx, [asm_arg(r32(d)), asm_arg(src)])
                    }
                    _ => self.emit(Opcode::Mov, [asm_arg(reg(d, ty)), asm_arg(src)]),
                }
                self.def_done(result, d);
            }
            InstData::AtomicStore {
                ordering,
                value,
                addr,
            } => {
                let ty = self.ty(value);
                let v = self.use_reg(value, self.scratch0());
                let a = self.use_reg(addr, self.scratch1());
                let op = if ordering == Ordering::SeqCst {
                    Opcode::Xchg
                } else {
                    Opcode::Mov
                };
                if op == Opcode::Xchg && v != self.scratch0() {
                    // xchg writes its register operand.
                    self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(r64(v))]);
                }
                let v = if op == Opcode::Xchg {
                    self.scratch0()
                } else {
                    v
                };
                self.emit(
                    op,
                    [
                        asm_arg(sized(memory(r64(a), 0), ptr(ty))),
                        asm_arg(reg(v, ty)),
                    ],
                );
            }
            InstData::AtomicRmw { op, args, .. } => self.atomic_rmw(inst, op, args, result),
            // `cmpxchg` compares memory with rax and writes the old value
            // to rax either way. It is a full barrier and never fails
            // spuriously, so every ordering and a weak one lower alike.
            InstData::AtomicCas { args, .. } => {
                let ty = self.ty(args[1]);
                let a = self.use_reg(args[0], self.scratch1());
                let expected = self.use_reg(args[1], self.scratch0());
                self.emit(Opcode::Mov, [asm_arg(r64(0)), asm_arg(r64(expected))]);
                let new = self.use_reg(args[2], S2);
                self.emit_locked(
                    Opcode::Cmpxchg,
                    [
                        asm_arg(sized(memory(r64(a), 0), ptr(ty))),
                        asm_arg(reg(new, ty)),
                    ],
                );
                // ZF is set when it stored. The address is dead now, so the
                // flag takes its scratch register.
                // An unused or fused flag has no location; a fused one
                // leaves ZF for the next `brif`.
                let flag = self.defined(self.func.inst_results(inst)[1]);
                if flag.is_some() {
                    self.emit(
                        Opcode::Setcc(condition("e")),
                        [asm_arg(r8(self.scratch1()))],
                    );
                }
                if let Some(loc) = result.and_then(|r| self.defined(r)) {
                    self.emit_move(loc, Loc::Reg(self.scratch0()));
                }
                if let Some(loc) = flag {
                    self.emit_move(loc, Loc::Reg(self.scratch1()));
                }
            }
            InstData::Fence { ordering } => {
                if ordering == Ordering::SeqCst {
                    self.emit(Opcode::Mfence, []);
                }
            }
            _ => unreachable!("not a memory access"),
        }
    }

    fn load_memory(&mut self, inst: Inst, addr: Value, ty: Type) -> Memory {
        if let Some(&symbol) = self.size_immediates.loads.get(&inst) {
            let mut memory = symbol_memory(rip(), self.func.symbol_name(symbol), Modifier::None);
            // The kernel model already requires an absolute signed 32-bit
            // relocation for this symbol. Use the same relocation in the load.
            memory.base = None;
            return sized(memory, ptr(ty));
        }
        self.cached_base_memory(addr, self.scratch0(), ty)
    }

    fn cached_base_memory(&mut self, addr: Value, scratch: u8, ty: Type) -> Memory {
        // RCX is reserved in compact scalar leaves. Keeping the base there
        // avoids repeatedly restoring it when the load itself needs RAX.
        if self.scalar_leaf_copy_scratch.is_some() && !self.packed_scalar_homes.is_empty() {
            if let Some(offset) = self.frame_offset_of_address(addr) {
                return sized(self.frame(offset), ptr(ty));
            }
            let addr = self.func.resolve(addr);
            if !self.selection.indexed_addresses.contains_key(&addr) {
                let (base, offset) = self
                    .selection
                    .addresses
                    .get(&addr)
                    .copied()
                    .unwrap_or((addr, 0));
                let base = self.func.resolve(base);
                if let Loc::Stack(slot) = self.loc(base) {
                    if self.load_base != Some((base, slot)) {
                        self.use_reg(base, S1);
                        self.load_base = Some((base, slot));
                    }
                    return sized(memory(r64(S1), i128::from(offset)), ptr(ty));
                }
            }
            self.load_base = None;
        }
        self.mem(addr, scratch, ty)
    }
}
