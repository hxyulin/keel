//! Emit an incoming switch replica using the original allocation and table.
use super::*;

pub(super) struct ByteFetch {
    ptr: u8,
    opcode: u8,
    moves: Vec<(Loc, Loc)>,
}

impl FunctionCompiler<'_> {
    pub(super) fn plan_byte_fetches(&mut self, uses: &[u8]) {
        for (&jump, &switch) in &self.dispatch_tails {
            if let Some((fetch, covered)) = self.byte_fetch(jump, switch, uses) {
                for inst in covered {
                    self.selection.cover(inst);
                }
                self.byte_fetches.insert(jump, fetch);
            }
        }
    }

    // A dispatch loop often passes the same byte as a switch key and as
    // an i32 for the handlers. MOVZX into the latter's register defines both.
    // Read the byte before advancing the cursor so it can stay in place.
    fn byte_fetch(&self, jump: Inst, switch: Inst, uses: &[u8]) -> Option<(ByteFetch, [Inst; 4])> {
        let f = self.func;
        let edits = &self.alloc.edits;
        let InstData::Jump { dest } = f.inst_data(jump) else {
            return None;
        };
        let InstData::Switch { arg: key, .. } = *f.inst_data(switch) else {
            return None;
        };
        if uses[key.index()] != 1
            || !matches!(self.alloc.loc(key), Some(Loc::Reg(_)))
            || edits.instruction_index(switch).is_some()
            || !edits.edge(jump, 0).is_empty()
        {
            return None;
        }
        let block = f.block_insts(f.inst_block(jump));
        let [body @ .., _] = block else { return None };
        // A folded immediate and its pointer adjustment can precede
        // the fetch if the adjustment leaves the old cursor intact.
        let (ops, adjustment) = match body {
            [head @ .., c, add]
                if self.selection.covered(*c)
                    && matches!(f.inst_data(*c), InstData::Iconst { .. })
                    && matches!(f.inst_data(*add), InstData::Binary {
                        op: BinaryOp::Ptradd, args
                    } if args[1] == f.first_result(*c)) =>
            {
                (head, Some(*add))
            }
            _ => (body, None),
        };
        let &[ref prefix @ .., inc, load, narrow, wide] = ops else {
            return None;
        };
        let covered = [inc, load, narrow, wide];
        if covered.iter().any(|&i| !self.selection.is_free(i))
            || !self.selection.is_free_with_raw_operands(f, load)
            || block[prefix.len()..]
                .iter()
                .any(|&i| edits.instruction_index(i).is_some())
        {
            return None;
        }
        let InstData::Binary {
            op: BinaryOp::Ptradd,
            args: [base, step],
        } = *f.inst_data(inc)
        else {
            return None;
        };
        let InstData::Load {
            ty: Type::I8,
            addr,
            flags,
        } = *f.inst_data(load)
        else {
            return None;
        };
        let Loc::Reg(ptr) = self.alloc.loc(f.resolve(base))? else {
            return None;
        };
        let byte = f.first_result(load);
        let extends = |i, width| {
            matches!(*f.inst_data(i),
            InstData::Convert { op: ConvertOp::Uext, ty, arg } if ty == width && f.resolve(arg) == byte)
        };
        if flags.volatile
            || !(flags.notrap || flags.trap_ub)
            || f.resolve(addr) != f.resolve(base)
            || iconst(f, step) != Some(1)
            || uses[byte.index()] != 2
            || !extends(narrow, Type::I32)
            || !extends(wide, Type::I64)
            || adjustment.is_some_and(|i| {
                self.alloc.loc(f.first_result(i)) == Some(Loc::Reg(ptr))
                    || self.selection.declared_gpr_effect(i) != Some(0)
                    || !self.selection.is_free(i)
            })
        {
            return None;
        }
        let args = [inc, narrow, wide].map(|i| f.first_result(i));
        if args.iter().any(|v| uses[v.index()] != 1) {
            return None;
        }
        let fetch = self.fetch_edge(dest, ptr, key, args)?;
        Some((fetch, covered))
    }

    // The cursor and opcode replace two parallel copies. The switch is
    // the only user of the third destination, so it can index by opcode.
    fn fetch_edge(
        &self,
        dest: &BlockCall,
        ptr: u8,
        key: Value,
        [next, small, large]: [Value; 3],
    ) -> Option<ByteFetch> {
        use regalloc::ValuePart;
        let f = self.func;

        let mut moves = Vec::new();
        let mut opcode = None;
        let mut cursor_in_place = false;
        let mut feeds_switch = false;
        for (&param, &source) in f.block_params(dest.block).iter().zip(&dest.args) {
            let Some(dst) = self.alloc.param_loc(dest.block, ValuePart::low(param)) else {
                continue;
            };
            let source = f.resolve(source);
            if source == next {
                cursor_in_place = dst == Loc::Reg(ptr);
            } else if source == small {
                let Loc::Reg(reg) = dst else { return None };
                opcode = Some(reg);
            } else if source == large {
                feeds_switch = param == key && self.alloc.loc(key) == Some(dst);
            } else {
                if self
                    .alloc
                    .param_loc(dest.block, ValuePart::high(param))
                    .is_some()
                {
                    return None;
                }
                let src = self.alloc.loc(source)?;
                // Only reorder register copies across the load. Spill addresses
                // may still be rematerialized when laying out the frame.
                if dst != src {
                    if !matches!((dst, src), (Loc::Reg(_), Loc::Reg(_))) {
                        return None;
                    }
                    moves.push((dst, src));
                }
            }
        }
        let opcode = opcode?;
        if !cursor_in_place
            || !feeds_switch
            || opcode == ptr
            || moves
                .iter()
                .any(|&(dst, _)| dst == Loc::Reg(ptr) || dst == Loc::Reg(opcode))
        {
            return None;
        }
        Some(ByteFetch { ptr, opcode, moves })
    }

    pub(super) fn emit_dispatch_tail(&mut self, jump: Inst) -> bool {
        let Some(&switch) = self.dispatch_tails.get(&jump) else {
            return false;
        };
        let InstData::Switch { arg, dests, cases } = self.func.inst_data(switch) else {
            unreachable!("planned switch");
        };
        let byte_index = self.byte_fetches.remove(&jump).map(|fetch| {
            self.parallel_copy(&fetch.moves);
            self.emit(
                Opcode::Movzx,
                [
                    asm_arg(r32(fetch.opcode)),
                    asm_arg(sized(memory(r64(fetch.ptr), 0), 8)),
                ],
            );
            self.emit(
                Opcode::Lea,
                [asm_arg(r64(fetch.ptr)), asm_arg(memory(r64(fetch.ptr), 1))],
            );
            fetch.opcode
        });
        let saved = (
            self.current_inst,
            self.allocation_index,
            self.audited_scratch,
        );
        self.current_inst = Some(switch);
        self.allocation_index = self.alloc.edits.instruction_index(switch);
        self.audited_scratch = self.selection.declared_gpr_effect(switch).is_some();
        if let Some(index) = self.allocation_index {
            self.allocation_moves(index, true);
        }
        self.switch(switch, *arg, dests, cases, true, byte_index);
        (
            self.current_inst,
            self.allocation_index,
            self.audited_scratch,
        ) = saved;
        true
    }
}
