//! Shorten frame accesses by moving the base into the frame.
use super::{asm_arg, dwarf_register, memory, r64};
use keel_asm_ir::x86::{Instruction, Memory, Modifier, Opcode, Operand, Register, RegisterClass};
use keel_asm_ir::{Cfi, Directive, Item, Program};
use keel_ir::fxhash::FxHashMap;

const RSP: u8 = 4;
const RBP: u8 = 5;
const CFA_RSP: u8 = 7;
const CFA_RBP: u8 = 6;

fn frame_access(memory: &Memory) -> bool {
    memory.base == Some(r64(RBP))
}

fn is_rbp(register: Register) -> bool {
    register.class == RegisterClass::Gpr && register.number == RBP
}

fn anchor(instruction: &Instruction) -> bool {
    instruction.opcode == Opcode::Mov
        && instruction.operands == [Operand::Register(r64(RBP)), Operand::Register(r64(RSP))]
}

fn displacement_bytes(offset: i128) -> i128 {
    // The mod=00 encoding with RBP as a base does not encode an implicit zero.
    if (-128..=127).contains(&offset) { 1 } else { 4 }
}

/// The caller excludes explicit frame observers and user assembly. Check that
/// every remaining use of RBP is a recognized prologue, epilogue or address.
pub(super) fn shorten(program: &mut Program, frame_bytes: usize, saved: &[u8]) {
    let mut accesses = FxHashMap::<i128, i128>::default();
    let mut anchors = 0;
    let mut leaves = 0;
    let mut unwind_anchors = 0;
    for item in &program.items {
        match item {
            Item::Directive(Directive::Cfi(Cfi::DefCfaRegister(CFA_RBP))) => {
                unwind_anchors += 1;
            }
            Item::X86Instruction(instruction) if anchor(instruction) => anchors += 1,
            Item::X86Instruction(instruction) if instruction.opcode == Opcode::Leave => {
                leaves += 1;
            }
            Item::X86Instruction(instruction) => {
                for operand in &instruction.operands {
                    match operand {
                        Operand::Register(reg)
                            if *reg == r64(RBP)
                                && matches!(instruction.opcode, Opcode::Push | Opcode::Pop) => {}
                        Operand::Register(reg) if is_rbp(*reg) => return,
                        Operand::Memory(memory) => {
                            if memory.index.is_some_and(is_rbp)
                                || memory.base.is_some_and(is_rbp) && !frame_access(memory)
                            {
                                return;
                            }
                            if frame_access(memory) {
                                let displacement = &memory.displacement;
                                let expression = &displacement.expression;
                                if displacement.modifier != Modifier::None
                                    || expression.add.is_some()
                                    || expression.subtract.is_some()
                                    || !(i128::from(i32::MIN)..=i128::from(i32::MAX) - 256)
                                        .contains(&expression.constant)
                                {
                                    return;
                                }
                                *accesses.entry(expression.constant).or_default() += 1;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Item::Text(text) if !text.starts_with("\t# ") => return,
            Item::X86Source(_) => return,
            _ => {}
        }
    }
    if anchors != 1 || unwind_anchors > 1 {
        return;
    }

    let mut best = None;
    let mut savings = 7;
    for bias in (8..=frame_bytes.min(256)).step_by(8) {
        let bias = bias as i128;
        // LEA on RSP has a SIB byte. A positive displacement of 128
        // already needs disp32 when replacing LEAVE.
        let prologue = if bias <= 128 { 2 } else { 5 };
        let leave = if bias < 128 { 4 } else { 7 };
        let gain = accesses
            .iter()
            .map(|(&offset, &count)| {
                count * (displacement_bytes(offset) - displacement_bytes(offset + bias))
            })
            .sum::<i128>()
            - prologue
            - leaves * leave;
        if gain > savings {
            best = Some(bias);
            savings = gain;
        }
    }
    let Some(bias) = best else { return };
    let unwind = unwind_anchors == 1;
    let last_instruction = program
        .items
        .iter()
        .rposition(|i| matches!(i, Item::X86Instruction(_)));
    let cfa = Cfi::DefCfa {
        register: CFA_RBP,
        offset: 16 + bias as u64,
    };
    let mut items = Vec::with_capacity(program.items.len());
    let directive = |cfi| Item::Directive(Directive::Cfi(cfi));
    for (index, item) in std::mem::take(&mut program.items).into_iter().enumerate() {
        let Item::X86Instruction(mut instruction) = item else {
            items.push(
                if matches!(
                    item,
                    Item::Directive(Directive::Cfi(Cfi::DefCfaRegister(CFA_RBP)))
                ) {
                    directive(cfa.clone())
                } else {
                    item
                },
            );
            continue;
        };
        if anchor(&instruction) {
            instruction.opcode = Opcode::Lea;
            instruction.operands[1] = asm_arg(memory(r64(RSP), -bias));
        } else {
            for operand in &mut instruction.operands {
                if let Operand::Memory(memory) = operand
                    && frame_access(memory)
                {
                    memory.displacement.expression.constant += bias;
                }
            }
        }
        if instruction.opcode == Opcode::Leave {
            items.push(Item::X86Instruction(Instruction {
                opcode: Opcode::Lea,
                operands: vec![asm_arg(r64(RSP)), asm_arg(memory(r64(RBP), bias))],
                lock: false,
            }));
            instruction.opcode = Opcode::Pop;
            instruction.operands = vec![asm_arg(r64(RBP))];
        }
        let popped = match (&instruction.opcode, instruction.operands.as_slice()) {
            (Opcode::Pop, [Operand::Register(reg)]) => Some(reg.number),
            _ => None,
        };
        let ret = instruction.opcode == Opcode::Ret;
        items.push(Item::X86Instruction(instruction));
        if unwind {
            if let Some(reg) = popped {
                if reg == RBP {
                    items.push(directive(Cfi::DefCfa {
                        register: CFA_RSP,
                        offset: 8,
                    }));
                }
                if reg == RBP || saved.contains(&reg) {
                    items.push(directive(Cfi::Restore(dwarf_register(reg))));
                }
            }
            if ret && last_instruction != Some(index) {
                items.push(directive(cfa.clone()));
                items.push(directive(Cfi::Offset {
                    register: CFA_RBP,
                    offset: -16,
                }));
                for (index, &reg) in saved.iter().enumerate() {
                    items.push(directive(Cfi::Offset {
                        register: dwarf_register(reg),
                        offset: -(24 + 8 * index as i64),
                    }));
                }
            }
        }
    }
    program.items = items;
}
