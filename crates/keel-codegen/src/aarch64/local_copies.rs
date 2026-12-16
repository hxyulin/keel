//! Removes register copies inside a block after allocation.
//!
//! The allocator gives each value one register. A value defined and last used
//! in one block can often live in the register a copy would move it to or from:
//! a call argument or result, a block parameter, or the source of a conversion
//! that keeps the bits. The register must hold nothing else from the definition
//! to the last use. The block alone shows this, because the copy overwrites the
//! register or the call clobbers it.
use super::*;
use crate::regalloc::{AllocationInput, OperandKind, ValuePart};

/// What happens at one instruction, in order. A copy that the allocator put
/// before the instruction, such as a reload, writes its register before the
/// instruction reads its operands.
#[derive(Clone, Copy)]
enum Step {
    Before,
    Read,
    Clobber,
    Write,
    After,
}

const STEPS: u32 = 8;

/// Orders the steps of a block. Instruction 0 is the block's entry, which
/// writes the parameters, and `insts[i]` is instruction `i + 1`.
fn position(instruction: u32, step: Step) -> u32 {
    instruction * STEPS + step as u32
}

/// The instruction of a position.
fn instruction(insts: &[Inst], at: u32) -> Option<Inst> {
    (at >= STEPS).then(|| insts[(at / STEPS) as usize - 1])
}

/// The definition and last use of a value, when one block holds every use.
#[derive(Clone, Copy)]
struct Span {
    block: u32,
    def: u32,
    last: u32,
}

const ELSEWHERE: u32 = u32::MAX;

#[derive(Clone, Copy)]
struct Event {
    at: u32,
    write: bool,
    /// Part of a copy the allocator inserted.
    transfer: bool,
}

/// What one block does to the general registers, in order.
#[derive(Default)]
struct Registers {
    events: [Vec<Event>; 32],
    /// The registers with events.
    used: u32,
    /// The last use of the values moved into each register.
    moved_until: [u32; 32],
    /// Positions that overwrite x0-x7, and whether they also overwrite x9-x15.
    clobbers: Vec<(u32, bool)>,
    reserved: u64,
}

impl Registers {
    fn clear(&mut self) {
        while self.used != 0 {
            let r = self.used.trailing_zeros() as usize;
            self.used &= self.used - 1;
            self.events[r].clear();
        }
        self.moved_until = [0; 32];
        self.clobbers.clear();
    }

    /// Records an event. Those of one register come in order.
    fn touch(&mut self, loc: Option<Loc>, at: u32, write: bool, transfer: bool) {
        if let Some(Loc::Reg(r)) = loc {
            self.used |= 1 << r;
            self.events[usize::from(r)].push(Event {
                at,
                write,
                transfer,
            });
        }
    }

    fn transfer(&mut self, at: u32, (dst, src): (Loc, Loc)) {
        self.touch(Some(src), at, false, true);
        self.touch(Some(dst), at, true, true);
    }

    /// The events from the definition to the last use, with both ends.
    fn during(&self, register: u8, span: Span) -> impl Iterator<Item = &Event> {
        let events = &self.events[usize::from(register)];
        events[events.partition_point(|event| event.at < span.def)..]
            .iter()
            .take_while(move |event| event.at <= span.last)
    }

    fn clobbered(&self, register: u8, span: Span) -> bool {
        let start = self.clobbers.partition_point(|&(at, _)| at <= span.def);
        register < 16
            && self.clobbers[start..]
                .iter()
                .take_while(|&&(at, _)| at < span.last)
                .any(|&(_, call)| call || register < 8)
    }

    /// Whether `register` holds nothing else from the definition to the last
    /// use.
    fn free(&self, register: u8, span: Span) -> bool {
        self.moved_until[usize::from(register)] <= span.def
            && !self.clobbered(register, span)
            && self.during(register, span).next().is_none()
    }

    /// Whether `register` keeps its contents from the definition to the last use.
    fn unchanged(&self, register: u8, span: Span) -> bool {
        !self.clobbered(register, span)
            && !self
                .during(register, span)
                .any(|event| event.write && event.at != span.def)
    }
}

pub(super) struct LocalCopies<'a> {
    pub input: &'a AllocationInput<'a>,
    pub param_locs: &'a [ArgLoc],
    pub call_layouts: &'a HashMap<Inst, abi::CallLayout>,
    pub target: crate::fold::NarrowTarget,
}

impl LocalCopies<'_> {
    pub fn remove(&self, alloc: &mut Allocation) {
        let func = self.input.func;
        let selection = &self.input.selection;
        let nowhere = Span {
            block: ELSEWHERE,
            def: 0,
            last: 0,
        };
        let mut spans = vec![nowhere; func.num_values()];
        // Each instruction's operands, then its results.
        let mut operands = Vec::new();
        let mut ends = Vec::new();
        for &block in &alloc.order {
            let home = block.index() as u32;
            let defined = |at| Span {
                block: home,
                def: position(at, Step::Write),
                last: position(at, Step::Write),
            };
            for &param in func.block_params(block) {
                spans[param.index()] = defined(0);
            }
            for (&inst, at) in func.block_insts(block).iter().zip(1..) {
                selection.for_each_operand(func, inst, |value| {
                    let span = &mut spans[value.index()];
                    if span.block == home {
                        span.last = position(at, Step::Read);
                    } else {
                        span.block = ELSEWHERE;
                    }
                    operands.push(value);
                });
                let uses = operands.len();
                if !selection.covered(inst) {
                    for &value in func.inst_results(inst) {
                        spans[value.index()] = defined(at);
                        operands.push(value);
                    }
                }
                // An invoke reads its edge arguments after the call.
                if let InstData::Invoke { dests, .. } = func.inst_data(inst) {
                    for &arg in dests.iter().flat_map(|dest| &dest.args) {
                        spans[func.resolve(arg).index()] = nowhere;
                    }
                }
                ends.push((uses, operands.len()));
            }
        }
        // Values with another location at some instruction stay where they are.
        alloc.edits.for_each_binding(|part, _| {
            spans[part.value.index()] = nowhere;
        });
        let (mut operand, mut first) = (0, 0);
        let mut registers = Registers::default();
        let order = std::mem::take(&mut alloc.order);
        for &block in &order {
            registers.clear();
            registers.reserved = alloc
                .edits
                .block_gpr_reservations
                .get(&block)
                .copied()
                .unwrap_or(0);
            for &param in func.block_params(block) {
                for part in [ValuePart::low(param), ValuePart::high(param)] {
                    registers.touch(
                        alloc.param_loc(block, part),
                        position(0, Step::Write),
                        true,
                        false,
                    );
                }
            }
            let insts = func.block_insts(block);
            for ((&inst, at), &(uses, defs)) in insts.iter().zip(1..).zip(&ends[first..]) {
                let index = alloc.edits.instruction_index(inst);
                if let Some(index) = index {
                    for &pair in &alloc.edits.instruction(index).before {
                        registers.transfer(position(at, Step::Before), pair);
                    }
                }
                let mut wide = false;
                for (k, &value) in operands.iter().enumerate().take(defs).skip(operand) {
                    let write = k >= uses;
                    let (kind, step) = if write {
                        (OperandKind::Def, Step::Write)
                    } else {
                        (OperandKind::Use, Step::Read)
                    };
                    let at = position(at, step);
                    let low = alloc.operand_loc(index, ValuePart::low(value), kind);
                    registers.touch(low, at, write, false);
                    if func.value_type(value) == Type::I128 {
                        wide = true;
                        let high = alloc.operand_loc(index, ValuePart::high(value), kind);
                        registers.touch(high, at, write, false);
                    }
                }
                operand = defs;
                // No operand or result is in a register the effect names.
                let mut fixed = selection.gpr_effect(inst);
                while fixed != 0 {
                    let register = fixed.trailing_zeros() as u8;
                    fixed &= fixed - 1;
                    let at = position(at, Step::Clobber);
                    registers.touch(Some(Loc::Reg(register)), at, true, false);
                }
                if let Some(index) = index {
                    for &pair in &alloc.edits.instruction(index).after {
                        registers.transfer(position(at, Step::After), pair);
                    }
                }
                if !alloc.edits.is_empty() {
                    for edge in 0..func.inst_data(inst).branch_dests().len() {
                        for &pair in alloc.edits.edge(inst, edge) {
                            registers.transfer(position(at, Step::After), pair);
                        }
                    }
                }
                if self.is_call(inst) {
                    registers.clobbers.push((position(at, Step::Clobber), true));
                } else if wide || self.scratch_atomic(inst) {
                    registers
                        .clobbers
                        .push((position(at, Step::Clobber), false));
                }
            }
            first += insts.len();
            if Some(block) == func.entry_block() {
                for (&param, loc) in func.block_params(block).iter().zip(self.param_locs) {
                    if let ArgLoc::Value(Slot::Reg(Loc::Reg(r))) = *loc {
                        self.place(alloc, &mut registers, &spans, insts, param, Some(r));
                    }
                }
            }
            for &inst in insts {
                if let [result] = *func.inst_results(inst)
                    && !selection.covered(inst)
                {
                    let register = plain_call(func.inst_data(inst)).then_some(0);
                    self.place(alloc, &mut registers, &spans, insts, result, register);
                }
            }
        }
        alloc.order = order;
    }

    fn is_call(&self, inst: Inst) -> bool {
        (self.input.is_call)(self.input.func.inst_data(inst))
    }

    /// Whether `inst` is an atomic access that works in x0-x7.
    fn scratch_atomic(&self, inst: Inst) -> bool {
        !self.input.selection.inline_atomics && atomic(self.input.func.inst_data(inst))
    }

    /// Gives `value` a register that saves a copy, if one is free.
    /// `incoming` is the ABI register that its definition fills.
    fn place(
        &self,
        alloc: &mut Allocation,
        registers: &mut Registers,
        spans: &[Span],
        insts: &[Inst],
        value: Value,
        incoming: Option<u8>,
    ) {
        let span = spans[value.index()];
        let Some(Loc::Reg(from)) = alloc.loc(value) else {
            return;
        };
        if span.block == ELSEWHERE || self.input.func.value_type(value) == Type::I128 {
            return;
        }
        if span.last == span.def {
            // Nothing reads the value, so its register does not matter.
            if let Some(r) = incoming {
                alloc.locs[0][value.index()] = Some(Loc::Reg(r));
            }
            return;
        }
        if registers.during(from, span).any(|event| event.transfer) {
            return;
        }
        let definition = instruction(insts, span.def);
        let last = instruction(insts, span.last).expect("an instruction reads the value");
        let allowed = |r| {
            registers.reserved & (1u64 << r) == 0
                && (r >= 8
                    || (definition.is_none_or(|inst| !self.opaque(inst))
                        && !self.opaque(last)
                        && !self.read_late(last, value)))
        };
        let source = definition
            .and_then(|inst| self.same_bits(alloc, inst))
            .filter(|&r| registers.unchanged(r, span) && allowed(r));
        // An extension of a value that is already extended only passes it on,
        // to where the last use of its result copies that.
        let passed = || {
            let InstData::Convert {
                op: ConvertOp::Uext,
                ..
            } = self.input.func.inst_data(last)
            else {
                return None;
            };
            self.same_bits(alloc, last)?;
            let result = self.input.func.first_result(last);
            let next = spans[result.index()];
            (next.block == span.block && next.last > next.def)
                .then(|| self.outgoing(alloc, instruction(insts, next.last)?, result))
                .flatten()
                .filter(|&r| registers.free(r, next))
        };
        let target = source.or_else(|| {
            [incoming, passed(), self.outgoing(alloc, last, value)]
                .into_iter()
                .flatten()
                .find(|&r| r == from || (registers.free(r, span) && allowed(r)))
        });
        if let Some(target) = target
            && target != from
        {
            alloc.locs[0][value.index()] = Some(Loc::Reg(target));
            let until = &mut registers.moved_until[usize::from(target)];
            *until = span.last.max(*until);
        }
    }

    /// Whether `inst` uses x0-x7 as working registers around its operands.
    fn opaque(&self, inst: Inst) -> bool {
        let func = self.input.func;
        let data = func.inst_data(inst);
        let copies = matches!(
            data,
            InstData::Intrinsic {
                id: Intrinsic::Memcpy | Intrinsic::Memmove | Intrinsic::Memset | Intrinsic::Memcmp,
                ..
            }
        );
        let wide = |value: &Value| func.value_type(*value) == Type::I128;
        let mut opaque = self.scratch_atomic(inst)
            || self.input.selection.gpr_effect(inst) != 0
            || (self.is_call(inst) && !plain_call(data) && !copies)
            || func.inst_results(inst).iter().any(wide);
        self.input
            .selection
            .for_each_operand(func, inst, |value| opaque |= wide(&value));
        opaque
    }

    /// Whether a call reads `value` after it fills the argument registers.
    fn read_late(&self, inst: Inst, value: Value) -> bool {
        let func = self.input.func;
        let callee = match func.inst_data(inst) {
            InstData::CallIndirect { callee, .. } | InstData::ReturnCallIndirect { callee, .. } => {
                func.resolve(*callee) == value
            }
            _ => false,
        };
        callee
            || lowering::call_operands(func, inst).is_some_and(|(args, sig)| {
                args.iter().enumerate().any(|(i, &arg)| {
                    func.resolve(arg) == value
                        && args
                            .abi(i)
                            .or_else(|| sig.params.get(i))
                            .is_some_and(|param| param.layout().is_some())
                })
            })
    }

    /// The source register of a conversion whose result has the same bits.
    fn same_bits(&self, alloc: &Allocation, inst: Inst) -> Option<u8> {
        let func = self.input.func;
        let selection = &self.input.selection;
        let InstData::Convert { op, arg, .. } = *func.inst_data(inst) else {
            return None;
        };
        let arg = func.resolve(arg);
        let same = match op {
            ConvertOp::Trunc | ConvertOp::PtrToInt | ConvertOp::IntToPtr => {
                func.value_type(arg) != Type::I128
            }
            ConvertOp::Uext => {
                let to = func.value_type(func.first_result(inst));
                crate::fold::same_bits_extended(func, selection, alloc, arg, to, self.target)
            }
            _ => false,
        };
        match alloc.loc(arg) {
            Some(Loc::Reg(r))
                if same
                    && selection.is_free(inst)
                    && alloc.edits.instruction_index(inst).is_none() =>
            {
                Some(r)
            }
            _ => None,
        }
    }

    /// The register that `inst` copies its operand `value` to.
    fn outgoing(&self, alloc: &Allocation, inst: Inst, value: Value) -> Option<u8> {
        let func = self.input.func;
        let is = |&arg: &Value| func.resolve(arg) == value;
        match func.inst_data(inst) {
            InstData::Return { args } => (args.len() == 1).then_some(0),
            InstData::Jump { dest } => {
                let param = func.block_params(dest.block)[dest.args.iter().position(is)?];
                match alloc.param_loc(dest.block, ValuePart::low(param)) {
                    Some(Loc::Reg(r)) => Some(r),
                    _ => None,
                }
            }
            InstData::Convert { .. } => {
                self.same_bits(alloc, inst)?;
                match alloc.loc(func.first_result(inst)) {
                    Some(Loc::Reg(r)) => Some(r),
                    _ => None,
                }
            }
            InstData::Intrinsic { args, .. } if self.is_call(inst) => {
                args.iter().position(is).map(|k| k as u8)
            }
            data => {
                let args = data.call_args()?;
                let k = args.iter().position(is)?;
                if let Some(layout) = self.call_layouts.get(&inst) {
                    return match layout.locations[k] {
                        ArgLoc::Value(Slot::Reg(Loc::Reg(r))) => Some(r),
                        _ => None,
                    };
                }
                // Calls without a stored layout pass named scalars.
                let mut register = 0;
                for &arg in &args[..k] {
                    match func.value_type(func.resolve(arg)) {
                        Type::I128 => return None,
                        ty if ty.is_float() || ty.is_vector() => {}
                        _ => register += 1,
                    }
                }
                (register < 8).then_some(register)
            }
        }
    }
}

fn plain_call(data: &InstData) -> bool {
    matches!(
        data,
        InstData::Call { .. } | InstData::CallIndirect { .. } | InstData::Invoke { .. }
    )
}

fn atomic(data: &InstData) -> bool {
    matches!(
        data,
        InstData::AtomicLoad { .. }
            | InstData::AtomicStore { .. }
            | InstData::AtomicRmw { .. }
            | InstData::AtomicCas { .. }
    )
}
