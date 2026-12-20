//! Lowering of variadic arguments, loads, stores, atomics and fences.
use super::*;

/// The register that an access names, or none for the frame base, and the
/// byte offset from it.
pub(super) type Word = (Option<Value>, i64);

impl FunctionCompiler<'_> {
    // The allocator must already have reused the dying base for its
    // increment. Otherwise writeback could clobber a still-live address.
    fn post_index_load(&mut self, inst: Inst) -> bool {
        let f = self.func;
        let InstData::Load {
            ty: ty @ (Type::I32 | Type::I64 | Type::Ptr),
            addr,
            flags,
        } = *f.inst_data(inst)
        else {
            return false;
        };
        if !self.memory_pairs
            || self.size_optimized
            || flags.volatile
            || f.inst_loc(inst).is_some()
            || !self.selection.is_free(inst)
            || self.selection.has_operand_override(inst)
            || self.alloc.edits.instruction_index(inst).is_some()
        {
            return false;
        }
        let Some(&next) = f
            .block_insts(f.inst_block(inst))
            .get(f.inst_index(inst) + 1)
        else {
            return false;
        };
        let InstData::Binary {
            op: BinaryOp::Ptradd,
            args: [base, step],
        } = *f.inst_data(next)
        else {
            return false;
        };
        let addr = f.resolve(addr);
        if f.resolve(base) != addr
            || !self.selection.is_free(next)
            || self.alloc.edits.instruction_index(next).is_some()
            || f.inst_loc(next).is_some()
        {
            return false;
        }
        let Some(offset @ -256..=255) = crate::fold::iconst(f, step) else {
            return false;
        };
        let (Some(Loc::Reg(a)), Some(Loc::Reg(d))) =
            (self.alloc.loc(addr), self.alloc.loc(f.first_result(inst)))
        else {
            return false;
        };
        if a == d || self.alloc.loc(f.first_result(next)) != Some(Loc::Reg(a)) {
            return false;
        }
        self.mach(
            "ldr",
            [
                reg(d, ty).into(),
                Address::base(Reg::x(a)).into(),
                Arg::imm(offset),
            ],
        );
        self.paired_memory_second = Some(next);
        true
    }

    /// Pair consecutive scalar or vector accesses when their fault flags permit it.
    /// Pair operands must already have registers, with distinct load results.
    fn pair_memory(&mut self, inst: Inst) -> bool {
        let f = self.func;
        let access = |i| match *f.inst_data(i) {
            InstData::Load { ty, addr, flags } => Some((true, ty, addr, f.first_result(i), flags)),
            InstData::Store { addr, value, flags } if self.memory_pairs => {
                let value = f.resolve(value);
                Some((false, f.value_type(value), addr, value, flags))
            }
            _ => None,
        };
        let Some((load, ty, addr, value, flags)) = access(inst) else {
            return false;
        };
        // Vector copies often read data that was just stored, which takes longer
        // when the load or the store is a pair. Pairs only make them smaller.
        // A copy between places that are apart reads nothing it stored.
        let scalar = matches!(ty, Type::I32 | Type::I64 | Type::Ptr);
        let pairable = matches!(ty, Type::F32 | Type::F64)
            || (self.memory_pairs && (scalar || ty.is_vector()));
        if !pairable
            || flags.volatile
            || !(flags.notrap || flags.trap_ub)
            || f.inst_loc(inst).is_some()
            || !self.selection.is_free(inst)
        {
            return false;
        }
        let list = f.block_insts(f.inst_block(inst));
        let Some(&next) = list[f.inst_index(inst) + 1..].iter().find(|&&next| {
            // Folded addresses between the two accesses emit no instructions.
            !(self.memory_pairs
                && self.selection.covered(next)
                && f.inst_loc(next).is_none()
                && self.alloc.edits.instruction_index(next).is_none())
        }) else {
            return false;
        };
        let Some((other_load, other_ty, other_addr, other_value, other_flags)) = access(next)
        else {
            return false;
        };
        if other_load != load
            || other_ty != ty
            || (ty.is_vector() && !self.size_optimized && !copy_runs::apart_copy(f, inst, next))
            || other_flags.volatile
            || !(other_flags.notrap || other_flags.trap_ub)
            || f.inst_loc(next).is_some()
            || !self.selection.is_free(next)
            || self.alloc.edits.instruction_index(inst).is_some()
            || self.alloc.edits.instruction_index(next).is_some()
        {
            return false;
        }
        if !load
            && let ValueDef::Result(definition, _) = f.value_def(other_value)
            && f.inst_block(definition) == f.inst_block(inst)
            && f.inst_index(definition) > f.inst_index(inst)
        {
            return false;
        }
        let (Some((base, offset)), Some((other_base, other_offset))) =
            (self.word_at(addr, ty), self.word_at(other_addr, ty))
        else {
            return false;
        };
        let bytes = match ty {
            Type::Ptr => 8,
            ty => i64::from(ty.bytes().expect("a paired type")),
        };
        // Rt always names the lower address. The two nonvolatile accesses
        // cannot overlap and both already permit reordering of faults.
        let descending = other_offset < offset;
        let (offset, higher) = (offset.min(other_offset), offset.max(other_offset));
        if base != other_base
            || higher.checked_sub(offset) != Some(bytes)
            || offset % bytes != 0
            || !(-64..=63).contains(&(offset / bytes))
            || base.is_some_and(|base| self.alloc.loc(base).is_none())
        {
            return false;
        }
        if load && scalar && !self.size_optimized {
            let stores = self.lone_stores.get_or_init(|| self.find_lone_stores());
            if stores.contains(&(base, offset)) || stores.contains(&(base, higher)) {
                return false;
            }
        }
        let location = |inst, value| {
            if !load && folded_imm(f, f.inst_data(inst), self.size_optimized).is_some() {
                // A folded store does not keep its constant live here.
                Some(Loc::Reg(Reg::XZR.number as u8))
            } else {
                self.alloc.loc(value)
            }
        };
        let (load_op, store_op, class, a, b) =
            match (ty, location(inst, value), location(next, other_value)) {
                (Type::F32, Some(Loc::FReg(a)), Some(Loc::FReg(b))) => (
                    Opcode::LDP_S_ldstpair_off,
                    Opcode::STP_S_ldstpair_off,
                    's',
                    a,
                    b,
                ),
                (Type::Vector(_), Some(Loc::FReg(a)), Some(Loc::FReg(b))) if bytes == 16 => (
                    Opcode::LDP_Q_ldstpair_off,
                    Opcode::STP_Q_ldstpair_off,
                    'q',
                    a,
                    b,
                ),
                (Type::F64 | Type::Vector(_), Some(Loc::FReg(a)), Some(Loc::FReg(b)))
                    if bytes == 8 =>
                {
                    (
                        Opcode::LDP_D_ldstpair_off,
                        Opcode::STP_D_ldstpair_off,
                        'd',
                        a,
                        b,
                    )
                }
                (Type::I32, Some(Loc::Reg(a)), Some(Loc::Reg(b))) => (
                    Opcode::LDP_32_ldstpair_off,
                    Opcode::STP_32_ldstpair_off,
                    'w',
                    a,
                    b,
                ),
                (Type::I64 | Type::Ptr, Some(Loc::Reg(a)), Some(Loc::Reg(b))) => (
                    Opcode::LDP_64_ldstpair_off,
                    Opcode::STP_64_ldstpair_off,
                    'x',
                    a,
                    b,
                ),
                _ => return false,
            };
        if load && a == b {
            return false;
        }
        let (a, b) = if descending { (b, a) } else { (a, b) };
        let base = if let Some(base) = base {
            Reg::x(self.use_reg(base, S0))
        } else {
            Reg::from(self.base)
        };
        let (opcode, mnemonic) = if load {
            (load_op, "ldp")
        } else {
            (store_op, "stp")
        };
        self.native(
            opcode,
            [
                (FieldId::Rt, a.into()),
                (FieldId::Rt2, b.into()),
                (FieldId::Rn, base.number),
                (FieldId::imm7, ((offset / bytes) as u32) & 127),
            ],
            |out| {
                let a = Reg::scalar(class, a);
                let b = Reg::scalar(class, b);
                write!(out, "{mnemonic}\t{a}, {b}, [{base}, #{offset}]")
            },
        );
        self.paired_memory_second = Some(next);
        true
    }

    /// The register, if not the frame base, and the offset from it that an
    /// access of type `ty` at `addr` names. None for an indexed address.
    fn word_at(&self, addr: Value, ty: Type) -> Option<Word> {
        let f = self.func;
        let addr = f.resolve(addr);
        let addresses = &self.selection.addresses;
        let field = addresses.get(&addr).copied();
        // A field of a slot has no base register to pair through.
        if (self.memory_pairs || field.is_some())
            && let Some((_, offset)) =
                folded_offset(f, &self.stack_slot_offsets, addresses, addr, ty)
        {
            return Some((None, offset as i64));
        }
        if let Some((base, offset)) = field {
            Some((Some(base), offset))
        } else if self.selection.indexed_addresses.contains_key(&addr) {
            None
        } else {
            Some((Some(addr), 0))
        }
    }

    /// The words that some store writes without the word beside it, such as
    /// the length of a vector that grows.
    ///
    /// Apple cores forward such a word to a later load of it alone within a
    /// cycle or two. A load of two words at once takes about four cycles
    /// longer, so loads of these words do not pair.
    fn find_lone_stores(&self) -> HashSet<Word> {
        let f = self.func;
        let mut lone = HashSet::default();
        for block in f.blocks() {
            let mut previous: Option<(Word, i64)> = None;
            for &inst in f.block_insts(block) {
                if self.selection.covered(inst) {
                    continue;
                }
                let word = match *f.inst_data(inst) {
                    InstData::Store { addr, value, .. } => {
                        let ty = f.value_type(f.resolve(value));
                        let bytes = if ty == Type::I32 { 4 } else { 8 };
                        matches!(ty, Type::I32 | Type::I64 | Type::Ptr)
                            .then(|| self.word_at(addr, ty))
                            .flatten()
                            .map(|word| (word, bytes))
                    }
                    _ => None,
                };
                if let (Some((first, size)), Some((second, bytes))) = (previous, word)
                    && first.0 == second.0
                    && size == bytes
                    && first.1.abs_diff(second.1) == bytes as u64
                {
                    previous = None;
                    continue;
                }
                lone.extend(previous.map(|(word, _)| word));
                previous = word;
            }
            lone.extend(previous.map(|(word, _)| word));
        }
        lone
    }

    /// Darwin uses a stack cursor. Linux keeps the same cursor in the
    /// first field of va_list after the relevant register bank runs out.
    pub(super) fn stack_va_address(&mut self, ty: Type, a: u8) {
        self.mach("ldr", [Reg::x(S0).into(), Address::base(Reg::x(a)).into()]);
        let size = ty.bytes().unwrap_or(8) as usize;
        if size > 8 {
            self.mach("add", [Reg::x(S0).into(), Reg::x(S0).into(), Arg::imm(15)]);
            self.mach("and", [Reg::x(S0).into(), Reg::x(S0).into(), Arg::imm(-16)]);
        }
        self.mach(
            "add",
            [
                Reg::x(S1).into(),
                Reg::x(S0).into(),
                Arg::imm(size.next_multiple_of(8)),
            ],
        );
        self.mach("str", [Reg::x(S1).into(), Address::base(Reg::x(a)).into()]);
    }

    /// S0 holds the argument address. The list has already advanced.
    fn load_va_arg(&mut self, ty: Type, result: Option<Value>) {
        if ty == Type::I128 {
            // Load both halves before an allocated destination can overwrite
            // the pointer, then commit both allocation homes.
            self.mach(
                "ldr",
                [Reg::x(S1).into(), Address::offset(Reg::x(S0), 8).into()],
            );
            let d = self.def_reg(result);
            self.mach("ldr", [Reg::x(d).into(), Address::base(Reg::x(S0)).into()]);
            self.def_done(result, d);
            if let Some(value) = result {
                self.emit_move(self.hi(value), Loc::Reg(S1));
            }
        } else if ty.is_float() || ty.is_vector() {
            let d = self.def_freg(result);
            self.mach(
                "ldr",
                [freg(d, ty).into(), Address::base(Reg::x(S0)).into()],
            );
            self.def_done(result, d);
        } else {
            let d = self.def_reg(result);
            self.mach(
                match ty {
                    Type::I8 => "ldrb",
                    Type::I16 => "ldrh",
                    _ => "ldr",
                },
                [reg(d, ty).into(), Address::base(Reg::x(S0)).into()],
            );
            self.def_done(result, d);
        }
    }

    /// Variadic arguments, loads, stores, atomic operations and fences.
    pub(super) fn memory_inst(&mut self, inst: Inst, result: Option<Value>) {
        if self.pair_memory(inst) || self.post_index_load(inst) {
            return;
        }
        let func = self.func;
        match *func.inst_data(inst) {
            // Load the pointer, store it advanced by a slot, then read the
            // argument: the result may share the list's register.
            InstData::AggregateVaArg { .. } => {
                unreachable!("aggregate va_arg rejected before AArch64 emission")
            }
            InstData::VaArg { ty, list, .. } => {
                let a = self.use_reg(list, S2);
                if self.linux {
                    self.linux_va_address(ty, a, inst);
                } else {
                    self.stack_va_address(ty, a);
                }
                self.load_va_arg(ty, result);
            }
            InstData::Load { ty, addr, .. } if ty.is_float() || ty.is_vector() => {
                let d = self.def_freg(result);
                let a = self.mem(addr, S0, ty);
                self.mach("ldr", [(freg(d, ty)).into(), (a).into()]);
                self.def_done(result, d);
            }
            InstData::Load { ty, addr, .. } => {
                let d = self.def_reg(result);
                let a = self.mem(addr, S0, ty);
                let op = match ty {
                    Type::I8 => "ldrb",
                    Type::I16 => "ldrh",
                    _ => "ldr",
                };
                self.mach(op, [(reg(d, ty)).into(), (a).into()]);
                self.def_done(result, d);
            }
            InstData::Store { value, addr, .. }
                if self.ty(value).is_float() || self.ty(value).is_vector() =>
            {
                let ty = self.ty(value);
                let v = self.use_freg(value, FS0);
                let a = self.mem(addr, S1, ty);
                self.mach("str", [(freg(v, ty)).into(), (a).into()]);
            }
            InstData::Store { value, addr, .. } => {
                let ty = self.ty(value);
                let v = match folded_imm(func, func.inst_data(inst), self.size_optimized) {
                    Some(_) if matches!(ty, Type::I64 | Type::Ptr) => Reg::XZR,
                    Some(_) => Reg::WZR,
                    None => reg(self.use_reg(value, S0), ty),
                };
                let a = self.mem(addr, S1, ty);
                let op = match ty {
                    Type::I8 => "strb",
                    Type::I16 => "strh",
                    _ => "str",
                };
                self.mach(op, [(v).into(), (a).into()]);
            }
            InstData::AtomicLoad { ty, ordering, addr } => {
                let d = self.def_reg(result);
                let a = self.use_reg(addr, S0);
                let op = if ordering == Ordering::Relaxed {
                    "ldr"
                } else {
                    "ldar"
                };
                self.atomic(
                    op,
                    "",
                    ty,
                    [reg(d, ty).into(), Address::base(Reg::x(a)).into()],
                );
                self.def_done(result, d);
            }
            InstData::AtomicStore {
                ordering,
                value,
                addr,
            } => {
                let ty = self.ty(value);
                let v = self.use_reg(value, S0);
                let a = self.use_reg(addr, S1);
                let op = if ordering == Ordering::Relaxed {
                    "str"
                } else {
                    "stlr"
                };
                self.atomic(
                    op,
                    "",
                    ty,
                    [reg(v, ty).into(), Address::base(Reg::x(a)).into()],
                );
            }
            InstData::AtomicRmw { op, ordering, args } if self.linux => {
                self.linux_atomic(op, &args, result, inst, ordering, None)
            }
            InstData::AtomicCas {
                success,
                failure,
                weak,
                args,
            } if self.linux => self.linux_atomic(
                RmwOp::Xchg,
                &args,
                result,
                inst,
                Ordering::merge(success, failure),
                Some(weak),
            ),
            InstData::AtomicRmw { op, ordering, args } => {
                let ty = self.ty(args[1]);
                let a = self.use_reg(args[0], S0);
                // LSE has no subtract or and: add the negation, clear the
                // complement.
                let mnemonic = match op {
                    RmwOp::Sub | RmwOp::Add => "ldadd",
                    RmwOp::And => "ldclr",
                    RmwOp::Or => "ldset",
                    RmwOp::Xor => "ldeor",
                    RmwOp::Xchg => "swp",
                    RmwOp::Umin => "ldumin",
                    RmwOp::Umax => "ldumax",
                    RmwOp::Smin => "ldsmin",
                    RmwOp::Smax => "ldsmax",
                };
                let v = if let Some((_, k)) = atomic_constant(func, func.inst_data(inst)) {
                    // A constant operand has no register. Build the value
                    // the instruction takes.
                    let k = match op {
                        RmwOp::Sub => k.wrapping_neg(),
                        RmwOp::And => !k,
                        _ => k,
                    };
                    let bits = extended_constant(ty, k, false) as u64;
                    self.materialize(S1, bits, !fits_w(ty));
                    S1
                } else {
                    let v = self.use_reg(args[1], S1);
                    let prepare = match op {
                        RmwOp::Sub => Some("neg"),
                        RmwOp::And => Some("mvn"),
                        _ => None,
                    };
                    if let Some(prepare) = prepare {
                        self.mach(prepare, [(reg(S1, ty)).into(), (reg(v, ty)).into()]);
                        S1
                    } else {
                        v
                    }
                };
                // The instruction reads both operands before it writes the
                // old value, so the result may share a register with either.
                let d = self.def_reg(result);
                let order = ordering_suffix(ordering);
                let (rv, rd) = (reg(v, ty), reg(d, ty));
                self.atomic(
                    mnemonic,
                    order,
                    ty,
                    [rv.into(), rd.into(), Address::base(Reg::x(a)).into()],
                );
                self.def_done(result, d);
            }
            // LSE `cas` never fails spuriously, so a weak one is the same.
            InstData::AtomicCas {
                success,
                failure,
                args,
                ..
            } => {
                // `cas` compares with its first register and overwrites it
                // with the old value, so the expected value goes in a
                // scratch register.
                let ty = self.ty(args[1]);
                let a = self.use_reg(args[0], S0);
                let expected = self.use_reg(args[1], S1);
                self.move_gp(S2, expected, true);
                let new = self.use_reg(args[2], S1);
                let order = ordering_suffix(Ordering::merge(success, failure));
                let (rs, rt) = (reg(S2, ty), reg(new, ty));
                self.atomic(
                    "cas",
                    order,
                    ty,
                    [rs.into(), rt.into(), Address::base(Reg::x(a)).into()],
                );
                // An unused or fused flag has no location. A fused one
                // leaves the compare's flags for the next `brif`.
                let flag = self.func.inst_results(inst)[1];
                let fused = self.fused_compares.contains(&flag);
                let flag = self.defined(flag);
                // The flag compares before the old value moves out, which
                // may overwrite the expected value's register. `cas` zero
                // extends a narrow old value; the expected value's upper
                // bits are unspecified.
                if flag.is_some() || fused {
                    let expected = self.use_reg(args[1], S1);
                    let expected = self.extend(S0, expected, ty, false);
                    self.mach("cmp", [reg(S2, ty).into(), reg(expected, ty).into()]);
                }
                if flag.is_some() {
                    self.mach("cset", [Reg::w(S0).into(), "eq".into()]);
                }
                if let Some(loc) = result.and_then(|r| self.defined(r)) {
                    self.emit_move(loc, Loc::Reg(S2));
                }
                if let Some(loc) = flag {
                    self.emit_move(loc, Loc::Reg(S0));
                }
            }
            InstData::Fence { ordering } => {
                let barrier = if ordering == Ordering::Acquire {
                    Arg::Barrier(9)
                } else {
                    Arg::Barrier(11)
                };
                self.mach("dmb", [barrier]);
            }
            _ => unreachable!("not a memory access"),
        }
    }
}
