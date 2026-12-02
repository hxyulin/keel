//! Share straight-line sequences after frame layout and call outlining.
use super::FrameDebug;
use super::outline::{self, Frame, Group, Kind, Site};
use crate::outlining::Groups;
use keel_asm_ir::x86::{Instruction, Opcode, Operand, RegisterClass};
use keel_asm_ir::{Cfi, Directive, Item, Program};
use keel_ir::Module;
use keel_ir::fxhash::FxHashMap;

const RETURN_BYTES: usize = 1;
const MAX_SEQUENCE: usize = 16;
const MAX_MODULE_INSTRUCTIONS: usize = 200_000;
// Short sequences can be profitable in bytes while making a fast path
// substantially slower. Require enough work to amortize the call and return.
const MIN_SEQUENCE_BYTES: usize = 17;

pub(super) fn run(module: &Module, functions: &mut [Program], frames: &[FrameDebug]) -> Program {
    let mut count = 0;
    let mut helpers = outline(module, functions, frames, false, &mut count);
    // Keep the existing call sites and instruction choices in loops. The
    // second round can only add calls outside known loop bodies.
    helpers.append(outline(module, functions, frames, true, &mut count));
    outline::frame_row(&mut helpers);
    helpers
}

fn outline(
    module: &Module,
    functions: &mut [Program],
    frames: &[FrameDebug],
    outside_loops: bool,
    count: &mut usize,
) -> Program {
    let Some(groups) = collect(module, functions, frames, outside_loops) else {
        return Program::new();
    };
    outline::select(
        module,
        functions,
        groups,
        Kind::Sequence { outside_loops },
        count,
    )
}

fn collect(
    module: &Module,
    functions: &[Program],
    frames: &[FrameDebug],
    outside_loops: bool,
) -> Option<Vec<Group>> {
    let mut groups: Groups<_, Group> = Groups::default();
    let kind = Kind::Sequence { outside_loops };
    let mut sizes = FxHashMap::default();
    let mut remaining = MAX_MODULE_INSTRUCTIONS;
    let max_function_ir = if outside_loops { 12_288 } else { 3072 };
    for (function, (ir, program)) in module.functions.iter().zip(functions).enumerate() {
        if ir.attrs.hot || ir.personality.is_some() || !outline::eligible(ir, Some(max_function_ir))
        {
            continue;
        }
        let mut frame = Frame::new(ir, &frames[function]);
        if !frame.can_push_return {
            continue;
        }
        let block_prefix = format!(".L{}_block", ir.name);
        let non_loop_blocks = outside_loops.then(|| outline::non_loop_blocks(ir));
        let mut in_block = false;
        let mut run = Vec::new();
        // Every label, branch and unmodeled instruction ends a sequence.
        for (index, item) in program.items.iter().enumerate().chain(std::iter::once((
            program.items.len(),
            &Item::Directive(Directive::Cfi(Cfi::End)),
        ))) {
            match item {
                Item::Text(text) if text.starts_with("\t# ") => continue,
                Item::Directive(Directive::Cfi(cfi)) => frame.cfi(cfi),
                Item::Label(name) if name.starts_with(&block_prefix) => {
                    in_block = non_loop_blocks
                        .as_ref()
                        .is_none_or(|blocks| blocks.contains(name));
                }
                Item::X86Instruction(instruction)
                    if in_block
                        && (outside_loops || frame.stack_floor().is_some())
                        && let Some((bytes, helper_bytes)) =
                            kind.sizes(instruction, frame.stack_floor(), &mut sizes) =>
                {
                    remaining = remaining.checked_sub(1)?;
                    run.push((index, instruction, bytes, helper_bytes));
                    continue;
                }
                // Body blocks have an allocated frame. Within a block, stop
                // using its stack floor after an explicit frame adjustment.
                Item::X86Instruction(instruction) if changes_frame(instruction) => {
                    in_block = false;
                }
                _ => {}
            }
            for (start, &(first, _, _, _)) in run.iter().enumerate() {
                let mut prefix = None;
                let mut bytes = 0;
                let mut helper_bytes = 0;
                for &(last, instruction, size, helper_size) in
                    run[start..].iter().take(MAX_SEQUENCE)
                {
                    bytes += size;
                    helper_bytes += helper_size;
                    let (id, group) = groups.intern((prefix, instruction), || Group {
                        original: bytes,
                        helper: helper_bytes + RETURN_BYTES,
                        sites: Vec::new(),
                    });
                    if bytes >= MIN_SEQUENCE_BYTES {
                        group.sites.push(Site {
                            function,
                            items: first..last + 1,
                            outside_loop: outside_loops,
                        });
                    }
                    prefix = Some(id);
                }
            }
            run.clear();
        }
    }
    Some(groups.finish())
}

fn changes_frame(instruction: &Instruction) -> bool {
    matches!(
        instruction.opcode,
        Opcode::Push | Opcode::Pop | Opcode::Leave
    ) || matches!(
        instruction.operands.first(),
        Some(Operand::Register(reg)) if reg.class == RegisterClass::Gpr && matches!(reg.number, 4 | 5)
    )
}

#[cfg(test)]
mod tests {
    use super::super::r64;
    use super::*;
    use keel_asm_ir::x86::parse_program;

    #[test]
    fn a_sequence_can_access_the_existing_frame_above_its_return_pc() {
        for (text, expected) in [
            ("mov qword ptr [rbp - 32], rax", true),
            ("mov rax, qword ptr [rbp - 33]", false),
            ("mov qword ptr [rsp + 8], rax", true),
            ("mov rax, qword ptr [rsp - 8]", false),
            ("mov rax, qword ptr [rsp + 120]", true),
            ("mov rax, qword ptr [rbp + rcx]", false),
            ("mov rax, qword ptr [rdi]", false),
            ("lea rax, [rdi + rcx * 4]", true),
            ("lea rax, [rip + 16]", false),
            ("add rbp, 8", false),
            ("cmp rax, 99", true),
        ] {
            let program = parse_program(text).unwrap();
            let [Item::X86Instruction(instruction)] = program.items.as_slice() else {
                panic!("expected one instruction for {text}");
            };
            assert_eq!(
                (Kind::Sequence {
                    outside_loops: true
                })
                .movable(instruction, Some(-32)),
                expected,
                "{text}"
            );
        }
    }

    #[test]
    fn outlines_only_long_frameless_sequences_with_a_stack_load_and_symbol_address() {
        let module = keel_ir::parse("func @f() {\nblock0:\n return\n}").unwrap();
        let mut source = String::from(".Lf_block0:\n");
        for index in 0..12 {
            source.push_str(&format!(
                ".Lsite{index}:\n lea rax, [rip + message]\n mov rdi, qword ptr [rsp]\n mov r10d, 65537\n"
            ));
        }
        source.push_str("ret\n");
        let mut program = parse_program(&source).unwrap();
        let frames = [FrameDebug {
            static_bytes: 0,
            frame_register: None,
            slots: Vec::new(),
            scope_marks: Vec::new(),
        }];
        let short = source.replace(" mov r10d, 65537\n", "");
        let short = parse_program(&short).unwrap();
        let mut short_output = short.clone();
        assert!(
            run(&module, std::slice::from_mut(&mut short_output), &frames)
                .items
                .is_empty()
        );
        assert_eq!(short_output, short);
        let helpers = run(&module, std::slice::from_mut(&mut program), &frames);
        let instructions: Vec<_> = helpers
            .items
            .into_iter()
            .filter(|item| matches!(item, Item::X86Instruction(_)))
            .collect();
        let expected = parse_program(
            "lea rax, [rip + message]\n mov rdi, qword ptr [rsp + 8]\n mov r10d, 65537\n ret",
        )
        .unwrap();
        assert_eq!(instructions, expected.items);
        assert_eq!(
            program
                .items
                .iter()
                .filter(|item| {
                    matches!(item, Item::X86Instruction(inst) if inst.opcode == Opcode::Call)
                })
                .count(),
            12
        );
    }

    #[test]
    fn outlined_sequences_keep_frame_values_and_flags() {
        let module = keel_ir::parse(
            "func @keel_sequence_test() -> i64 cc(c) {\nblock0:\n v0 = iconst.i64 0\n return v0\n}",
        )
        .unwrap();
        let mut program = Program::new();
        program.directive(Directive::ElfSection {
            name: ".text".into(),
            flags: 6,
            nobits: false,
        });
        program.directive(Directive::Global("keel_sequence_test".into()));
        program.label("keel_sequence_test");
        program.directive(Directive::Cfi(Cfi::Start));
        program.append(parse_program("push rbp\nmov rbp, rsp\nsub rsp, 16\n").unwrap());
        program.directive(Directive::Cfi(Cfi::DefCfa {
            register: 6,
            offset: 16,
        }));
        program.directive(Directive::Cfi(Cfi::Offset {
            register: 6,
            offset: -16,
        }));
        program.label(".Lkeel_sequence_test_block0");
        program.append(parse_program("mov qword ptr [rbp - 8], 0").unwrap());
        for (index, constant) in [65537, 65539].into_iter().enumerate() {
            program.label(format!(".Lsequence_input_{index}"));
            let step = parse_program(&format!(
                "mov eax, {constant}\nadd rax, qword ptr [rsp + 8]\n\
                 mov qword ptr [rsp + 8], rax\ncmp rax, 1\n",
            ))
            .unwrap();
            for _ in 0..256 {
                program.items.extend(step.items.iter().cloned());
            }
        }
        program.label(".Lcheck_flags");
        program
            .append(parse_program("jne .Lreturn\nxor eax, eax\n.Lreturn:\nleave\nret\n").unwrap());
        program.directive(Directive::Cfi(Cfi::End));

        let frames = [FrameDebug {
            static_bytes: 24,
            frame_register: Some(6),
            slots: vec![],
            scope_marks: vec![],
        }];
        let loop_module = keel_ir::parse(
            "func @keel_sequence_test(i8) -> i64 cc(c) {
block0(v0: i8):
    jump block1
block1:
    brif v0, block1, block2
block2:
    v1 = iconst.i64 0
    return v1
}",
        )
        .unwrap();
        let mut loop_program = program.clone();
        for item in &mut loop_program.items {
            if let Item::Label(label) = item
                && label == ".Lkeel_sequence_test_block0"
            {
                *label = ".Lkeel_sequence_test_block1".into();
            }
        }
        assert!(
            run(
                &loop_module,
                std::slice::from_mut(&mut loop_program),
                &frames
            )
            .items
            .is_empty()
        );
        let helpers = run(&module, std::slice::from_mut(&mut program), &frames);
        assert!(
            helpers
                .items
                .iter()
                .filter(|item| matches!(item, Item::Label(_)))
                .count()
                >= 2
        );
        assert_eq!(
            helpers
                .items
                .iter()
                .filter(|item| matches!(item, Item::Directive(Directive::Cfi(Cfi::Start))))
                .count(),
            1
        );
        assert!(helpers.items.iter().any(|item| {
            matches!(item, Item::X86Instruction(inst) if inst.operands.iter().any(|operand| {
                matches!(operand, Operand::Memory(memory) if memory.base == Some(r64(4))
                    && memory.displacement.expression.constant == 16)
            }))
        }));
        assert!(program.items.iter().any(|item| {
            matches!(item, Item::X86Instruction(inst) if inst.opcode == Opcode::Call)
        }));
        assert!(program.items.len() + helpers.items.len() < 512);
        program.append(helpers);
        let bytes =
            keel_asm::assemble_program_for(crate::Target::X86_64LinuxGnu, &program).unwrap();
        keel_test_support::native_program!("x86-sequence-outline")
            .file("test.o", bytes)
            .file(
                "oracle.c",
                "extern unsigned long keel_sequence_test(void);\n\
                 int main(void) { return keel_sequence_test() != 512UL * 65538UL; }",
            )
            .link(["oracle.c", "test.o"])
            .check();
    }
}
