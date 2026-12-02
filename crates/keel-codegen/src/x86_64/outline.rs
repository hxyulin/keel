//! Shared x86-64 rules for call-setup and straight-line outlines.
use super::{FrameDebug, asm_arg, r64, symbol_address};
use crate::{CodegenGoal, outlining};
use keel_asm_ir::x86::{Instruction, Modifier, Opcode, Operand, RegisterClass};
use keel_asm_ir::{Cfi, Directive, Item, Program};
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{Function, InstData, Intrinsic, Module};
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::ops::Range;

pub(super) const CALL_BYTES: usize = 5;
const RETURN_ADDRESS_BYTES: i128 = 8;

pub(super) struct Site {
    pub function: usize,
    pub items: Range<usize>,
    pub outside_loop: bool,
}

#[derive(Default)]
pub(super) struct Group {
    pub original: usize,
    pub helper: usize,
    pub sites: Vec<Site>,
}

impl Group {
    fn savings(&self) -> usize {
        outlining::savings(self.original, CALL_BYTES, self.helper, self.sites.len())
    }

    fn rank(&self) -> (Reverse<usize>, usize, usize, usize) {
        let first = &self.sites[0];
        (
            Reverse(self.savings()),
            first.function,
            first.items.start,
            first.items.end,
        )
    }

    fn exclude_claimed(&mut self, edits: &[Edits]) {
        outlining::retain_disjoint(
            &mut self.sites,
            |site| (site.function, site.items.clone()),
            |function, range| outlining::overlaps(&edits[function].0, range, |(end, _)| *end),
        );
    }
}

#[derive(Clone, Default)]
struct Edits(BTreeMap<usize, (usize, String)>);

impl Edits {
    fn add(&mut self, site: Site, label: &str) {
        self.0
            .insert(site.items.start, (site.items.end, label.to_owned()));
    }

    fn apply(self, function: &mut Program, keep_comments: bool) {
        if self.0.is_empty() {
            return;
        }

        let mut items = std::mem::take(&mut function.items).into_iter();
        let mut position = 0;
        for (start, (end, label)) in self.0 {
            function.items.extend(items.by_ref().take(start - position));
            function.x86_instruction(Instruction {
                opcode: Opcode::Call,
                operands: vec![asm_arg(symbol_address(&label, Modifier::None))],
                lock: false,
            });
            let replaced = items.by_ref().take(end - start);
            function.items.extend(
                replaced.filter(|item| keep_comments && !matches!(item, Item::X86Instruction(_))),
            );
            position = end;
        }
        function.items.extend(items);
    }
}

pub(super) fn select(
    module: &Module,
    functions: &mut [Program],
    mut groups: Vec<Group>,
    kind: Kind,
    count: &mut usize,
) -> Program {
    let (prefix, min_group, min_module) = match kind {
        Kind::CallSetup => (".Lkeel_call_setup_", 4, 0),
        Kind::Sequence {
            outside_loops: true,
        } => (".Lkeel_sequence_", 4, 32),
        Kind::Sequence {
            outside_loops: false,
        } => (".Lkeel_sequence_", 64, 4096),
    };
    let mut helpers = Program::new();
    groups.retain(|group| group.savings() >= min_group);
    groups.sort_unstable_by_key(Group::rank);
    if groups.is_empty() {
        return helpers;
    }

    let tail_call = matches!(kind, Kind::CallSetup);
    let labels = labels(module, functions);
    let mut edits = vec![Edits::default(); functions.len()];
    let mut savings = 0;
    for mut group in groups {
        group.exclude_claimed(&edits);
        // Adding a branch to a hot loop costs more than replacing one outside.
        if tail_call && group.savings() < 16 {
            group.sites.retain(|site| site.outside_loop);
        }
        if group.savings() < min_group {
            continue;
        }
        savings += group.savings();
        let label = outlining::fresh_name(&labels, prefix, count);
        helpers.label(label.clone());
        copy_body(&mut helpers, functions, &group.sites[0], tail_call);
        if !tail_call {
            helpers.x86_instruction(Instruction {
                opcode: Opcode::Ret,
                operands: Vec::new(),
                lock: false,
            });
        }
        for site in group.sites {
            let function = site.function;
            edits[function].add(site, &label);
        }
    }
    if savings < min_module {
        return Program::new();
    }
    drop(labels);
    for (function, edits) in functions.iter_mut().zip(edits) {
        edits.apply(function, tail_call);
    }
    helpers
}

fn labels<'a>(module: &'a Module, functions: &'a [Program]) -> FxHashSet<&'a str> {
    functions
        .iter()
        .flat_map(|program| &program.items)
        .filter_map(|item| match item {
            Item::Label(name) => Some(name.as_str()),
            _ => None,
        })
        .chain(outlining::external_names(module))
        .collect()
}

pub(super) fn frame_row(helpers: &mut Program) {
    if !helpers.items.is_empty() {
        // The helpers leave the caller's stack and return address in place.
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
                    offset: RETURN_ADDRESS_BYTES as u64,
                }),
            ]
            .map(Item::Directive),
        );
        helpers.directive(Directive::Cfi(Cfi::End));
    }
}

fn copy_body(helpers: &mut Program, functions: &[Program], site: &Site, tail_call: bool) {
    helpers.items.extend(
        functions[site.function].items[site.items.clone()]
            .iter()
            .filter_map(|item| {
                let Item::X86Instruction(instruction) = item else {
                    return None;
                };
                let mut instruction = instruction.clone();
                if tail_call && instruction.opcode == Opcode::Call {
                    instruction.opcode = Opcode::Jmp;
                }
                adjust_stack(&mut instruction);
                Some(Item::X86Instruction(instruction))
            }),
    );
}

pub(super) fn eligible(ir: &Function, max_insts: Option<usize>) -> bool {
    !ir.weak_odr
        && !ir.attrs.optnone
        && crate::emission::function_goal(&ir.attrs, CodegenGoal::Size) == CodegenGoal::Size
        && crate::emission::elf_text_section(&ir.attrs, &ir.name, false) == ".text"
        && max_insts.is_none_or(|max| ir.layout_insts().take(max + 1).count() <= max)
        && !(ir.num_blocks() >= 64
            && ir
                .layout_insts()
                .any(|(_, inst)| crate::dispatch_tail::is_large_dense_switch(ir, inst)))
}

pub(super) fn non_loop_blocks(ir: &Function) -> FxHashSet<String> {
    outlining::loop_blocks(ir, false, |block| {
        crate::text::block_label(".L", &ir.name, block)
    })
}

#[derive(Clone, Copy)]
pub(super) enum Kind {
    CallSetup,
    Sequence { outside_loops: bool },
}

impl Kind {
    pub fn sizes<'a>(
        self,
        instruction: &'a Instruction,
        floor: Option<i128>,
        cache: &mut FxHashMap<&'a Instruction, Option<(usize, usize)>>,
    ) -> Option<(usize, usize)> {
        if self.movable(instruction, floor) {
            return *cache
                .entry(instruction)
                .or_insert_with(|| sizes_with_call_return(instruction));
        }
        if matches!(
            self,
            Self::Sequence {
                outside_loops: false
            }
        ) {
            return None;
        }
        super::late_tails::symbolic_lea_size(instruction, Default::default())
            .map(|size| (size, size))
    }

    pub fn movable(self, instruction: &Instruction, floor: Option<i128>) -> bool {
        if !super::late_tails::can_share(instruction) {
            return false;
        }
        let is_lea = instruction.opcode == Opcode::Lea;
        let call_setup = matches!(self, Self::CallSetup);
        let flexible_address = !matches!(
            self,
            Self::Sequence {
                outside_loops: false
            }
        );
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
                reg.class != RegisterClass::Rip
                    && !(reg.class == RegisterClass::Gpr && reg.number == 4)
            }
            Operand::Immediate(_) => true,
            Operand::Memory(memory) => {
                if memory.segment.is_some() {
                    return false;
                }
                let offset = memory.displacement.expression.constant;
                if memory.base == Some(r64(4)) {
                    // The helper can address the caller's stack above the new return slot.
                    return flexible_address
                        && (!call_setup || is_lea || register_load)
                        && memory.index.is_none()
                        && (0..=i128::from(i32::MAX) - RETURN_ADDRESS_BYTES).contains(&offset);
                }
                if is_lea && flexible_address {
                    return memory
                        .base
                        .into_iter()
                        .chain(memory.index)
                        .all(|reg| reg.class == RegisterClass::Gpr && reg.number != 4);
                }
                // Accesses through RBP must start within the allocated frame.
                let frame_base = if call_setup {
                    memory
                        .base
                        .is_some_and(|reg| reg.class == RegisterClass::Gpr && reg.number == 5)
                } else {
                    memory.base == Some(r64(5))
                };
                memory.index.is_none()
                    && frame_base
                    && (is_lea
                        || (!call_setup || register_load)
                            && floor.is_some_and(|floor| offset >= floor))
            }
        })
    }
}

fn sizes_with_call_return(instruction: &Instruction) -> Option<(usize, usize)> {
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
fn adjust_stack(instruction: &mut Instruction) {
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
