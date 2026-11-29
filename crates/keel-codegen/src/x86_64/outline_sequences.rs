//! Share straight-line sequences after frame layout and call outlining.
use super::{
    FrameDebug, asm_arg,
    outline_calls::{Frame, adjust_stack, non_loop_blocks, sizes_with_call_return},
    r64, symbol_address,
};
use crate::CodegenGoal;
use keel_asm_ir::x86::{Instruction, Modifier, Opcode, Operand, RegisterClass};
use keel_asm_ir::{Cfi, Directive, Item, Program};
use keel_ir::Module;
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use std::cmp::Reverse;
use std::ops::Range;

const CALL_BYTES: usize = 5;
const RETURN_BYTES: usize = 1;
const MAX_SEQUENCE: usize = 16;
const MAX_MODULE_INSTRUCTIONS: usize = 200_000;
// Short sequences can be profitable in bytes while making a fast path
// substantially slower. Require enough work to amortize the call and return.
const MIN_SEQUENCE_BYTES: usize = 17;

struct Site {
    function: usize,
    items: Range<usize>,
}

#[derive(Default)]
struct Group {
    bytes: usize,
    helper_bytes: usize,
    sites: Vec<Site>,
}

impl Group {
    fn savings(&self) -> usize {
        (self.bytes.saturating_sub(CALL_BYTES) * self.sites.len())
            .saturating_sub(self.helper_bytes + RETURN_BYTES)
    }
}

pub(super) fn run(module: &Module, functions: &mut [Program], frames: &[FrameDebug]) -> Program {
    let mut count = 0;
    let mut helpers = outline(module, functions, frames, false, &mut count);
    // Keep the existing call sites and instruction choices in loops. The
    // second round can only add calls outside known loop bodies.
    helpers.append(outline(module, functions, frames, true, &mut count));
    if helpers.items.is_empty() {
        return helpers;
    }
    // Every helper has the same CFA and uses no nested calls or stack
    // adjustments. One unwind range describes the contiguous helpers.
    helpers.items.splice(
        ..0,
        [
            Directive::ElfSection {
                name: ".text".into(),
                flags: 6,
                nobits: false,
            },
            Directive::Cfi(Cfi::Start),
            Directive::Cfi(Cfi::DefCfa {
                register: 7,
                offset: 8,
            }),
        ]
        .map(Item::Directive),
    );
    helpers.directive(Directive::Cfi(Cfi::End));
    helpers
}

fn outline(
    module: &Module,
    functions: &mut [Program],
    frames: &[FrameDebug],
    outside_loops: bool,
    count: &mut usize,
) -> Program {
    let (min_group, min_module) = if outside_loops { (4, 32) } else { (64, 4096) };
    let mut helpers = Program::new();
    let Some(mut groups) = collect(module, functions, frames, outside_loops) else {
        return helpers;
    };
    groups.retain(|group| group.savings() >= min_group);
    groups.sort_unstable_by_key(|group| {
        let first = &group.sites[0];
        (
            Reverse(group.savings()),
            first.function,
            first.items.start,
            first.items.end,
        )
    });
    if groups.is_empty() {
        return helpers;
    }
    let labels: FxHashSet<_> = functions
        .iter()
        .flat_map(|program| &program.items)
        .filter_map(|item| match item {
            Item::Label(name) => Some(name.as_str()),
            _ => None,
        })
        .chain(module.decls.iter().map(|decl| decl.name.as_str()))
        .chain(module.data.iter().map(|data| data.name.as_str()))
        .collect();
    let mut occupied: Vec<_> = functions
        .iter()
        .map(|f| vec![false; f.items.len()])
        .collect();
    let mut edits = vec![Vec::new(); functions.len()];
    let mut savings = 0;
    for mut group in groups {
        // The collector visits starts in order. Greedily keep disjoint
        // occurrences of this fixed-length sequence before pricing it.
        let mut previous = None;
        group.sites.retain(|site| {
            if previous
                .is_some_and(|(function, end)| function == site.function && end > site.items.start)
                || occupied[site.function][site.items.clone()]
                    .iter()
                    .any(|used| *used)
            {
                return false;
            }
            previous = Some((site.function, site.items.end));
            true
        });
        if group.savings() < min_group {
            continue;
        }
        savings += group.savings();
        let label = loop {
            let label = format!(".Lkeel_sequence_{count}");
            *count += 1;
            if !labels.contains(label.as_str()) {
                break label;
            }
        };
        let sample = &group.sites[0];
        helpers.label(label.clone());
        helpers.items.extend(
            functions[sample.function].items[sample.items.clone()]
                .iter()
                .filter_map(|item| {
                    let Item::X86Instruction(instruction) = item else {
                        return None;
                    };
                    let mut instruction = instruction.clone();
                    adjust_stack(&mut instruction);
                    Some(Item::X86Instruction(instruction))
                }),
        );
        helpers.x86_instruction(Instruction {
            opcode: Opcode::Ret,
            operands: Vec::new(),
            lock: false,
        });
        for site in group.sites {
            occupied[site.function][site.items.clone()].fill(true);
            edits[site.function].push((site.items, label.clone()));
        }
    }
    if savings < min_module {
        return Program::new();
    }
    drop(labels);
    for (function, mut edits) in functions.iter_mut().zip(edits) {
        if edits.is_empty() {
            continue;
        }
        edits.sort_unstable_by_key(|(range, _)| range.start);
        let mut items = std::mem::take(&mut function.items).into_iter();
        let mut position = 0;
        for (range, label) in edits {
            function
                .items
                .extend(items.by_ref().take(range.start - position));
            function.x86_instruction(Instruction {
                opcode: Opcode::Call,
                operands: vec![asm_arg(symbol_address(&label, Modifier::None))],
                lock: false,
            });
            items.by_ref().take(range.len()).for_each(drop);
            position = range.end;
        }
        function.items.extend(items);
    }
    helpers
}

fn collect(
    module: &Module,
    functions: &[Program],
    frames: &[FrameDebug],
    outside_loops: bool,
) -> Option<Vec<Group>> {
    let mut groups = Vec::<Group>::new();
    let mut prefixes = FxHashMap::default();
    let mut sizes = FxHashMap::default();
    let mut remaining = MAX_MODULE_INSTRUCTIONS;
    let max_function_ir = if outside_loops { 12_288 } else { 3072 };
    for (function, (ir, program)) in module.functions.iter().zip(functions).enumerate() {
        if ir.weak_odr
            || ir.attrs.optnone
            || ir.attrs.hot
            || ir.personality.is_some()
            || crate::emission::function_goal(&ir.attrs, CodegenGoal::Size) != CodegenGoal::Size
            || crate::emission::elf_text_section(&ir.attrs, &ir.name, false) != ".text"
            || ir.layout_insts().take(max_function_ir + 1).count() > max_function_ir
            || (ir.num_blocks() >= 64
                && ir
                    .layout_insts()
                    .any(|(_, inst)| crate::dispatch_tail::is_large_dense_switch(ir, inst)))
        {
            continue;
        }
        let mut frame = Frame::new(ir, &frames[function]);
        if !frame.can_push_return {
            continue;
        }
        let block_prefix = format!(".L{}_block", ir.name);
        let non_loop_blocks = outside_loops.then(|| non_loop_blocks(ir));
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
                            (if movable(instruction, frame.stack_floor(), outside_loops) {
                                *sizes
                                    .entry(instruction)
                                    .or_insert_with(|| sizes_with_call_return(instruction))
                            } else if outside_loops {
                                super::late_tails::symbolic_lea_size(
                                    instruction,
                                    Default::default(),
                                )
                                .map(|size| (size, size))
                            } else {
                                None
                            }) =>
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
                    let id = *prefixes.entry((prefix, instruction)).or_insert_with(|| {
                        let id = groups.len();
                        groups.push(Group {
                            bytes,
                            helper_bytes,
                            sites: Vec::new(),
                        });
                        id
                    });
                    if bytes >= MIN_SEQUENCE_BYTES {
                        groups[id].sites.push(Site {
                            function,
                            items: first..last + 1,
                        });
                    }
                    prefix = Some(id);
                }
            }
            run.clear();
        }
    }
    Some(groups)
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

fn movable(instruction: &Instruction, floor: Option<i128>, outside_loops: bool) -> bool {
    // CALL pushes a private return PC. RBP-relative accesses starting in
    // the caller's allocated frame are above it. Fixed RSP displacements
    // can reach the same address in the helper.
    super::late_tails::can_share(instruction)
        && instruction.operands.iter().all(|operand| match operand {
            Operand::Register(reg) => {
                reg.class != RegisterClass::Rip
                    && !(reg.class == RegisterClass::Gpr && reg.number == 4)
            }
            Operand::Memory(memory) => {
                if memory.segment.is_some() {
                    return false;
                }
                let offset = memory.displacement.expression.constant;
                if memory.base == Some(r64(4)) {
                    // The helper re-encodes this displacement after CALL.
                    return outside_loops
                        && memory.index.is_none()
                        && (0..=i128::from(i32::MAX) - 8).contains(&offset);
                }
                if instruction.opcode == Opcode::Lea && outside_loops {
                    // LEA does not dereference its base or index.
                    return [memory.base, memory.index]
                        .into_iter()
                        .flatten()
                        .all(|reg| reg.class == RegisterClass::Gpr && reg.number != 4);
                }
                memory.index.is_none()
                    && memory.base == Some(r64(5))
                    && (instruction.opcode == Opcode::Lea
                        || floor.is_some_and(|floor| offset >= floor))
            }
            Operand::Immediate(_) => true,
        })
}

#[cfg(test)]
mod tests {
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
            assert_eq!(movable(instruction, Some(-32), true), expected, "{text}");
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
