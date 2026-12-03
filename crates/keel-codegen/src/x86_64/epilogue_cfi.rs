//! Unwind rows between an rbp frame's last pop and its return.
use keel_asm_ir::x86::{Opcode, Operand};
use keel_asm_ir::{Cfi, Directive, Item, Program};

use super::r64;

pub(super) const RETURNING: Cfi = Cfi::DefCfa {
    register: 7,
    offset: 8,
};
pub(super) const FRAMED: Cfi = Cfi::DefCfa {
    register: 6,
    offset: 16,
};

/// Adds the rows to a finished function. They would separate instructions that
/// the late passes merge. Only an epilogue restores rbp.
pub(super) fn add(program: &mut Program) {
    let epilogues: Vec<_> = program
        .items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            let Item::X86Instruction(instruction) = item else {
                return false;
            };
            match instruction.opcode {
                Opcode::Leave => true,
                Opcode::Pop => instruction.operands == [Operand::Register(r64(5))],
                _ => false,
            }
        })
        .map(|(index, _)| index + 1)
        .collect();
    let mut rows = Vec::with_capacity(2 * epilogues.len());
    for &index in &epilogues {
        if matches!(
            program.items.get(index),
            Some(Item::Directive(Directive::Cfi(_)))
        ) {
            return; // A biased frame already has them.
        }
        rows.push((index, RETURNING));
        let mut after = (index..program.items.len())
            .filter(|&at| matches!(program.items[at], Item::X86Instruction(_)));
        if let (Some(exit), Some(_)) = (after.next(), after.next()) {
            rows.push((exit + 1, FRAMED));
        }
    }
    let mut rows = rows.into_iter().peekable();
    if rows.peek().is_none() {
        return;
    }
    let mut items = Vec::with_capacity(program.items.len() + rows.len());
    for (index, item) in std::mem::take(&mut program.items).into_iter().enumerate() {
        while let Some((_, row)) = rows.next_if(|&(at, _)| at == index) {
            items.push(Item::Directive(Directive::Cfi(row)));
        }
        items.push(item);
    }
    program.items = items;
}
