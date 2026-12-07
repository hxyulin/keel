//! Share identical tails in RBP-framed functions after register allocation.
use crate::outlining::Groups;
use keel_asm::x86::InstructionSizer;
use keel_asm_ir::x86::{Features, Instruction, Modifier, Opcode, Operand, RegisterClass};
use keel_asm_ir::{Directive, Item, Program};
use keel_ir::fxhash::FxHashMap;
use std::cmp::Reverse;
use std::ops::Range;

use super::{asm_arg, symbol_address};

const MAX_TAIL_INSTRUCTIONS: usize = 24;
const NEAR_JUMP_BYTES: usize = 5;
const SHORT_JUMP_BYTES: usize = 2;
const MAX_BACKWARD_REL8: usize = 128;
const DIRECT_CALL_BYTES: usize = 5;

struct Tail {
    items: Range<usize>,
    bytes: usize,
}

enum Edit {
    Label(String),
    Jump(String),
    BeforeTarget {
        label: String,
        target: String,
        instructions: Vec<Instruction>,
        guard: bool,
    },
    Remove,
}

pub(super) fn merge(
    program: &mut Program,
    function: &str,
    sizer: &mut InstructionSizer,
    fallthrough: bool,
    share_calls: bool,
) {
    let minimum = if fallthrough {
        NEAR_JUMP_BYTES
    } else {
        SHORT_JUMP_BYTES
    };
    let mut groups = repeated_tails(&program.items, sizer, share_calls, minimum);
    groups.retain(|tails| tails.len() > 1);
    if groups.is_empty() {
        return;
    }
    // Insertion at the destination can increase distances. Keep using
    // the near-jump price for that form.
    let positions = (!fallthrough).then(|| upper_offsets(&program.items, sizer));
    let jump_bytes = |first: &Tail, tail: &Tail| {
        if let Some(positions) = &positions {
            let (region, start) = positions[first.items.start];
            let (other_region, end) = positions[tail.items.start];
            if region == other_region
                && end
                    .checked_sub(start)
                    .is_some_and(|distance| distance <= MAX_BACKWARD_REL8 - SHORT_JUMP_BYTES)
            {
                return SHORT_JUMP_BYTES;
            }
        }
        NEAR_JUMP_BYTES
    };
    if positions.is_some() {
        // A distant first occurrence can still leave a group of nearby copies.
        for tails in std::mem::take(&mut groups) {
            if tails[0].bytes > NEAR_JUMP_BYTES {
                groups.push(tails);
                continue;
            }
            let mut cluster = Vec::new();
            for tail in tails {
                if cluster
                    .first()
                    .is_some_and(|first| jump_bytes(first, &tail) != SHORT_JUMP_BYTES)
                {
                    if cluster.len() > 1 {
                        groups.push(std::mem::take(&mut cluster));
                    } else {
                        cluster.clear();
                    }
                }
                cluster.push(tail);
            }
            if cluster.len() > 1 {
                groups.push(cluster);
            }
        }
    }
    groups.sort_by_cached_key(|tails| {
        let (first, repetitions) = tails.split_first().expect("repeated tail");
        (
            Reverse(
                repetitions
                    .iter()
                    .map(|tail| first.bytes.saturating_sub(jump_bytes(first, tail)))
                    .sum::<usize>(),
            ),
            first.items.start,
            first.items.end,
        )
    });

    let mut occupied = vec![false; program.items.len()];
    let mut edits: FxHashMap<_, _> = FxHashMap::default();
    let mut targets: FxHashMap<_, _> = if fallthrough {
        let block_prefix = format!(".L{function}_block");
        program
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| match item {
                Item::Label(label) if label.starts_with(&block_prefix) => {
                    Some((label.as_str(), index))
                }
                _ => None,
            })
            .collect()
    } else {
        FxHashMap::default()
    };
    for tails in &mut groups {
        tails.retain(|tail| occupied[tail.items.clone()].iter().all(|used| !used));
        let [kept, replaced @ ..] = tails.as_slice() else {
            continue;
        };
        if replaced.is_empty() {
            continue;
        }
        let label = format!(".L{function}_late_tail_{}", kept.items.start);
        let terminal = kept.items.end - 1;
        // Each target can have one shared prefix that falls through. Only the
        // ordinary jumps to the target and its old fallthrough bypass it.
        // Charge a guard jump and the difference between the old short jump
        // and the replacement near jump at the kept site.
        let destination = match &program.items[terminal] {
            Item::X86Instruction(instruction)
                if fallthrough
                    && replaced.len() * (kept.bytes - NEAR_JUMP_BYTES)
                        > 2 * NEAR_JUMP_BYTES - 2 =>
            {
                branch_target(instruction)
                    .and_then(|target| targets.remove(target).map(|index| (target, index)))
            }
            _ => None,
        };
        if fallthrough && destination.is_none() {
            // Keep dispatch sites to a single jump through the shared tail.
            continue;
        }
        if let Some((target, index)) = destination {
            let instructions = program.items[kept.items.start..terminal]
                .iter()
                .filter_map(|item| match item {
                    Item::X86Instruction(instruction) => Some(instruction.clone()),
                    _ => None,
                })
                .collect();
            let guard = !program.items[..index]
                .iter()
                .rev()
                .find(|item| !matches!(item, Item::Text(comment) if comment.starts_with("\t# ")))
                .is_some_and(|item| {
                    matches!(item, Item::X86Instruction(i)
                        if matches!(i.opcode, Opcode::Ret | Opcode::Jmp | Opcode::Ud2))
                });
            edits.insert(
                index,
                Edit::BeforeTarget {
                    label: label.clone(),
                    target: target.to_owned(),
                    instructions,
                    guard,
                },
            );
        } else {
            occupied[kept.items.clone()].fill(true);
            edits.insert(kept.items.start, Edit::Label(label.clone()));
        }
        for tail in replaced.iter().chain(destination.map(|_| kept)) {
            occupied[tail.items.clone()].fill(true);
            edits.insert(tail.items.start, Edit::Jump(label.clone()));
            for (offset, item) in program.items[tail.items.clone()].iter().enumerate().skip(1) {
                if matches!(item, Item::X86Instruction(_)) {
                    edits.insert(tail.items.start + offset, Edit::Remove);
                }
            }
        }
    }
    if edits.is_empty() {
        return;
    }
    let items = std::mem::take(&mut program.items);
    program.items.reserve(items.len());
    for (index, item) in items.into_iter().enumerate() {
        match edits.remove(&index) {
            Some(Edit::Label(name)) => {
                program.label(name);
                program.items.push(item);
            }
            Some(Edit::Jump(label)) => program.x86_instruction(jump(&label)),
            Some(Edit::BeforeTarget {
                label,
                target,
                instructions,
                guard,
            }) => {
                if guard {
                    program.x86_instruction(jump(&target));
                }
                program.label(label);
                for instruction in instructions {
                    program.x86_instruction(instruction);
                }
                program.items.push(item);
            }
            Some(Edit::Remove) => {}
            None => program.items.push(item),
        }
    }
}

/// Upper bounds on displacements between instructions in the same region.
/// This merge only replaces sequences by shorter ones. A neighboring
/// branch may widen, so charge it its longest encoding.
fn upper_offsets(items: &[Item], sizer: &mut InstructionSizer) -> Vec<(usize, usize)> {
    let mut region = 0;
    let mut offset = 0;
    items
        .iter()
        .map(|item| {
            let here = (region, offset);
            match item {
                Item::X86Instruction(inst)
                    if branch_target(inst).is_some() || direct_call(inst) =>
                {
                    offset += NEAR_JUMP_BYTES
                }
                Item::X86Instruction(inst)
                    if matches!(
                        (inst.opcode, inst.operands.as_slice()),
                        (Opcode::Jcc(_), [Operand::Immediate(_)])
                    ) =>
                {
                    offset += 6
                }
                Item::X86Instruction(inst) => {
                    offset += sizer.size(inst).ok().flatten().unwrap_or(15)
                }
                Item::Label(_) | Item::Directive(Directive::Cfi(_)) => {}
                Item::Text(comment) if comment.starts_with("\t# ") => {}
                _ => {
                    region += 1;
                    offset = 0;
                }
            }
            here
        })
        .collect()
}

fn jump(label: &str) -> Instruction {
    Instruction {
        opcode: Opcode::Jmp,
        operands: vec![asm_arg(symbol_address(label, Modifier::None))],
        lock: false,
    }
}

fn repeated_tails(
    items: &[Item],
    sizer: &mut InstructionSizer,
    share_calls: bool,
    minimum_jump: usize,
) -> Vec<Vec<Tail>> {
    let mut groups: Groups<_, Vec<Tail>> = Groups::default();
    for (end, item) in items.iter().enumerate() {
        let Item::X86Instruction(terminal) = item else {
            continue;
        };
        let Some(mut bytes) = terminator_size(terminal) else {
            continue;
        };
        let (mut suffix, _) = groups.intern((None, terminal), Vec::new);
        let mut instructions = 0;
        for (start, item) in items[..end].iter().enumerate().rev() {
            let instruction = match item {
                Item::X86Instruction(instruction) => instruction,
                Item::Text(comment) if comment.starts_with("\t# ") => continue,
                _ => break,
            };
            let size = if share_calls && direct_call(instruction) {
                // Assembly recomputes the relative displacement to the
                // same symbol at the shared call site.
                DIRECT_CALL_BYTES
            } else if let Some(size) =
                symbolic_lea(instruction).and_then(|inst| sizer.size(&inst).ok().flatten())
            {
                size
            } else if can_share(instruction)
                && let Ok(Some(size)) = sizer.size(instruction)
            {
                size
            } else {
                break;
            };
            bytes += size;
            let (id, group) = groups.intern((Some(suffix), instruction), Vec::new);
            suffix = id;
            if bytes > minimum_jump {
                group.push(Tail {
                    items: start..end + 1,
                    bytes,
                });
            }
            instructions += 1;
            if instructions == MAX_TAIL_INSTRUCTIONS {
                break;
            }
        }
    }
    groups.finish()
}

pub(super) fn symbolic_lea_size(instruction: &Instruction, features: Features) -> Option<usize> {
    let concrete = symbolic_lea(instruction)?;
    keel_asm::x86::instruction_size_with_features(&concrete, features)
        .ok()
        .flatten()
}

fn symbolic_lea(instruction: &Instruction) -> Option<Instruction> {
    let (Opcode::Lea, false, [Operand::Register(dest), Operand::Memory(address)]) = (
        instruction.opcode,
        instruction.lock,
        instruction.operands.as_slice(),
    ) else {
        return None;
    };
    if dest.class != RegisterClass::Gpr
        || matches!(dest.number, 4 | 5)
        || address.index.is_some()
        || address.segment.is_some()
        || !address
            .base
            .is_some_and(|base| base.class == RegisterClass::Rip)
        || address.displacement.modifier != Modifier::None
        || address.displacement.expression.subtract.is_some()
        || address
            .displacement
            .expression
            .add
            .as_deref()
            .is_none_or(|name| name == ".")
    {
        return None;
    }
    // The assembler recomputes the displacement to the named symbol after
    // moving this instruction. Numeric RIP displacements also use disp32.
    let mut concrete = instruction.clone();
    let Operand::Memory(address) = &mut concrete.operands[1] else {
        unreachable!("matched symbolic LEA");
    };
    address.displacement = Default::default();
    Some(concrete)
}

fn direct_call(instruction: &Instruction) -> bool {
    if let (Opcode::Call, false, [Operand::Immediate(target)]) = (
        instruction.opcode,
        instruction.lock,
        instruction.operands.as_slice(),
    ) {
        matches!(target.modifier, Modifier::None | Modifier::Plt)
            && target.expression.constant == 0
            && target.expression.subtract.is_none()
            && target
                .expression
                .add
                .as_deref()
                .is_some_and(|name| name != ".")
    } else {
        false
    }
}

fn terminator_size(instruction: &Instruction) -> Option<usize> {
    if matches!(
        (instruction.opcode, instruction.operands.as_slice()),
        (Opcode::Ret, [])
    ) {
        return Some(1);
    }
    // The old jump may relax to rel8. Use its smallest encoding.
    branch_target(instruction).map(|_| SHORT_JUMP_BYTES)
}

fn branch_target(instruction: &Instruction) -> Option<&str> {
    let (Opcode::Jmp, [Operand::Immediate(target)]) =
        (instruction.opcode, instruction.operands.as_slice())
    else {
        return None;
    };
    if target.modifier != Modifier::None
        || target.expression.constant != 0
        || target.expression.subtract.is_some()
    {
        return None;
    }
    target
        .expression
        .add
        .as_deref()
        .filter(|name| name.starts_with(".L"))
}

pub(super) fn can_share(instruction: &Instruction) -> bool {
    if instruction.lock
        || instruction.operands.is_empty()
        || !matches!(
            instruction.opcode,
            Opcode::Mov
                | Opcode::Movabs
                | Opcode::Movsx
                | Opcode::Movsxd
                | Opcode::Movzx
                | Opcode::Movss
                | Opcode::Movsd
                | Opcode::Movaps
                | Opcode::Movups
                | Opcode::Movq
                | Opcode::Lea
                | Opcode::Add
                | Opcode::Sub
                | Opcode::Adc
                | Opcode::Sbb
                | Opcode::Neg
                | Opcode::Not
                | Opcode::Xor
                | Opcode::And
                | Opcode::Or
                | Opcode::Cmp
                | Opcode::Test
                | Opcode::Shl
                | Opcode::Shr
                | Opcode::Sar
                | Opcode::Inc
                | Opcode::Dec
                | Opcode::Imul
                | Opcode::Setcc(_)
                | Opcode::Cmovcc(_)
        )
    {
        return false;
    }
    // Keep the stack and frame registers unchanged throughout a shared tail.
    if matches!(instruction.operands[0], Operand::Register(r)
        if r.class == RegisterClass::Gpr && matches!(r.number, 4 | 5))
    {
        return false;
    }
    // Moving an instruction cannot change a label- or PC-relative operand.
    instruction.operands.iter().all(|operand| {
        let address = match operand {
            Operand::Register(_) => return true,
            Operand::Immediate(address) => address,
            Operand::Memory(memory) => {
                if memory
                    .base
                    .is_some_and(|reg| reg.class == RegisterClass::Rip)
                {
                    return false;
                }
                &memory.displacement
            }
        };
        address.modifier == Modifier::None
            && address.expression.add.is_none()
            && address.expression.subtract.is_none()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::x86_64::{memory, r32, r64};

    #[test]
    fn merges_three_byte_tails_within_backward_rel8_range() {
        for padding in [123, 124] {
            let original = keel_asm_ir::x86::parse_program(&format!(
                ".Lf_first:\n xor eax, eax\n ret\n.Lf_padding:\n{}.Lf_second:\n xor eax, eax\n ret",
                " nop\n".repeat(padding),
            ))
            .unwrap();
            let features = Features::default();
            let mut program = original.clone();
            merge(
                &mut program,
                "f",
                &mut InstructionSizer::new(features),
                false,
                false,
            );
            if padding == 124 {
                assert_eq!(program, original);
                continue;
            }
            let (_, report) = keel_asm::x86::Request::new(features)
                .assemble_program_with_metrics(&program)
                .unwrap();
            let branches: Vec<_> = report
                .regions
                .iter()
                .filter_map(|region| region.branch.as_ref())
                .collect();
            assert_eq!(branches.len(), 1);
            assert_eq!(branches[0].displacement_bytes, 1);
            assert_eq!(branches[0].displacement, Some(-128));
        }
    }

    #[test]
    fn merges_profitable_tails_but_keeps_interior_branch_targets() {
        let mut program = Program::new();
        for block in 0..3 {
            program.label(format!(".Lf_block{block}"));
            program.x86_instruction(Instruction {
                opcode: Opcode::Mov,
                operands: vec![asm_arg(r64(0)), asm_arg(memory(r64(5), -8))],
                lock: false,
            });
            if block == 2 {
                program.label(".Lf_mid");
            }
            program.text("\t# same IR expression\n");
            program.x86_instruction(Instruction {
                opcode: Opcode::Xor,
                operands: vec![asm_arg(r32(1)), asm_arg(r32(1))],
                lock: false,
            });
            program.x86_instruction(Instruction {
                opcode: Opcode::Jmp,
                operands: vec![asm_arg(symbol_address(".Lf_finish", Modifier::None))],
                lock: false,
            });
        }
        program.label(".Lf_finish");
        merge(
            &mut program,
            "f",
            &mut InstructionSizer::new(Default::default()),
            false,
            false,
        );
        let moves = program
            .items
            .iter()
            .filter(|item| matches!(item, Item::X86Instruction(i) if i.opcode == Opcode::Mov));
        assert_eq!(moves.count(), 2);
        assert!(program.items.windows(2).any(|pair| {
            matches!(pair, [Item::Label(name), Item::X86Instruction(i)]
                if name == ".Lf_block1" && i.opcode == Opcode::Jmp
                    && i.operands == [asm_arg(symbol_address(".Lf_late_tail_1", Modifier::None))])
        }));
        assert!(
            program
                .items
                .iter()
                .any(|item| { matches!(item, Item::Label(name) if name == ".Lf_mid") })
        );
    }

    #[test]
    fn shared_tail_falls_through_and_ordinary_arrivals_bypass_it() {
        let mut program = keel_asm_ir::x86::parse_program(
            ".Lf_block0:
                mov rax, qword ptr [rbp - 512]
                mov qword ptr [rbp - 768], rax
                jmp .Lf_block3
             .Lf_block1:
                mov rax, qword ptr [rbp - 512]
                mov qword ptr [rbp - 768], rax
                jmp .Lf_block3
             .Lf_block2:
                add rax, 5
             .Lf_block3:
                ret",
        )
        .unwrap();
        merge(
            &mut program,
            "f",
            &mut InstructionSizer::new(Default::default()),
            true,
            false,
        );
        assert_eq!(
            program,
            keel_asm_ir::x86::parse_program(
                ".Lf_block0:
                    jmp .Lf_late_tail_1
                 .Lf_block1:
                    jmp .Lf_late_tail_1
                 .Lf_block2:
                    add rax, 5
                    jmp .Lf_block3
                 .Lf_late_tail_1:
                    mov rax, qword ptr [rbp - 512]
                    mov qword ptr [rbp - 768], rax
                 .Lf_block3:
                    ret",
            )
            .unwrap()
        );
    }

    #[test]
    fn merges_only_matching_named_calls_in_an_eligible_frame() {
        let original = keel_asm_ir::x86::parse_program(
            ".Lf_block0:
                mov rdi, rbx
                call trace@PLT
                jmp .Lf_block3
             .Lf_block1:
                mov rdi, rbx
                call trace@PLT
                jmp .Lf_block3
             .Lf_block2:
                mov rdi, rbx
                call other@PLT
                jmp .Lf_block3
             .Lf_block3:
                ret",
        )
        .unwrap();
        let mut program = original.clone();
        merge(
            &mut program,
            "f",
            &mut InstructionSizer::new(Default::default()),
            false,
            false,
        );
        assert_eq!(program, original);
        merge(
            &mut program,
            "f",
            &mut InstructionSizer::new(Default::default()),
            false,
            true,
        );
        assert_eq!(
            program,
            keel_asm_ir::x86::parse_program(
                ".Lf_block0:
                 .Lf_late_tail_1:
                    mov rdi, rbx
                    call trace@PLT
                    jmp .Lf_block3
                 .Lf_block1:
                    jmp .Lf_late_tail_1
                 .Lf_block2:
                    mov rdi, rbx
                    call other@PLT
                    jmp .Lf_block3
                 .Lf_block3:
                    ret",
            )
            .unwrap()
        );
    }
}
