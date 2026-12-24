//! Fold pointer increments in unrolled byte range checks after allocation.
use super::{asm_arg, condition, memory, r64, sized, symbol_address};
use keel_asm_ir::x86::{Instruction, Modifier, Opcode, Operand, Register};
use keel_asm_ir::{Cfi, Directive, Item, Program};
use keel_ir::{Function, InstData};
use std::collections::BTreeMap;

struct Step {
    label: usize,
    add: usize,
    load: usize,
    branch: usize,
}

struct Chain {
    steps: Vec<Step>,
    ptr: Register,
    fallthrough: usize,
    success: usize,
    advance: usize,
    end: usize,
    /// The common exit, if another block follows the checks.
    far_exit: Option<Operand>,
}

fn instruction(item: &Item) -> Option<&Instruction> {
    match item {
        Item::X86Instruction(i) if !i.lock => Some(i),
        _ => None,
    }
}

fn target(i: &Instruction) -> Option<&str> {
    let [Operand::Immediate(a)] = i.operands.as_slice() else {
        return None;
    };
    if a.modifier != Modifier::None || a.expression.constant != 0 || a.expression.subtract.is_some()
    {
        return None;
    }
    a.expression.add.as_deref()
}

// Each fallthrough block advances the same pointer and checks a byte.
// The successful ADD/JMP can follow the checks or sit beyond the common exit.
fn recognize(items: &[Item], start: usize) -> Option<Chain> {
    let mut positions = (start..items.len())
        .filter(|&i| !matches!(&items[i], Item::Text(t) if t.starts_with("\t# ")));
    let mut steps = Vec::new();
    let mut exit = None;
    let mut far_exit = None;
    let mut base = None;
    let (fallthrough, success, advance, end, ptr) = loop {
        let label = positions.next()?;
        let Item::Label(_) = items[label] else {
            return None;
        };
        let add = positions.next()?;
        let bump = instruction(&items[add])?;
        let [Operand::Register(ptr), one] = bump.operands.as_slice() else {
            return None;
        };
        if bump.opcode != Opcode::Add
            || *ptr != r64(ptr.number)
            || matches!(ptr.number, 4 | 5)
            || *one != asm_arg(1)
            || base.get_or_insert(*ptr) != ptr
        {
            return None;
        }

        let load = positions.next()?;
        let read = instruction(&items[load])?;
        if read.opcode == Opcode::Jmp {
            let exit = exit?;
            if !matches!(&items[positions.next()?], Item::Label(l) if l == exit) {
                far_exit = Some(asm_arg(symbol_address(exit, Modifier::None)));
            }
            break (label, label, add, load, *ptr);
        }
        let [Operand::Register(tmp), src] = read.operands.as_slice() else {
            return None;
        };
        if read.opcode != Opcode::Movzx
            || tmp.number == ptr.number
            || *src != asm_arg(sized(memory(*ptr, 0), 8))
        {
            return None;
        }
        for op in [Opcode::Sub, Opcode::Cmp] {
            let i = instruction(&items[positions.next()?])?;
            if i.opcode != op
                || !matches!(i.operands.as_slice(), [Operand::Register(r), Operand::Immediate(_)] if r == tmp)
            {
                return None;
            }
        }
        let branch = positions.next()?;
        let jump = instruction(&items[branch])?;
        let dest = target(jump)?;
        steps.push(Step {
            label,
            add,
            load,
            branch,
        });
        if jump.opcode == Opcode::Jcc(condition("b")) {
            let failure = positions.next()?;
            if !matches!(&items[failure], Item::Label(l) if Some(l.as_str()) == exit) {
                return None;
            }
            let success = detached_success(items, &mut positions, failure, dest)?;
            let advance = positions.next()?;
            let end = positions.next()?;
            if instruction(&items[advance])? != bump
                || instruction(&items[end])?.opcode != Opcode::Jmp
            {
                return None;
            }
            break (failure, success, advance, end, *ptr);
        }
        // Bound the amount of code moved and the length of the exit path.
        if jump.opcode != Opcode::Jcc(condition("ae"))
            || *exit.get_or_insert(dest) != dest
            || steps.len() >= 16
        {
            return None;
        }
    };
    if steps.len() < 3 {
        return None;
    }

    // Only the last check may branch to the success block. All intermediate
    // labels must be reached by fallthrough alone. Reject indirect entries.
    let last = steps.last()?.branch;
    for (pos, item) in items.iter().enumerate() {
        if let Item::X86Instruction(i) = item
            && matches!(i.opcode, Opcode::Jmp | Opcode::Jcc(_))
            && pos != last
        {
            let dest = target(i)?;
            if matches!(&items[success], Item::Label(l) if l == dest)
                || steps
                    .iter()
                    .any(|s| matches!(&items[s.label], Item::Label(l) if l == dest))
            {
                return None;
            }
        }
    }
    Some(Chain {
        steps,
        ptr,
        fallthrough,
        success,
        advance,
        end,
        far_exit,
    })
}

// A moved block must have no fallthrough predecessor and the same unwind state.
fn detached_success(
    items: &[Item],
    positions: &mut impl Iterator<Item = usize>,
    failure: usize,
    pass: &str,
) -> Option<usize> {
    let mut prev = None;
    let mut rows = false;
    for i in positions {
        match &items[i] {
            Item::Directive(Directive::Cfi(_)) => rows = true,
            Item::Directive(_) => return None,
            Item::Label(name) if name == pass => {
                let detached = matches!(prev, Some(Opcode::Jmp | Opcode::Ret | Opcode::Ud2));
                let same = !rows || unwind_row(&items[..failure]) == unwind_row(&items[..i]);
                return (detached && same).then_some(i);
            }
            _ => prev = instruction(&items[i]).map(|inst| inst.opcode),
        }
    }
    None
}

/// The CFA and the saved registers after the items of a function so far.
fn unwind_row(items: &[Item]) -> (u8, u64, BTreeMap<u8, i64>) {
    let mut row = (7, 8, BTreeMap::new());
    for item in items {
        let Item::Directive(Directive::Cfi(cfi)) = item else {
            continue;
        };
        match *cfi {
            Cfi::Start => row = (7, 8, BTreeMap::new()),
            Cfi::DefCfaOffset(offset) => row.1 = offset,
            Cfi::DefCfaRegister(register) => row.0 = register,
            Cfi::DefCfa { register, offset } => (row.0, row.1) = (register, offset),
            Cfi::Offset { register, offset } => {
                row.2.insert(register, offset);
            }
            Cfi::Restore(register) => {
                row.2.remove(&register);
            }
            Cfi::End | Cfi::Personality(_) | Cfi::Lsda(_) => {}
        }
    }
    row
}

impl Chain {
    fn apply(self, items: &mut Vec<Item>) {
        let Self {
            steps,
            ptr,
            fallthrough,
            advance,
            success,
            end,
            far_exit,
        } = self;
        // Fall through to a single advance on success. Leave each load
        // behind the previous check so a failure never reads the next byte.
        let Item::X86Instruction(add) = &mut items[advance] else {
            unreachable!()
        };
        add.operands[1] = asm_arg(steps.len() + 1);
        let moved = end + 1 - success;
        items[fallthrough..=end].rotate_right(moved);
        for (n, step) in steps.iter().enumerate().rev() {
            let Item::X86Instruction(read) = &mut items[step.load] else {
                unreachable!()
            };
            read.operands[1] = asm_arg(sized(memory(ptr, n as i128 + 1), 8));
            let Item::Label(label) = &items[step.label] else {
                unreachable!()
            };
            let dest = asm_arg(label);
            let Item::X86Instruction(jump) = &mut items[step.branch] else {
                unreachable!()
            };
            jump.operands[0] = dest;
            jump.opcode = Opcode::Jcc(condition("ae"));

            // Reuse each step's label for its failure path. The reversed
            // increments restore the pointer at the first out-of-range byte.
            items[step.add] = Item::X86Instruction(Instruction {
                opcode: Opcode::Lea,
                operands: vec![asm_arg(ptr), asm_arg(memory(ptr, 1))],
                lock: false,
            });
            items[step.label..fallthrough + moved].rotate_left(step.add + 1 - step.label);
        }
        if let Some(exit) = far_exit {
            let jump = Instruction {
                opcode: Opcode::Jmp,
                operands: vec![exit],
                lock: false,
            };
            items.insert(end + 1, Item::X86Instruction(jump));
        }
    }
}

pub(super) fn fold(program: &mut Program, func: &Function) {
    let items = &mut program.items;
    for start in 0..items.len() {
        if matches!(items[start], Item::Label(_))
            && let Some(chain) = recognize(items, start)
        {
            // Exclude jump tables and any explicit observation of arithmetic flags.
            if func.layout_insts().any(|(_, i)| {
                matches!(
                    func.inst_data(i),
                    InstData::Intrinsic { .. }
                        | InstData::X86RflagsRegion { .. }
                        | InstData::Switch { .. }
                )
            }) {
                return;
            }
            chain.apply(items);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_asm_ir::x86::parse_program;

    #[test]
    fn a_failed_check_jumps_to_an_exit_out_of_line() {
        let check = |label| {
            format!(
                "{label}:\nadd rdi, 1\nmovzx eax, byte ptr [rdi]\nsub eax, 1\ncmp eax, 9\njae .Lout\n"
            )
        };
        let chain = [".La", ".Lb", ".Lc"].map(check).concat();
        let source = format!("{chain}.Ld:\nadd rdi, 1\njmp .Lhead\n.Lother:\nud2\n.Lout:\nret");
        let mut program = parse_program(&source).unwrap();
        let module = keel_ir::parse("func @f() {\nblock0:\n return\n}").unwrap();
        fold(&mut program, &module.functions[0]);
        let mut expected = String::new();
        for (i, label) in [".La", ".Lb", ".Lc"].iter().enumerate() {
            expected.push_str(&format!(
                "movzx eax, byte ptr [rdi + {}]\nsub eax, 1\ncmp eax, 9\njae {label}\n",
                i + 1
            ));
        }
        expected.push_str(".Ld:\nadd rdi, 4\njmp .Lhead\n");
        for label in [".Lc", ".Lb", ".La"] {
            expected.push_str(&format!("{label}:\nlea rdi, [rdi + 1]\n"));
        }
        expected.push_str("jmp .Lout\n.Lother:\nud2\n.Lout:\nret");
        assert_eq!(program, parse_program(&expected).unwrap());
    }

    #[test]
    fn a_success_block_moves_past_an_epilogue_that_restores_the_unwind_row() {
        let framed = [
            Cfi::DefCfaOffset(16),
            Cfi::Offset {
                register: 3,
                offset: -16,
            },
        ];
        let returning = [Cfi::DefCfaOffset(8), Cfi::Restore(3)];
        let check = |label, branch| {
            format!(
                "{label}:\nadd rdi, 1\nmovzx eax, byte ptr [rdi]\nsub eax, 1\ncmp eax, 9\n{branch}\n"
            )
        };
        let chain = [
            check(".La", "jae .Lout"),
            check(".Lb", "jae .Lout"),
            check(".Lc", "jb .Lnext"),
        ];
        let module = keel_ir::parse("func @f() {\nblock0:\n return\n}").unwrap();
        for (after, changed) in [(&framed[..], true), (&framed[..1], false), (&[], false)] {
            let mut program = Program::new();
            let mut add = |source: &str, rows: &[Cfi]| {
                program.items.extend(parse_program(source).unwrap().items);
                for row in rows {
                    program
                        .items
                        .push(Item::Directive(Directive::Cfi(row.clone())));
                }
            };
            add("push rbx", &framed);
            add(&format!("{}.Lout:\npop rbx", chain.concat()), &returning);
            add("ret", after);
            add(".Lnext:\nadd rdi, 1\njmp .Lhead", &[]);
            let before = program.clone();
            fold(&mut program, &module.functions[0]);
            assert_eq!(program != before, changed, "{after:?}");
        }
    }

    #[test]
    fn requires_a_common_exit_and_private_steps() {
        let mut chain = String::new();
        for (label, branch) in [
            (".La", "jae .Lout"),
            (".Lb", "jae .Lout"),
            (".Lc", "jb .Lnext"),
        ] {
            chain.push_str(&format!("{label}:\nadd rdi, 1\nmovzx eax, byte ptr [rdi]\nsub eax, 1\ncmp eax, 9\n{branch}\n"));
        }
        chain.push_str(".Lout:\nret\n.Lnext:\nadd rdi, 1\njmp .Lhead");
        let module = keel_ir::parse("func @f() {\nblock0:\n return\n}").unwrap();
        for (source, changed) in [
            (chain.clone(), true),
            (format!("je .Lb\n{chain}"), false),
            (format!("je .Lnext\n{chain}"), false),
            (format!("jmp rsi\n{chain}"), false),
            (chain.replacen("jae .Lout", "jae .Lhead", 1), false),
            (chain.replacen("add rdi, 1", "add rdi, 2", 1), false),
            (chain.replacen("[rdi]", "[rdi + 1]", 1), false),
            (chain.replace("ret", "mov esi, eax"), false),
        ] {
            let mut program = parse_program(&source).unwrap();
            let before = program.clone();
            fold(&mut program, &module.functions[0]);
            assert_eq!(program != before, changed, "{source}");
        }
    }
}
