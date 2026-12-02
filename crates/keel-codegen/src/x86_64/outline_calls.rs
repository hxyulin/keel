//! Share repeated call setup across a translation unit.
use super::FrameDebug;
use super::outline::{self, CALL_BYTES, Frame, Group, Kind, Site};
use crate::outlining::Groups;
use keel_asm_ir::x86::{Instruction, Modifier, Opcode, Operand, RegisterClass};
use keel_asm_ir::{Directive, Item, Program};
use keel_ir::Module;
use keel_ir::fxhash::FxHashMap;

const MAX_SETUP_INSTRUCTIONS: usize = 12;

pub(super) fn run(module: &Module, functions: &mut [Program], frames: &[FrameDebug]) -> Program {
    let groups = collect(module, functions, frames);
    let mut count = 0;
    let mut helpers = outline::select(module, functions, groups, Kind::CallSetup, &mut count);
    outline::frame_row(&mut helpers);
    helpers
}

fn collect(module: &Module, functions: &[Program], frames: &[FrameDebug]) -> Vec<Group> {
    let mut groups: Groups<_, Group> = Groups::default();
    let mut instruction_sizes = FxHashMap::default();
    for (function, (ir, program)) in module.functions.iter().zip(functions).enumerate() {
        if ir.attrs.naked
            || ir.attrs.interrupt
            || ir.attrs.preserve_memory_faults
            || ir.sig.returns_twice
            || !outline::eligible(ir, None)
        {
            continue;
        }
        let mut frame = Frame::new(ir, &frames[function]);
        let block_prefix = format!(".L{}_block", ir.name);
        let non_loop_blocks = outline::non_loop_blocks(ir);
        let mut outside_loop = false;
        for (end, item) in program.items.iter().enumerate() {
            if let Item::Directive(Directive::Cfi(cfi)) = item {
                frame.cfi(cfi);
            }
            if let Item::Label(name) = item
                && name.starts_with(&block_prefix)
            {
                outside_loop = non_loop_blocks.contains(name);
            }
            let Item::X86Instruction(terminal) = item else {
                continue;
            };
            let Some(call_bytes) = call_size(terminal) else {
                continue;
            };
            let frame_floor = frame.stack_floor();
            let (mut suffix, _) = groups.intern((None, terminal), Group::default);
            let mut bytes = 0;
            let mut helper_bytes = 0;
            let mut count = 0;
            for (start, item) in program.items[..end].iter().enumerate().rev() {
                let instruction = match item {
                    Item::X86Instruction(instruction) => instruction,
                    Item::Text(comment) if comment.starts_with("\t# ") => continue,
                    _ => break,
                };
                let sizes = Kind::CallSetup.sizes(instruction, frame_floor, &mut instruction_sizes);
                let Some((size, helper_size)) = sizes else {
                    break;
                };
                bytes += size;
                helper_bytes += helper_size;
                let (id, group) = groups.intern((Some(suffix), instruction), Group::default);
                suffix = id;
                group.original = bytes + call_bytes;
                group.helper = helper_bytes + call_bytes;
                group.sites.push(Site {
                    function,
                    items: start..end + 1,
                    outside_loop,
                });
                count += 1;
                if count == MAX_SETUP_INSTRUCTIONS {
                    break;
                }
            }
        }
    }
    groups.finish()
}

fn call_size(instruction: &Instruction) -> Option<usize> {
    if instruction.opcode != Opcode::Call || instruction.lock {
        return None;
    }
    match instruction.operands.as_slice() {
        [Operand::Immediate(target)]
            if matches!(target.modifier, Modifier::None | Modifier::Plt)
                && target.expression.add.is_some()
                && target.expression.subtract.is_none()
                && target.expression.constant == 0 =>
        {
            Some(CALL_BYTES)
        }
        // Register CALL and JMP use the same encoding length. RSP itself
        // changes value before the helper can perform its outgoing JMP.
        [Operand::Register(reg)]
            if reg.class == RegisterClass::Gpr && reg.width == 64 && reg.number != 4 =>
        {
            keel_asm::x86::instruction_size(instruction).ok().flatten()
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_asm_ir::Cfi;
    use keel_asm_ir::x86::{Features, parse_program};

    #[test]
    fn register_setup_in_frameless_callers_shares_one_unwind_range() {
        let module = keel_ir::parse("func @caller() {\nblock0:\n return\n}").unwrap();
        let setup = "lea rdi, [rip + message]\n mov rsi, rbx\n";
        let mut caller = String::new();
        for callee in ["first", "second"] {
            for _ in 0..4 {
                caller.push_str(setup);
                caller.push_str(&format!("call {callee}\n"));
            }
        }
        caller.push_str("ret\n");
        let mut functions = [parse_program(&caller).unwrap()];
        let frames = [FrameDebug {
            static_bytes: 0,
            frame_register: None,
            slots: Vec::new(),
            scope_marks: Vec::new(),
        }];
        let helpers = run(&module, &mut functions, &frames);
        let opcode_count = |program: &Program, opcode| {
            program
                .items
                .iter()
                .filter(|item| matches!(item, Item::X86Instruction(inst) if inst.opcode == opcode))
                .count()
        };
        assert_eq!(opcode_count(&functions[0], Opcode::Lea), 0);
        assert_eq!(opcode_count(&functions[0], Opcode::Call), 8);
        assert_eq!(opcode_count(&helpers, Opcode::Lea), 2);
        assert_eq!(opcode_count(&helpers, Opcode::Jmp), 2);
        for directive in [Cfi::Start, Cfi::End] {
            assert_eq!(
                helpers
                    .items
                    .iter()
                    .filter(|item| {
                        matches!(item, Item::Directive(Directive::Cfi(cfi)) if *cfi == directive)
                    })
                    .count(),
                1
            );
        }
        functions[0].append(helpers);
        let (_, report) = keel_asm::x86::Request::new(Features::default())
            .assemble_program_with_metrics(&functions[0])
            .unwrap();
        let address_loads = report.regions.iter().filter(|region| {
            region.branch.is_none()
                && matches!(region.relocations.as_slice(), [relocation] if relocation.width == 4)
        });
        assert_eq!(address_loads.count(), 2);
    }

    #[test]
    fn frame_loads_must_start_at_or_above_the_allocated_stack_floor() {
        for (text, with_frame, without_frame) in [
            ("mov rdi, qword ptr [rbp - 32]", true, false),
            ("mov rdi, qword ptr [rbp - 33]", false, false),
            ("mov qword ptr [rbp - 16], rdi", false, false),
            ("mov rdi, qword ptr [rsp]", true, true),
            ("mov rdi, qword ptr [rsp - 8]", false, false),
            ("mov qword ptr [rsp], rdi", false, false),
            ("mov rdi, qword ptr [rsp + rcx]", false, false),
        ] {
            let program = parse_program(text).unwrap();
            let [Item::X86Instruction(instruction)] = program.items.as_slice() else {
                panic!("expected one instruction for {text}");
            };
            assert_eq!(
                Kind::CallSetup.movable(instruction, Some(-32)),
                with_frame,
                "{text}"
            );
            assert_eq!(
                Kind::CallSetup.movable(instruction, None),
                without_frame,
                "{text}"
            );
        }
    }

    #[test]
    fn small_indirect_setup_groups_adjust_stack_loads_outside_loops() {
        let setup = "mov rdi, qword ptr [rsp]\n mov rsi, qword ptr [rsp + 120]\n\
                     lea r8, [r12 + r13 * 4 + 4]\n call r10\n";
        let frames = [FrameDebug {
            static_bytes: 0,
            frame_register: None,
            slots: Vec::new(),
            scope_marks: Vec::new(),
        }];
        let cases = [
            ("block0:\n return", ".Lcaller_block0", true),
            (
                "block0:\n jump block1\nblock1:\n jump block1",
                ".Lcaller_block1",
                false,
            ),
        ];
        for (body, label, outlined) in cases {
            let module = keel_ir::parse(&format!("func @caller() {{\n{body}\n}}")).unwrap();
            let original = parse_program(&format!("{label}:\n{}", setup.repeat(3))).unwrap();
            let mut functions = [original.clone()];
            let helpers = run(&module, &mut functions, &frames);
            if !outlined {
                assert!(helpers.items.is_empty());
                assert_eq!(functions[0], original);
                continue;
            }
            let instructions: Vec<_> = helpers
                .items
                .into_iter()
                .filter(|item| matches!(item, Item::X86Instruction(_)))
                .collect();
            let expected = parse_program(
                "mov rdi, qword ptr [rsp + 8]\n\
                mov rsi, qword ptr [rsp + 128]\n lea r8, [r12 + r13 * 4 + 4]\n jmp r10",
            )
            .unwrap();
            assert_eq!(instructions, expected.items);
            assert_eq!(functions[0].items.len(), 4);
        }
    }
}
