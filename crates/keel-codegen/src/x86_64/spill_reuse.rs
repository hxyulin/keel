//! Reuse scalar register copies and reloads from private spill homes.
use keel_asm::x86::InstructionSizer;
use keel_asm_ir::x86::{Instruction, Memory, Modifier, Opcode, Operand, Register, RegisterClass};
use keel_asm_ir::{Item, Program};
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{Function, InstData};

use super::gpr;

#[derive(Clone, Copy)]
pub(super) struct Frame {
    pub rbp_to_rsp: Option<i128>,
    pub start: i128,
    pub end: i128,
    pub rsp_relative: bool,
}

/// An address in the fixed frame and an exact access width.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Slot {
    offset: i128,
    bytes: i128,
}

impl Frame {
    fn address(self, memory: &Memory) -> Option<Slot> {
        let displacement = &memory.displacement;
        if memory.index.is_some()
            || memory.segment.is_some()
            || displacement.modifier != Modifier::None
            || displacement.expression.add.is_some()
            || displacement.expression.subtract.is_some()
            || memory.width == 0
            || !memory.width.is_multiple_of(8)
        {
            return None;
        }
        let base = memory.base?;
        let from_base = match base {
            Register {
                class: RegisterClass::Gpr,
                number: 5,
                width: 64,
                ..
            } => self.rbp_to_rsp?,
            Register {
                class: RegisterClass::Gpr,
                number: 4,
                width: 64,
                ..
            } if self.rsp_relative => 0,
            _ => return None,
        };
        Some(Slot {
            offset: from_base.checked_add(displacement.expression.constant)?,
            bytes: i128::from(memory.width / 8),
        })
    }

    fn spill(self, memory: &Memory) -> Option<Slot> {
        let slot = self.address(memory)?;
        (slot.offset >= self.start && slot.offset.checked_add(slot.bytes)? <= self.end)
            .then_some(slot)
    }

    /// Whether an instruction computes an address inside the spill homes.
    fn address_taken(self, program: &Program) -> bool {
        program.items.iter().any(|item| {
            let Item::X86Instruction(instruction) = item else {
                return false;
            };
            instruction.opcode == Opcode::Lea
                && instruction.operands.iter().any(|operand| {
                    let Operand::Memory(memory) = operand else {
                        return false;
                    };
                    let byte = Memory {
                        width: 8,
                        index: None,
                        ..memory.clone()
                    };
                    self.spill(&byte).is_some()
                })
        })
    }
}

fn memory_uses_stack(memory: &Memory) -> bool {
    [memory.base, memory.index]
        .into_iter()
        .flatten()
        .any(|register| matches!(register.number, 4 | 5))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Value {
    /// Identifies the source of the low 32 bits. A 32-bit copy keeps that
    /// identity but changes any unknown upper bits to zero.
    low: usize,
    zero_extended: bool,
}

impl Value {
    fn matches(self, other: Self, width: u16) -> bool {
        self.low == other.low && (width == 32 || self.zero_extended == other.zero_extended)
    }
}

/// Whether code can reach each label, in item order, other than by falling
/// into it. Tables, landing pads and assembly branches name their targets
/// outside instruction operands, so `func` supplies those.
fn joins(program: &Program, func: &Function) -> Vec<bool> {
    let tables: Vec<String> = func
        .blocks()
        .filter_map(|block| func.block_insts(block).last())
        .map(|&inst| func.inst_data(inst))
        .filter(|data| !matches!(data, InstData::Jump { .. } | InstData::Brif { .. }))
        .flat_map(InstData::branch_dests)
        .map(|dest| crate::text::block_label(".L", &func.name, dest.block))
        .collect();
    let mut targets: FxHashSet<&str> = tables.iter().map(String::as_str).collect();
    for item in &program.items {
        let Item::X86Instruction(instruction) = item else {
            continue;
        };
        for operand in &instruction.operands {
            let expression = match operand {
                Operand::Immediate(address) => &address.expression,
                Operand::Memory(memory) => &memory.displacement.expression,
                Operand::Register(_) => continue,
            };
            targets.extend(
                [&expression.add, &expression.subtract]
                    .into_iter()
                    .filter_map(|name| name.as_deref()),
            );
        }
    }
    program
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Label(label) => {
                Some(!label.starts_with(".L") || targets.contains(label.as_str()))
            }
            _ => None,
        })
        .collect()
}

pub(super) fn shorten(
    program: &mut Program,
    func: &Function,
    frame: Option<Frame>,
    sizer: &mut InstructionSizer,
) {
    let mut joins = joins(program, func).into_iter();
    let incoming = std::array::from_fn(|low| Value {
        low,
        zero_extended: false,
    });
    let mut registers = incoming;
    let mut slots = FxHashMap::<Slot, Value>::default();
    let mut identity = registers.len();
    // A store through a pointer cannot write a spill home, unless the emitter
    // itself took the address of one.
    let private = frame.is_some_and(|frame| !frame.address_taken(program));
    program.items.retain_mut(|item| {
        identity += 1;
        let instruction = match item {
            Item::X86Instruction(instruction) if !instruction.lock => instruction,
            Item::Text(text) if text.starts_with("\t# ") => return true,
            Item::Label(_) if joins.next() == Some(false) => return true,
            _ => {
                registers = incoming;
                slots.clear();
                return true;
            }
        };
        let [dst, tail @ ..] = instruction.operands.as_slice() else {
            registers = incoming;
            slots.clear();
            return true;
        };
        let opcode = instruction.opcode;
        // The code after an untaken branch is reachable only through it,
        // unless a label that is a join follows.
        if matches!(opcode, Opcode::Jcc(_)) {
            return true;
        }
        if matches!(opcode, Opcode::Cmp | Opcode::Test) {
            if let Some(index) = instruction
                .operands
                .iter()
                .position(|operand| matches!(operand, Operand::Memory(_)))
            {
                replace_read(instruction, index, frame, sizer, &slots, &registers);
            }
            return true;
        }
        if !explicit_destination(opcode, tail.len()) {
            registers = incoming;
            slots.clear();
            return true;
        }
        if let Operand::Memory(dst) = dst {
            let store = match (opcode, tail) {
                (Opcode::Mov, [Operand::Register(src)])
                    if whole_register(*src) && src.width == dst.width =>
                {
                    frame
                        .and_then(|frame| frame.spill(dst))
                        .map(|slot| (slot, registers[usize::from(src.number)]))
                }
                _ => None,
            };
            if let Some((slot, value)) = store
                && slots
                    .get(&slot)
                    .is_some_and(|stored| value.matches(*stored, dst.width))
            {
                return false;
            }
            if !slots.is_empty() {
                if let Some(written) = frame.and_then(|frame| frame.address(dst)) {
                    slots.retain(|slot, _| {
                        slot.offset + slot.bytes <= written.offset
                            || written
                                .offset
                                .checked_add(written.bytes)
                                .is_some_and(|end| end <= slot.offset)
                    });
                } else if !private || memory_uses_stack(dst) {
                    slots.clear();
                }
            }
            if let Some((slot, value)) = store {
                slots.insert(slot, value);
            }
            return true;
        }
        let Operand::Register(dst) = dst else {
            registers = incoming;
            slots.clear();
            return true;
        };
        if dst.class != RegisterClass::Gpr {
            return true;
        }
        let number = usize::from(if dst.high_byte {
            dst.number - 4
        } else {
            dst.number
        });
        if number == 4 || (number == 5 && frame.is_none_or(|frame| frame.rbp_to_rsp.is_some())) {
            registers[number] = Value {
                low: identity,
                zero_extended: false,
            };
            slots.clear();
            return true;
        }
        let width = dst.width;
        let mut value = Value {
            low: identity,
            zero_extended: false,
        };
        if opcode == Opcode::Mov && whole_register(*dst) {
            match tail {
                [Operand::Register(src)] if whole_register(*src) && src.width == width => {
                    value = registers[usize::from(src.number)];
                    if registers[number].matches(value, width)
                        && (width == 64 || registers[number].zero_extended)
                    {
                        return false;
                    }
                }
                [Operand::Memory(src)] if src.width == width => {
                    if let Some(slot) = frame.and_then(|frame| frame.spill(src)) {
                        if let Some(known) = slots.get(&slot).copied() {
                            value = known;
                            if registers[number].matches(value, width)
                                && (width == 64 || registers[number].zero_extended)
                            {
                                return false;
                            }
                            replace_operand(instruction, 1, sizer, &registers, width, value);
                        } else {
                            slots.insert(slot, value);
                        }
                    }
                }
                _ => {}
            }
        } else if matches!(
            opcode,
            Opcode::Add
                | Opcode::Adc
                | Opcode::Sub
                | Opcode::Sbb
                | Opcode::And
                | Opcode::Or
                | Opcode::Xor
                | Opcode::Cmovcc(_)
                | Opcode::Imul
                | Opcode::Movsxd
        ) && matches!(tail.first(), Some(Operand::Memory(_)))
        {
            replace_read(instruction, 1, frame, sizer, &slots, &registers);
        }
        value.zero_extended |= width == 32
            && !matches!(
                opcode,
                Opcode::Shl
                    | Opcode::Shr
                    | Opcode::Sar
                    | Opcode::Rol
                    | Opcode::Ror
                    | Opcode::Cmovcc(_)
            );
        registers[number] = value;
        true
    });
}

fn whole_register(reg: Register) -> bool {
    reg.class == RegisterClass::Gpr && matches!(reg.width, 32 | 64)
}

fn explicit_destination(opcode: Opcode, sources: usize) -> bool {
    matches!(
        opcode,
        Opcode::Mov
            | Opcode::Movabs
            | Opcode::Movsx
            | Opcode::Movsxd
            | Opcode::Movzx
            | Opcode::Lea
            | Opcode::Add
            | Opcode::Adc
            | Opcode::Sub
            | Opcode::Sbb
            | Opcode::And
            | Opcode::Or
            | Opcode::Xor
            | Opcode::Shl
            | Opcode::Shr
            | Opcode::Sar
            | Opcode::Rol
            | Opcode::Ror
            | Opcode::Inc
            | Opcode::Dec
            | Opcode::Neg
            | Opcode::Not
            | Opcode::Setcc(_)
            | Opcode::Cmovcc(_)
    ) || (opcode == Opcode::Imul && sources != 0)
}

fn replace_read(
    instruction: &mut Instruction,
    index: usize,
    frame: Option<Frame>,
    sizer: &mut InstructionSizer,
    slots: &FxHashMap<Slot, Value>,
    registers: &[Value; 16],
) {
    if let Operand::Memory(memory) = &instruction.operands[index]
        && matches!(memory.width, 32 | 64)
        && let Some(slot) = frame.and_then(|frame| frame.spill(memory))
        && let Some(&value) = slots.get(&slot)
    {
        replace_operand(instruction, index, sizer, registers, memory.width, value);
    }
}

fn replace_operand(
    instruction: &mut Instruction,
    index: usize,
    sizer: &mut InstructionSizer,
    registers: &[Value; 16],
    width: u16,
    value: Value,
) {
    let Some(first) = registers
        .iter()
        .position(|register| register.matches(value, width))
    else {
        return;
    };
    // Registers 0–7 can avoid a REX prefix on the 32-bit copy.
    let operand = Operand::Register(gpr(first as u8, width));
    let Ok(previous) = sizer.size(instruction) else {
        return;
    };
    let original = std::mem::replace(&mut instruction.operands[index], operand);
    if !sizer
        .size(instruction)
        .is_ok_and(|current| current < previous)
    {
        instruction.operands[index] = original;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_asm_ir::x86::parse_program;

    fn check(input: &str, expected: &str) {
        let mut program = parse_program(input).unwrap();
        shorten(
            &mut program,
            &Function::new("f", keel_ir::Signature::new(&[], &[])),
            Some(Frame {
                rbp_to_rsp: Some(160),
                start: 16,
                end: 48,
                rsp_relative: true,
            }),
            &mut InstructionSizer::new(Default::default()),
        );
        assert_eq!(program, parse_program(expected).unwrap());
    }

    #[test]
    fn forwards_spill_values_and_reuses_zero_extension() {
        check(
            concat!(
                "mov dword ptr [rbp - 136], eax\nmov rdx, rax\n",
                "mov eax, dword ptr [rsp + 24]\nmov eax, edx\nmov ecx, dword ptr [rsp + 24]\n",
                "mov rdx, rdx\nmov r8, rdx\nmov r8, rdx",
            ),
            "mov dword ptr [rbp - 136], eax\nmov rdx, rax\nmov eax, eax\nmov ecx, eax\nmov r8, rdx",
        );
        check(
            "mov rax, qword ptr [rbp - 136]\ncmp rdx, 7\nmov rax, qword ptr [rsp + 24]",
            "mov rax, qword ptr [rbp - 136]\ncmp rdx, 7",
        );
    }

    #[test]
    fn respects_aliases_partial_writes_and_boundaries() {
        let input = concat!(
            "mov qword ptr [rbp - 136], rax\nmov dword ptr [rsp + 28], edx\n",
            "mov rcx, qword ptr [rsp + 24]\nmov ch, 0\nmov rdx, qword ptr [rsp + 24]\n",
            "mov qword ptr [rbp + 8*rsi], rax\nmov rcx, qword ptr [rsp + 24]\n",
            "call f\nmov rcx, qword ptr [rsp + 24]\n.Ljoin:\nmov rcx, qword ptr [rsp + 24]\n",
            "jne .Ljoin\nmov qword ptr [rbp - 8], rax\nmov rcx, qword ptr [rbp - 8]\nmov ecx, ecx",
        );
        check(input, input);
    }

    #[test]
    fn forwards_private_slots_to_alu_operands_and_skips_repeated_stores() {
        check(
            concat!(
                "mov qword ptr [rbp - 136], rax\ntest qword ptr [rsp + 24], 1024\n",
                "mov qword ptr [rsp + 24], rax\nadd rcx, qword ptr [rsp + 24]\n",
                "cmp qword ptr [rbp - 136], rdx\nadd qword ptr [rsp + 24], 1\n",
                "cmp qword ptr [rbp - 136], rdx",
            ),
            concat!(
                "mov qword ptr [rbp - 136], rax\ntest rax, 1024\nadd rcx, rax\n",
                "cmp rax, rdx\nadd qword ptr [rsp + 24], 1\ncmp qword ptr [rbp - 136], rdx",
            ),
        );
    }

    #[test]
    fn keeps_homes_across_pointer_stores_and_untaken_branches() {
        let entry = concat!(
            "mov qword ptr [rbp - 136], rax\nmov dword ptr [rsi + 428], ecx\n",
            "cmp ecx, 0\njle .Lcold\n",
        );
        check(
            &format!(
                "{entry}mov rdx, qword ptr [rbp - 136]\njne .Lcold\n.Lnext:\nmov rax, qword ptr [rsp + 24]"
            ),
            &format!("{entry}mov rdx, rax\njne .Lcold\n.Lnext:"),
        );
        // An unconditional jump ends the path.
        let jump = format!("{entry}jmp .Lcold\nmov rdx, qword ptr [rbp - 136]");
        check(&jump, &jump);
        // The pointer may be the home's own address.
        let taken = concat!(
            "lea rsi, [rsp + 24]\nmov qword ptr [rbp - 136], rax\n",
            "mov qword ptr [rsi], rcx\nmov rdx, qword ptr [rbp - 136]",
        );
        check(taken, taken);
    }
}
