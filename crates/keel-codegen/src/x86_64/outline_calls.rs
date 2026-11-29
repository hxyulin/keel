//! Share repeated call setup across a translation unit.
use keel_asm_ir::x86::{Features, Instruction, Modifier, Opcode, Operand, RegisterClass};
use keel_asm_ir::{Cfi, Directive, Item, Program};
use keel_ir::dominators::{ControlFlowGraph, DominatorTree};
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::loops::LoopInfo;
use keel_ir::{InstData, Intrinsic, Module};
use std::cmp::Reverse;
use std::ops::Range;

use super::{FrameDebug, asm_arg, r64, symbol_address};
use crate::CodegenGoal;

const MAX_SETUP_INSTRUCTIONS: usize = 12;
const NEAR_TRANSFER_BYTES: usize = 5;
const RETURN_ADDRESS_BYTES: i128 = 8;
const MIN_SAVINGS: usize = 4;
// Require more savings when replacements add branches in loops.
const MIN_SAVINGS_IN_LOOPS: usize = 16;

struct Site {
    function: usize,
    items: Range<usize>,
    outside_loop: bool,
}

#[derive(Default)]
struct Group {
    bytes: usize,
    helper_bytes: usize,
    call_bytes: usize,
    sites: Vec<Site>,
}

impl Group {
    fn savings(&self) -> usize {
        let size = self.bytes + self.call_bytes;
        (size.saturating_sub(NEAR_TRANSFER_BYTES) * self.sites.len())
            .saturating_sub(self.helper_bytes + self.call_bytes)
    }
}

pub(super) fn run(module: &Module, functions: &mut [Program], frames: &[FrameDebug]) -> Program {
    let mut helpers = Program::new();
    let mut groups = collect(module, functions, frames);
    groups.retain(|group| group.savings() >= MIN_SAVINGS);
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
    let mut next_label = 0;
    let mut edits = vec![FxHashMap::default(); functions.len()];
    for mut group in groups {
        group.sites.retain(|site| {
            site.items
                .clone()
                .all(|index| !edits[site.function].contains_key(&index))
        });
        if group.savings() < MIN_SAVINGS_IN_LOOPS {
            group.sites.retain(|site| site.outside_loop);
        }
        if group.savings() < MIN_SAVINGS {
            continue;
        }
        if next_label == 0 {
            helpers.directive(Directive::ElfSection {
                name: ".text".into(),
                flags: 6,
                nobits: false,
            });
            // All helpers leave RSP and the caller's return address in place.
            helpers.directive(Directive::Cfi(Cfi::Start));
            helpers.directive(Directive::Cfi(Cfi::DefCfa {
                register: 7,
                offset: RETURN_ADDRESS_BYTES as u64,
            }));
        }
        let label = loop {
            let candidate = format!(".Lkeel_call_setup_{next_label}");
            next_label += 1;
            if !labels.contains(candidate.as_str()) {
                break candidate;
            }
        };
        helpers.label(label.clone());
        let site = &group.sites[0];
        for item in &functions[site.function].items[site.items.clone()] {
            if let Item::X86Instruction(instruction) = item {
                let mut instruction = instruction.clone();
                if instruction.opcode == Opcode::Call {
                    instruction.opcode = Opcode::Jmp;
                }
                adjust_stack(&mut instruction);
                helpers.x86_instruction(instruction);
            }
        }
        for site in group.sites {
            let edits = &mut edits[site.function];
            let start = site.items.start;
            for index in site.items {
                if matches!(
                    functions[site.function].items[index],
                    Item::X86Instruction(_)
                ) {
                    edits.insert(index, (index == start).then(|| label.clone()));
                }
            }
        }
    }
    if next_label == 0 {
        return helpers;
    }
    helpers.directive(Directive::Cfi(Cfi::End));
    drop(labels);
    for (function, mut edits) in functions.iter_mut().zip(edits) {
        if edits.is_empty() {
            continue;
        }
        let items = std::mem::take(&mut function.items);
        function.items.reserve(items.len() - edits.len());
        for (index, item) in items.into_iter().enumerate() {
            match edits.remove(&index) {
                None => function.items.push(item),
                Some(None) => {}
                Some(Some(label)) => function.x86_instruction(Instruction {
                    opcode: Opcode::Call,
                    operands: vec![asm_arg(symbol_address(&label, Modifier::None))],
                    lock: false,
                }),
            }
        }
    }
    helpers
}

fn collect(module: &Module, functions: &[Program], frames: &[FrameDebug]) -> Vec<Group> {
    let mut groups = Vec::<Group>::new();
    let mut suffix_ids = FxHashMap::default();
    let mut instruction_sizes = FxHashMap::default();
    let mut intern = |next, instruction, groups: &mut Vec<Group>| {
        *suffix_ids.entry((next, instruction)).or_insert_with(|| {
            let id = groups.len();
            groups.push(Group::default());
            id
        })
    };
    for (function, (ir, program)) in module.functions.iter().zip(functions).enumerate() {
        if ir.weak_odr
            || ir.attrs.optnone
            || ir.attrs.naked
            || ir.attrs.interrupt
            || ir.attrs.preserve_memory_faults
            || ir.sig.returns_twice
            || crate::emission::function_goal(&ir.attrs, CodegenGoal::Size) != CodegenGoal::Size
            || crate::emission::elf_text_section(&ir.attrs, &ir.name, false) != ".text"
            || (ir.num_blocks() >= 64
                && ir
                    .layout_insts()
                    .any(|(_, inst)| crate::dispatch_tail::is_large_dense_switch(ir, inst)))
        {
            continue;
        }
        let mut frame = Frame::new(ir, &frames[function]);
        let block_prefix = format!(".L{}_block", ir.name);
        let non_loop_blocks = non_loop_blocks(ir);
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
            let mut suffix = intern(None, terminal, &mut groups);
            let mut bytes = 0;
            let mut helper_bytes = 0;
            let mut count = 0;
            for (start, item) in program.items[..end].iter().enumerate().rev() {
                let instruction = match item {
                    Item::X86Instruction(instruction) => instruction,
                    Item::Text(comment) if comment.starts_with("\t# ") => continue,
                    _ => break,
                };
                let sizes = if movable_setup(instruction, frame_floor) {
                    *instruction_sizes
                        .entry(instruction)
                        .or_insert_with(|| sizes_with_call_return(instruction))
                } else {
                    super::late_tails::symbolic_lea_size(instruction, Features::default())
                        .map(|size| (size, size))
                };
                let Some((size, helper_size)) = sizes else {
                    break;
                };
                bytes += size;
                helper_bytes += helper_size;
                suffix = intern(Some(suffix), instruction, &mut groups);
                let group = &mut groups[suffix];
                group.bytes = bytes;
                group.helper_bytes = helper_bytes;
                group.call_bytes = call_bytes;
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
    groups
}

pub(super) fn non_loop_blocks(ir: &keel_ir::Function) -> FxHashSet<String> {
    let cfg = ControlFlowGraph::compute(ir);
    let dom = DominatorTree::compute(ir, &cfg);
    let loops = LoopInfo::compute(ir, &cfg, &dom);
    dom.rpo()
        .iter()
        .copied()
        .filter(|&block| loops.depth(block) == 0)
        .map(|block| crate::text::block_label(".L", &ir.name, block))
        .collect()
}

pub(super) fn sizes_with_call_return(instruction: &Instruction) -> Option<(usize, usize)> {
    let size = |instruction| keel_asm::x86::instruction_size(instruction).ok().flatten();
    let original = size(instruction)?;
    if instruction
        .operands
        .iter()
        .any(|operand| matches!(operand, Operand::Memory(memory) if memory.base == Some(r64(4))))
    {
        let mut helper = instruction.clone();
        adjust_stack(&mut helper);
        return Some((original, size(&helper)?));
    }
    Some((original, original))
}

/// Keep RSP-relative operands at the caller's addresses after CALL pushes its PC.
pub(super) fn adjust_stack(instruction: &mut Instruction) {
    for operand in &mut instruction.operands {
        if let Operand::Memory(memory) = operand
            && memory.base == Some(r64(4))
        {
            memory.displacement.expression.constant += RETURN_ADDRESS_BYTES;
        }
    }
}

pub(super) struct Frame {
    depth: Option<usize>,
    bias: Option<i128>,
    pub(super) can_push_return: bool,
}

impl Frame {
    pub(super) fn new(ir: &keel_ir::Function, frame: &FrameDebug) -> Self {
        // The static frame includes the push of the caller's RBP. RBP
        // initially names the saved word, above the rest of the frame.
        let can_push_return = !ir.attrs.preserve_memory_faults
            && !ir.attrs.naked
            && !ir.attrs.interrupt
            && !ir.sig.returns_twice
            && !ir.layout_insts().any(|(_, i)| {
                matches!(
                    ir.inst_data(i),
                    InstData::Intrinsic {
                        id: Intrinsic::FrameAddress
                            | Intrinsic::StackSave
                            | Intrinsic::StackRestore,
                        ..
                    }
                )
            });
        let depth = frame
            .static_bytes
            .checked_sub(8)
            .filter(|_| can_push_return);
        Self {
            depth,
            bias: None,
            can_push_return,
        }
    }

    pub(super) fn cfi(&mut self, cfi: &Cfi) {
        match cfi {
            Cfi::DefCfaRegister(register) => self.bias = (*register == 6).then_some(0),
            Cfi::DefCfa { register, offset } => {
                self.bias = (*register == 6).then_some(i128::from(*offset) - 16);
            }
            Cfi::Start | Cfi::End => self.bias = None,
            _ => {}
        }
    }

    pub(super) fn stack_floor(&self) -> Option<i128> {
        Some(self.bias? - self.depth? as i128)
    }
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
            Some(NEAR_TRANSFER_BYTES)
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

fn movable_setup(instruction: &Instruction, frame_floor: Option<i128>) -> bool {
    if !super::late_tails::can_share(instruction) {
        return false;
    }
    let is_lea = instruction.opcode == Opcode::Lea;
    let register_load = matches!(
        instruction.opcode,
        Opcode::Mov
            | Opcode::Movsx
            | Opcode::Movsxd
            | Opcode::Movzx
            | Opcode::Movsd
            | Opcode::Movss
            | Opcode::Movq
    ) && matches!(instruction.operands.first(), Some(Operand::Register(_)));
    instruction.operands.iter().all(|operand| match operand {
        Operand::Register(reg) => {
            reg.class != RegisterClass::Rip && !(reg.class == RegisterClass::Gpr && reg.number == 4)
        }
        Operand::Immediate(_) => true,
        Operand::Memory(memory) => {
            let offset = memory.displacement.expression.constant;
            if memory.segment.is_some() {
                return false;
            }
            if memory.base == Some(r64(4)) {
                // Accesses above the new return slot see the original stack.
                return (is_lea || register_load)
                    && memory.index.is_none()
                    && (0..=i128::from(i32::MAX) - RETURN_ADDRESS_BYTES).contains(&offset);
            }
            if is_lea {
                return memory
                    .base
                    .into_iter()
                    .chain(memory.index)
                    .all(|reg| reg.class == RegisterClass::Gpr && reg.number != 4);
            }
            register_load
                && memory.index.is_none()
                && memory
                    .base
                    .is_some_and(|reg| reg.class == RegisterClass::Gpr && reg.number == 5)
                && frame_floor.is_some_and(|floor| offset >= floor)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_asm_ir::x86::parse_program;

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
            assert_eq!(movable_setup(instruction, Some(-32)), with_frame, "{text}");
            assert_eq!(movable_setup(instruction, None), without_frame, "{text}");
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
