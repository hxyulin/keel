//! Narrow local relative offsets once the function's layout is known.
use keel_asm_ir::x86::{Modifier, Opcode, Operand};
use keel_asm_ir::{Directive, Item, Program};
use keel_ir::fxhash::{FxHashMap, FxHashSet};

use super::{indexed, offset_memory, r32, r64, rip, sized, symbol_memory};

const MAX_INSTRUCTION_BYTES: usize = 15;

pub(super) fn shorten(program: &mut Program, tables: &[String]) {
    if tables.is_empty() {
        return;
    }
    let tables: FxHashSet<_> = tables.iter().map(String::as_str).collect();
    let mut labels = FxHashMap::default();
    let mut loads = FxHashMap::default();
    let mut offset = 0;
    // Bound the distance in either direction, including alignment padding
    // and any branches that widen as instructions and tables shrink. Module
    // outlining can subsequently replace instructions by a shorter call.
    for (index, item) in program.items.iter().enumerate() {
        match item {
            Item::X86Instruction(instruction) => {
                if let (Opcode::Lea, [Operand::Register(dest), Operand::Memory(address)]) =
                    (instruction.opcode, instruction.operands.as_slice())
                    && let Some(label) = &address.displacement.expression.add
                    && tables.contains(label.as_str())
                    && *dest == r64(1)
                    && *address == symbol_memory(rip(), label, Modifier::None)
                    && loads.insert(label.as_str(), index).is_some()
                {
                    return;
                }
                offset += MAX_INSTRUCTION_BYTES;
            }
            Item::Label(label) => {
                labels.insert(label.as_str(), (index, offset));
            }
            Item::Directive(Directive::Integer { width, .. }) => offset += usize::from(*width),
            Item::Directive(Directive::Bytes(bytes)) => offset += bytes.len(),
            Item::Directive(Directive::Align(power)) if *power <= 30 => {
                offset += (1usize << power) - 1;
            }
            Item::Directive(Directive::Cfi(_) | Directive::Size { .. }) => {}
            Item::Text(comment) if comment.starts_with("\t# ") => {}
            _ => return,
        }
    }
    let mut plans = Vec::new();
    for table in tables {
        let (Some(&load), Some(&(index, start))) = (loads.get(table), labels.get(table)) else {
            continue;
        };
        let mut entries = program.items[index + 1..].iter().map_while(|item| {
            let Item::Directive(Directive::Integer {
                width: 4,
                expression,
                got: false,
            }) = item
            else {
                return None;
            };
            (expression.subtract.as_deref() == Some(table) && expression.constant == 0)
                .then_some(expression.add.as_deref())
        });
        let mut count = 0;
        let all_in_range = entries.all(|target| {
            count += 1;
            target
                .and_then(|target| labels.get(target))
                .is_some_and(|&(_, end)| start.abs_diff(end) <= i16::MAX as usize)
        });
        if all_in_range && count > 0 && load < index {
            plans.push((load, index, count));
        }
    }
    for (load, index, count) in plans {
        let [
            Item::X86Instruction(first),
            Item::X86Instruction(second),
            ..,
        ] = &mut program.items[load + 1..index]
        else {
            continue;
        };
        let (offset_load, index_load) = if first.opcode == Opcode::Movzx {
            (second, Some(first))
        } else {
            (first, None)
        };
        let (Opcode::Movsxd, [Operand::Register(dest), Operand::Memory(address)]) =
            (offset_load.opcode, offset_load.operands.as_mut_slice())
        else {
            continue;
        };
        // A zero-extended switch value indexes the table in its own register.
        let Some(table_index) = address.index else {
            continue;
        };
        if *dest != r64(0) || *address != sized(indexed(r64(1), table_index, 4), 32) {
            continue;
        }
        if let Some(index_load) = index_load {
            let [Operand::Register(dest), Operand::Memory(address)] =
                index_load.operands.as_mut_slice()
            else {
                continue;
            };
            let index = indexed(r64(1), r64(0), 1);
            if *dest != r32(0) || *address != sized(offset_memory(&index, (count * 4) as i128), 8) {
                continue;
            }
            address.displacement.expression.constant = (count * 2) as i128;
        }
        address.width = 16;
        address.scale = 2;
        offset_load.opcode = Opcode::Movsx;
        if let Item::Directive(Directive::Align(2)) = &program.items[index - 1] {
            program.items[index - 1] = Item::Directive(Directive::Align(1));
        }
        for item in &mut program.items[index + 1..][..count] {
            let Item::Directive(Directive::Integer { width: entry, .. }) = item else {
                unreachable!();
            };
            *entry = 2;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_asm_ir::{Expression, x86::Instruction};

    #[test]
    fn a_backward_target_outside_signed_range_keeps_its_width() {
        let table = ".Ltable".to_owned();
        let target = ".Lbefore";
        for (padding, width) in [(16, 2), (32_768, 4)] {
            let mut program = Program::new();
            program.label(target.to_owned());
            program.directive(Directive::Bytes(vec![0x90; padding]));
            for (opcode, dest, memory) in [
                (
                    Opcode::Lea,
                    r64(1),
                    symbol_memory(rip(), &table, Modifier::None),
                ),
                (
                    Opcode::Movsxd,
                    r64(0),
                    sized(indexed(r64(1), r64(0), 4), 32),
                ),
            ] {
                program.x86_instruction(Instruction {
                    opcode,
                    operands: vec![Operand::Register(dest), Operand::Memory(memory)],
                    lock: false,
                });
            }
            program.x86_instruction(Instruction {
                opcode: Opcode::Add,
                operands: vec![Operand::Register(r64(0)), Operand::Register(r64(1))],
                lock: false,
            });
            program.label(table.clone());
            program.directive(Directive::Integer {
                width: 4,
                expression: Expression::difference(target, &table),
                got: false,
            });
            shorten(&mut program, std::slice::from_ref(&table));
            assert!(matches!(program.items.last(),
                Some(Item::Directive(Directive::Integer { width: actual, .. })) if *actual == width));
            keel_asm::x86::assemble_program_object(&program).unwrap();
        }
    }
}
