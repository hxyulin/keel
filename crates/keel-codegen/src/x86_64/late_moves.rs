//! Remove redundant physical register copies within straight-line code.
use keel_asm::x86::InstructionSizer;
use keel_asm_ir::x86::{Instruction, Modifier, Opcode, Operand, Register, RegisterClass};
use keel_asm_ir::{Directive, Item, Program};
use keel_ir::fxhash::FxHashMap;

pub(super) const C_RETURN_GPRS: u32 = (1 << 0) | (1 << 2);

pub(super) fn compact(
    program: &mut Program,
    across_blocks: bool,
    return_gprs: u32,
    call_inputs: &[Option<u64>],
) {
    // A bit is set when the incoming register value is overwritten before
    // any read in the rest of the sequence. Labels and instructions whose
    // implicit effects we do not model end the sequence.
    let mut dead = 0;
    let mut live = across_blocks.then(|| live_after(&program.items, return_gprs, call_inputs));
    let mut removed = Vec::new();
    for index in (0..program.items.len()).rev() {
        let (prefix, tail) = program.items.split_at_mut(index);
        let item = &tail[0];
        if comment(item) {
            continue;
        }
        // A logical operation sets the same flags as testing its result
        // at the same width. Only comments may separate the two.
        if let Item::X86Instruction(test) = item
            && test.opcode == Opcode::Test
            && let [Operand::Register(lhs), Operand::Register(rhs)] = test.operands.as_slice()
            && lhs == rhs
            && lhs.class == RegisterClass::Gpr
            && let Some(Item::X86Instruction(prev)) = prefix.iter().rev().find(|i| !comment(i))
            && matches!(prev.opcode, Opcode::And | Opcode::Or | Opcode::Xor)
            && prev.operands.first() == Some(&Operand::Register(*lhs))
        {
            removed.push(index);
            continue;
        }
        let Some((opcode, dst, src)) = operands(item) else {
            dead = dead_before(item, dead);
            continue;
        };
        let Operand::Register(dst) = dst else {
            dead &= !(reads(dst) | reads(src));
            continue;
        };
        let written = register_mask(*dst);
        if dead & written != 0 && (opcode == Opcode::Lea || !matches!(src, Operand::Memory(_))) {
            removed.push(index);
            continue;
        }
        if opcode == Opcode::Mov
            && let Operand::Register(src) = src
            && (dead & register_mask(*src) != 0
                || live
                    .as_ref()
                    .is_some_and(|live| live[index] & both_halves(register_mask(*src)) == 0))
            && let Some(producer) = retarget_before_copy(prefix, *src, *dst, across_blocks)
        {
            if let Some(live) = &mut live {
                // The producer now supplies the final destination directly.
                // Its value can be live before the original copy's position.
                for after in &mut live[producer..index] {
                    *after |= both_halves(written);
                }
            }
            removed.push(index);
            continue;
        }
        dead = (dead | written) & !reads(src);
        if let Some(live) = &live
            && live[index] & upper_half(written) == 0
            && let Item::X86Instruction(inst) = &mut tail[0]
            && let Some([dst, src]) = copy_registers(inst)
            && dst.number < 8
            && src.number < 8
        {
            // These register encodings need no REX prefix at 32 bits.
            inst.operands[0] = Operand::Register(Register { width: 32, ..dst });
            inst.operands[1] = Operand::Register(Register { width: 32, ..src });
        }
    }
    remove_marked(program, removed.into_iter().rev());
}

/// Read the original register until the copy's destination is overwritten.
/// In particular, leave a scalar call result in RAX for subsequent loads.
pub(super) fn forward(
    program: &mut Program,
    sizer: &mut InstructionSizer,
    across_blocks: bool,
    return_gprs: u32,
    call_inputs: &[Option<u64>],
) {
    let mut live = across_blocks.then(|| live_after(&program.items, return_gprs, call_inputs));
    let mut removed = Vec::new();
    let mut size = |inst: &Instruction| sizer.size(inst).ok().flatten();
    let mut edits = Vec::new();
    for start in 0..program.items.len() {
        let (head, tail) = program.items.split_at_mut(start + 1);
        let Some((Opcode::Mov, Operand::Register(dst), Operand::Register(src))) =
            operands(&head[start])
        else {
            continue;
        };
        if dst.width != src.width || dst == src || matches!(src.number, 4 | 5) {
            continue;
        }
        edits.clear();
        let Item::X86Instruction(copy) = &head[start] else {
            unreachable!("recognized a register copy");
        };
        let mut budget = None;
        let mut source_unchanged = true;
        let destination = register_mask(*dst);
        let source = register_mask(*src);
        let mut width = dst.width;
        if width == 32
            && let Some((index, Item::X86Instruction(previous))) = head[..start]
                .iter()
                .enumerate()
                .rev()
                .find(|(_, item)| !comment(item))
            && removed.last() != Some(&index)
            && !previous.lock
            && effects(previous).is_some_and(|(write, _)| write == Some(*src))
        {
            // A preceding 32-bit write has already zeroed the source's
            // high half, so the MOV is redundant even for 64-bit reads.
            width = 64;
        }
        // Track only a short region whose register effects and exit we know.
        for (index, item) in tail
            .iter()
            .enumerate()
            .filter(|(_, item)| !comment(item))
            .take(12)
        {
            if live
                .as_ref()
                .is_some_and(|live| live[start + index] & both_halves(destination) == 0)
            {
                removed.push(start);
                break;
            }
            let Item::X86Instruction(inst) = item else {
                break;
            };
            if inst.lock {
                break;
            }
            if inst.opcode == Opcode::Ret
                && inst.operands.is_empty()
                && destination & (CALLER_SAVED_GPRS & !return_gprs) != 0
            {
                // SysV does not return or preserve any of these registers.
                removed.push(start);
                break;
            }
            let Some((write, read_start)) = effects(inst) else {
                break;
            };
            let writes_dst = write.is_some_and(|reg| register_mask(reg) & destination != 0);
            if writes_dst && (read_start == 0 || write.is_some_and(|reg| reg.width < 32)) {
                break;
            }
            if inst.operands[read_start..]
                .iter()
                .any(|arg| reads(arg) & destination != 0)
            {
                if !source_unchanged {
                    break;
                }
                // The shift-count register is fixed, even when the value
                // copied into it remains available in a different register.
                if matches!(
                    (inst.opcode, inst.operands.as_slice()),
                    (
                        Opcode::Shl | Opcode::Shr | Opcode::Sar | Opcode::Rol | Opcode::Ror,
                        [_, Operand::Register(count)]
                    ) if register_mask(*count) & destination != 0
                ) {
                    break;
                }
                let remaining = match budget {
                    Some(bytes) => bytes,
                    None => {
                        let Some(bytes) = size(copy) else {
                            break;
                        };
                        bytes as i32
                    }
                };
                let mut replacement = inst.clone();
                if !replacement.operands[read_start..]
                    .iter_mut()
                    .all(|arg| replace_read(arg, Register { width, ..*dst }, src.number))
                {
                    break;
                }
                let (Some(original), Some(new)) = (size(inst), size(&replacement)) else {
                    break;
                };
                let remaining = remaining + original as i32 - new as i32;
                if remaining <= 0 {
                    break;
                }
                budget = Some(remaining);
                edits.push((index, replacement));
            }
            if writes_dst {
                removed.push(start);
                break;
            }
            source_unchanged &= write.is_none_or(|reg| register_mask(reg) & source == 0);
        }
        if removed.last() == Some(&start) {
            if budget.is_none() && size(copy).is_none() {
                removed.pop();
                continue;
            }
            if let Some(live) = &mut live
                && let Some(&(last, _)) = edits.last()
            {
                // Forwarding adds reads of the source within this window.
                // Preserve those reads when checking later copies; removed
                // reads may remain in the old, conservative live sets.
                let source_bits = if width == 32 {
                    u64::from(source)
                } else {
                    both_halves(source)
                };
                for after in &mut live[start..start + last + 1] {
                    *after |= source_bits;
                }
            }
            for (index, inst) in edits.drain(..) {
                tail[index] = Item::X86Instruction(inst);
            }
        }
    }
    remove_marked(program, removed.into_iter());
}

/// Use a load as a nearby instruction's memory operand when its temporary dies.
pub(super) fn fold_loads(
    program: &mut Program,
    sizer: &mut InstructionSizer,
    return_gprs: u32,
    call_inputs: &[Option<u64>],
    preserve_compare_branch_fusion: bool,
) {
    let live = live_after(&program.items, return_gprs, call_inputs);
    let mut removed = Vec::new();
    for (index, &live_after) in live.iter().enumerate() {
        let (prefix, tail) = program.items.split_at_mut(index);
        let [Item::X86Instruction(consumer), following @ ..] = tail else {
            continue;
        };
        if preserve_compare_branch_fusion
            && matches!(
                (consumer.opcode, consumer.operands.as_slice()),
                (Opcode::Cmp, [Operand::Register(_), Operand::Immediate(_)])
            )
            && flags_may_be_read(following, true)
        {
            // A CMP with both a memory operand and an immediate loses
            // compare/branch fusion on Intel and cost more on Zen 5.
            continue;
        }
        const LOAD_WINDOW: usize = 4;
        let mut touched = 0;
        for (load, item) in prefix
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, item)| !comment(item))
            .take(LOAD_WINDOW)
        {
            let Item::X86Instruction(producer) = item else {
                break;
            };
            if let [Operand::Register(temp), Operand::Memory(address)] =
                producer.operands.as_slice()
                && touched
                    & (register_mask(*temp)
                        | address.base.map_or(0, register_mask)
                        | address.index.map_or(0, register_mask))
                    == 0
                && let Some(replacement) = memory_operand(producer, consumer, live_after, sizer)
            {
                *consumer = replacement;
                removed.push(load);
                break;
            }
            // Other accesses and instructions that may fault stay in order.
            // An intervening instruction must also leave the address and the
            // temporary untouched.
            let register_math = matches!(
                producer.opcode,
                Opcode::Add
                    | Opcode::Sub
                    | Opcode::And
                    | Opcode::Or
                    | Opcode::Xor
                    | Opcode::Cmp
                    | Opcode::Test
                    | Opcode::Inc
                    | Opcode::Dec
                    | Opcode::Neg
                    | Opcode::Not
            ) && !producer.lock
                && producer
                    .operands
                    .iter()
                    .all(|arg| !matches!(arg, Operand::Memory(_)))
                && producer
                    .operands
                    .first()
                    .is_none_or(|arg| reads(arg) & ((1 << 4) | (1 << 5)) == 0);
            if !register_setup(producer) && !register_math {
                break;
            }
            touched |= producer
                .operands
                .iter()
                .fold(0, |bits, arg| bits | reads(arg));
        }
    }
    remove_marked(program, removed.into_iter());
}

fn flags_may_be_read(items: &[Item], branch_only: bool) -> bool {
    for item in items {
        match item {
            Item::Label(_) | Item::Directive(Directive::Cfi(_)) => continue,
            _ if comment(item) => continue,
            Item::X86Instruction(inst) if !inst.lock => match inst.opcode {
                Opcode::Mov
                | Opcode::Movabs
                | Opcode::Movsx
                | Opcode::Movsxd
                | Opcode::Movzx
                | Opcode::Lea => continue,
                Opcode::Setcc(_) | Opcode::Cmovcc(_) if branch_only => continue,
                Opcode::Add
                | Opcode::Sub
                | Opcode::And
                | Opcode::Or
                | Opcode::Xor
                | Opcode::Cmp
                | Opcode::Test
                | Opcode::Neg
                | Opcode::Ret
                | Opcode::Ud2 => return false,
                _ => return true,
            },
            _ => return true,
        }
    }
    true
}

fn memory_operand(
    load: &Instruction,
    consumer: &Instruction,
    live_after: u64,
    sizer: &mut InstructionSizer,
) -> Option<Instruction> {
    let (
        Opcode::Mov | Opcode::Movsx | Opcode::Movsxd | Opcode::Movzx,
        false,
        [Operand::Register(temp), Operand::Memory(mem)],
    ) = (load.opcode, load.lock, load.operands.as_slice())
    else {
        return None;
    };
    if temp.class != RegisterClass::Gpr
        || temp.high_byte
        || matches!(temp.number, 4 | 5)
        || (load.opcode == Opcode::Mov && temp.width != mem.width)
        || mem.width > temp.width
        || !matches!(mem.width, 8 | 16 | 32 | 64)
        || (mem
            .base
            .is_some_and(|base| base.class == RegisterClass::Rip)
            && (mem.displacement.expression.add.is_none()
                || mem.displacement.expression.subtract.is_some()))
        || consumer.lock
    {
        return None;
    }
    // An extending load and its memory operand agree in the low bits.
    // Consumers of the full extended value still need the conversion.
    let narrow = &Register {
        width: mem.width,
        ..*temp
    };
    let self_test = matches!(
        (consumer.opcode, consumer.operands.as_slice()),
        (Opcode::Test, [Operand::Register(lhs), Operand::Register(rhs)])
            if lhs == narrow && rhs == narrow
    );
    let (index, writes_temp) = match (consumer.opcode, consumer.operands.as_slice()) {
        (Opcode::Cmp, [Operand::Register(reg), rhs])
            if reg == narrow
                && !matches!(rhs, Operand::Memory(_))
                && reads(rhs) & register_mask(*temp) == 0 =>
        {
            (0, false)
        }
        (Opcode::Test, [Operand::Register(reg), Operand::Immediate(_)]) if reg == narrow => {
            (0, false)
        }
        (Opcode::Test, [_, _]) if self_test => (0, false),
        (
            Opcode::Mov | Opcode::Movsx | Opcode::Movsxd | Opcode::Movzx | Opcode::Movq,
            [Operand::Register(dst), Operand::Register(reg)],
        ) if reg == narrow => (
            1,
            register_mask(*dst) == register_mask(*temp) && dst.width >= 32,
        ),
        (
            Opcode::Add
            | Opcode::Adc
            | Opcode::Sub
            | Opcode::Sbb
            | Opcode::And
            | Opcode::Or
            | Opcode::Xor
            | Opcode::Cmp
            | Opcode::Test
            | Opcode::Imul
            | Opcode::Cmovcc(_),
            [Operand::Register(dst), Operand::Register(reg)],
        ) if reg == narrow && register_mask(*dst) != register_mask(*temp) => (1, false),
        (Opcode::Push, [Operand::Register(reg)]) if reg == narrow => (0, false),
        _ => return None,
    };
    if !writes_temp && live_after & both_halves(register_mask(*temp)) != 0 {
        return None;
    }
    // A register source never faults. The memory form performs the same
    // exact-width load before computing its result, including for CMOV.
    let mut replacement = consumer.clone();
    replacement.operands[index] = Operand::Memory(mem.clone());
    if self_test {
        replacement.operands[1] = super::asm_arg(-1i128);
    } else if consumer.opcode == Opcode::Test && index == 1 {
        replacement.operands.swap(0, 1);
    }
    let mut size = |inst: &Instruction| sizer.size(inst).ok().flatten();
    (size(&replacement)? < size(load)? + size(consumer)?).then_some(replacement)
}

const ALL_GPRS: u64 = u64::MAX;
const ARGUMENT_GPRS: u32 =
    (1 << 0) | (1 << 1) | (1 << 2) | (1 << 6) | (1 << 7) | (1 << 8) | (1 << 9);
const CALLER_SAVED_GPRS: u32 = ARGUMENT_GPRS | (1 << 10) | (1 << 11);

struct Flow {
    reads: u64,
    writes: u64,
    fallthrough: bool,
    label: bool,
    target: Option<usize>,
    copy_upper: [u32; 2],
}

impl Flow {
    fn update(&self, index: usize, before: &mut [u64], after: &mut [u64]) -> bool {
        let live = (if self.fallthrough {
            before[index + 1]
        } else {
            0
        }) | self.target.map_or(0, |target| before[target]);
        after[index] = live;
        let [dst, src] = self.copy_upper;
        let upper_source = if live & upper_half(dst) != 0 {
            upper_half(src)
        } else {
            0
        };
        let value = self.reads | upper_source | (live & !self.writes);
        let changed = value != before[index];
        before[index] = value;
        changed
    }
}

fn upper_half(mask: u32) -> u64 {
    u64::from(mask) << 32
}

fn both_halves(mask: u32) -> u64 {
    upper_half(mask) | u64::from(mask)
}

pub(super) fn gpr_read(register: u8, full_width: bool) -> u64 {
    let mask = 1u32 << register;
    if full_width {
        both_halves(mask)
    } else {
        u64::from(mask)
    }
}

/// Translate emitted item indices to call order before the late passes
/// change any item positions. These passes leave calls in their original order.
pub(super) fn call_inputs(program: &Program, sites: &[(usize, u64)]) -> Vec<Option<u64>> {
    if sites.is_empty() {
        return Vec::new();
    }
    let mut sites = sites.iter().copied().peekable();
    program
        .items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            matches!(
                item,
                Item::X86Instruction(Instruction {
                    opcode: Opcode::Call,
                    lock: false,
                    ..
                })
            )
        })
        .map(|(index, _)| sites.next_if(|(at, _)| *at == index).map(|(_, mask)| mask))
        .collect()
}

fn copy_registers(inst: &Instruction) -> Option<[Register; 2]> {
    let (Opcode::Mov, false, [Operand::Register(dst), Operand::Register(src)]) =
        (inst.opcode, inst.lock, inst.operands.as_slice())
    else {
        return None;
    };
    [dst, src]
        .into_iter()
        .all(|r| r.class == RegisterClass::Gpr && r.width == 64 && !matches!(r.number, 4 | 5))
        .then_some([*dst, *src])
}

fn read_bits(arg: &Operand) -> u64 {
    let register = |reg: Register| {
        let mask = register_mask(reg);
        if reg.width == 64 {
            both_halves(mask)
        } else {
            u64::from(mask)
        }
    };
    match arg {
        Operand::Register(reg) => register(*reg),
        Operand::Memory(mem) => mem.base.map_or(0, register) | mem.index.map_or(0, register),
        Operand::Immediate(_) => 0,
    }
}

/// Find an exact low-byte or low-word mask whose flags die unused.
/// Table lookups can shift the other input before masking the index.
fn low_mask(items: &[Item], dest: Register) -> Option<(usize, u16)> {
    let mut next = items.iter().enumerate().filter(|(_, item)| !comment(item));
    let mut candidate = next.next()?;
    if let Item::X86Instruction(inst) = candidate.1
        && !inst.lock
        && matches!(inst.opcode, Opcode::Shr | Opcode::Shl | Opcode::Sar)
        && let [Operand::Register(r), Operand::Immediate(_)] = inst.operands.as_slice()
        && register_mask(*r) != register_mask(dest)
    {
        candidate = next.next()?;
    }
    let (index, Item::X86Instruction(inst)) = candidate else {
        return None;
    };
    let [Operand::Register(r), Operand::Immediate(imm)] = inst.operands.as_slice() else {
        return None;
    };
    if inst.opcode != Opcode::And
        || inst.lock
        || *r != dest
        || imm.modifier != Modifier::None
        || imm.expression.add.is_some()
        || imm.expression.subtract.is_some()
    {
        return None;
    }
    let width = match imm.expression.constant {
        255 => 8,
        65535 => 16,
        _ => return None,
    };
    (!flags_may_be_read(&items[index + 1..], false)).then_some((index, width))
}

/// Shorten copies and zero extensions when the source is already narrow.
pub(super) fn shorten_zero_extended(program: &mut Program) {
    // Numbers of potentially nonzero low bits. Unknown writes and control
    // flow end the straight-line proof.
    let mut bits = [64; 32];
    let mut removed = Vec::new();
    for index in 0..program.items.len() {
        let (item, following) = program.items[index..].split_first_mut().unwrap();
        if comment(item) || removed.last() == Some(&index) {
            continue;
        }
        let Item::X86Instruction(inst) = item else {
            bits.fill(64);
            continue;
        };
        let Some((dest, _)) = effects(inst).filter(|_| !inst.lock) else {
            bits.fill(64);
            continue;
        };
        let Some(dest) = dest else {
            continue;
        };
        let target = register_mask(dest).trailing_zeros() as usize;
        // A partial write preserves the known zeros above the mask. Keep
        // full-register zero idioms and never change the width of a load.
        if matches!(inst.opcode, Opcode::Xor | Opcode::Or)
            && matches!(dest.width, 32 | 64)
            && bits[target] <= 16
            && let [Operand::Register(dst), Operand::Register(src)] = inst.operands.as_mut_slice()
            && src.class == RegisterClass::Gpr
            && src.width == dest.width
            && *src != dest
            && let Some((offset, width)) = low_mask(following, dest)
            && bits[target] <= width
        {
            dst.width = width;
            src.width = width;
            removed.push(index + 1 + offset);
            bits[target] = width;
            continue;
        }
        let source = inst.operands.get(1);
        let width = match (inst.opcode, source) {
            (Opcode::Mov | Opcode::Movabs, Some(Operand::Immediate(addr)))
                if addr.modifier == Modifier::None
                    && addr.expression.add.is_none()
                    && addr.expression.subtract.is_none()
                    && u32::try_from(addr.expression.constant).is_ok()
                    && (dest.width != 64
                        || inst.opcode == Opcode::Movabs
                        || i32::try_from(addr.expression.constant).is_ok()) =>
            {
                32 - (addr.expression.constant as u32).leading_zeros() as u16
            }
            (Opcode::Mov, Some(Operand::Register(src)))
                if src.class == RegisterClass::Gpr && !src.high_byte =>
            {
                bits[usize::from(src.number)]
            }
            (Opcode::Movzx, Some(Operand::Memory(mem))) if matches!(mem.width, 8 | 16) => mem.width,
            (Opcode::Movzx, Some(Operand::Register(src))) if src.class == RegisterClass::Gpr => {
                let src = *src;
                let available = bits[register_mask(src).trailing_zeros() as usize];
                if !src.high_byte && available <= src.width && dest.width >= 32 {
                    if dest.number == src.number {
                        removed.push(index);
                        continue;
                    }
                    inst.opcode = Opcode::Mov;
                    inst.operands[0] = Operand::Register(Register { width: 32, ..dest });
                    inst.operands[1] = Operand::Register(Register { width: 32, ..src });
                    available
                } else {
                    src.width
                }
            }
            (Opcode::Xor | Opcode::Sub, Some(Operand::Register(src))) if *src == dest => 0,
            _ => dest.width,
        };
        if let Some([dst, src]) = copy_registers(inst)
            && dst.number < 8
            && src.number < 8
            && width <= 32
        {
            inst.operands[0] = Operand::Register(Register { width: 32, ..dst });
            inst.operands[1] = Operand::Register(Register { width: 32, ..src });
        }
        bits[target] = if dest.width >= 32 {
            width.min(dest.width)
        } else {
            let written_bits = if dest.high_byte { 16 } else { dest.width };
            written_bits.max(bits[target])
        };
    }
    remove_marked(program, removed.into_iter());
}

/// Cache the comparison word across a short byte scan. Check the final
/// instructions so edge copies, reloads and alternate entries are visible.
pub(super) fn hoist_scan_words(program: &mut Program, func: &keel_ir::Function) {
    use keel_ir::{InstData, Type};
    // Only direct control flow and integer leaves. No allocated value or
    // incoming vararg needs XMM0, which saves two REX prefixes in the loop.
    if func.sig.variadic
        || !func
            .value_types()
            .all(|ty| matches!(ty, Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr))
        || func.layout_insts().any(|(_, i)| {
            let data = func.inst_data(i);
            data.call_args().is_some()
                || (data.is_terminator()
                    && !matches!(
                        data,
                        InstData::Jump { .. }
                            | InstData::Brif { .. }
                            | InstData::Return { .. }
                            | InstData::Trap
                    ))
        })
    {
        return;
    }
    let items = &mut program.items;
    // Work backwards so expanding a loop leaves earlier indices valid.
    for start in (0..items.len()).rev() {
        let [
            Item::Directive(Directive::Align(5)),
            Item::Label(header),
            ..,
        ] = &items[start..]
        else {
            continue;
        };
        let mut body = items
            .iter()
            .enumerate()
            .skip(start + 2)
            .filter(|(_, item)| !comment(item));
        let mut next = || {
            let (index, Item::X86Instruction(inst)) = body.next()? else {
                return None;
            };
            Some((index, inst.opcode, inst.operands.as_slice()))
        };
        use Operand::{Memory, Register as Reg};
        let (
            Some((setup, Opcode::Movq, [Reg(word), Reg(src)])),
            Some((load, Opcode::Movq, [Reg(data), Memory(_)])),
            Some((compare, Opcode::Pcmpeqb, [Reg(lhs), Reg(rhs)])),
            Some((extract, Opcode::Pmovmskb, [Reg(bits), Reg(result)])),
        ) = (next(), next(), next(), next())
        else {
            continue;
        };
        if *word != super::xmm(super::FS0)
            || *data != super::xmm(super::FS1)
            || word != lhs
            || data != rhs
            || result != word
            || src.class != RegisterClass::Gpr
            || register_mask(*bits) == register_mask(*src)
        {
            continue;
        }
        // Permit one fall-through latch. It must leave the search word
        // unchanged in both the source register and the cached XMM register.
        let mut inner = None;
        let mut back = None;
        for (index, item) in body.take(10) {
            match item {
                Item::Label(name) if inner.is_none() => inner = Some(name),
                Item::X86Instruction(inst) => match (inst.opcode, inst.operands.as_slice()) {
                    (Opcode::Test | Opcode::Cmp, _) => {}
                    (Opcode::Add | Opcode::Sub, [Reg(r), Operand::Immediate(_)])
                        if register_mask(*r) != register_mask(*src) => {}
                    (Opcode::Jcc(_), [Operand::Immediate(a)]) => {
                        if a.expression.add.as_ref() == Some(header) {
                            back = Some(index);
                            break;
                        }
                    }
                    _ => break,
                },
                _ => break,
            }
        }
        let Some(back) = back else { continue };
        // Every entry except this backedge must execute the setup.
        if items.iter().enumerate().any(|(index, item)| {
            let Item::X86Instruction(inst) = item else {
                return false;
            };
            if !matches!(inst.opcode, Opcode::Jcc(_) | Opcode::Jmp) {
                return false;
            }
            let [Operand::Immediate(a)] = inst.operands.as_slice() else {
                return true;
            };
            index != back
                && a.expression
                    .add
                    .as_ref()
                    .is_some_and(|name| name == header || inner == Some(name))
        }) {
            continue;
        }

        // PCMPEQB is symmetric. Overwrite the loaded bytes, not the word.
        let cached = *word;
        let temp = super::xmm(0);
        for (index, operand, reg) in [
            (load, 0, temp),
            (compare, 0, temp),
            (compare, 1, cached),
            (extract, 1, temp),
        ] {
            let Item::X86Instruction(inst) = &mut items[index] else {
                unreachable!()
            };
            inst.operands[operand] = Reg(reg);
        }
        items[start..=setup].rotate_right(1);
        // Rotation moved the alignment one slot forward.
        unroll_counted_scan(items, start + 1, load, back);
    }
}

/// Use one countdown and pointer update per 64 bytes. Each load stays
/// behind the preceding word's match branch, even for a full group.
fn unroll_counted_scan(items: &mut Vec<Item>, align: usize, load: usize, back: usize) {
    use super::{asm_arg, condition, memory, r8, r64, sized, symbol_address};
    use Operand::Register as Reg;

    const GROUP: i128 = 64;
    let Item::Label(header) = &items[align + 1] else {
        return;
    };
    // The loop falls through to its exit, or jumps there.
    let exit = match items.get(back + 1) {
        Some(Item::Label(exit)) => vec![asm_arg(exit)],
        Some(Item::X86Instruction(i)) if i.opcode == Opcode::Jmp => i.operands.clone(),
        _ => return,
    };
    // The caller checked the scan prefix and ruled out other entries.
    // Require the exact unsigned countdown before skipping any bounds checks.
    let body: Vec<_> = items[load..=back]
        .iter()
        .filter_map(|item| match item {
            Item::X86Instruction(inst) => Some(inst),
            _ => None,
        })
        .collect();
    let [read, compare, extract, test, hit, step, dec, cmp, branch] = body.as_slice() else {
        return;
    };
    let ([Reg(ptr), stride], [Reg(count), amount], [Reg(bits), _]) = (
        step.operands.as_slice(),
        dec.operands.as_slice(),
        extract.operands.as_slice(),
    ) else {
        return;
    };
    let low = Reg(r8(bits.number));
    let at = |offset| asm_arg(sized(memory(*ptr, offset), 64));
    if *ptr != r64(ptr.number)
        || *count != r64(count.number)
        || ptr == count
        || ptr.number == bits.number
        || count.number == bits.number
        || read.operands[1] != at(0)
        || test.opcode != Opcode::Test
        || test.operands != [low.clone(), low]
        || hit.opcode != Opcode::Jcc(condition("ne"))
        || step.opcode != Opcode::Add
        || stride != &asm_arg(8)
        || dec.opcode != Opcode::Sub
        || amount != stride
        || cmp.opcode != Opcode::Cmp
        || cmp.operands != dec.operands
        || branch.opcode != Opcode::Jcc(condition("ae"))
    {
        return;
    }

    let inst = |opcode, operands| {
        Item::X86Instruction(Instruction {
            opcode,
            operands,
            lock: false,
        })
    };
    let jump = |cc, label: &str| {
        inst(
            Opcode::Jcc(condition(cc)),
            vec![asm_arg(symbol_address(label, Modifier::None))],
        )
    };
    let group = format!("{header}_group");
    let fixup = |offset| format!("{group}_hit{offset}");
    let guard = inst(Opcode::Cmp, vec![Reg(*count), asm_arg(GROUP)]);
    // Keep the original loop for short inputs and the last one to seven words.
    let mut fast = vec![
        guard.clone(),
        jump("b", header),
        Item::Directive(Directive::Align(5)),
        Item::Label(group.clone()),
    ];
    for offset in (0..GROUP).step_by(8) {
        fast.push(inst(
            Opcode::Movq,
            vec![read.operands[0].clone(), at(offset)],
        ));
        for op in [*compare, *extract, *test] {
            fast.push(Item::X86Instruction(op.clone()));
        }
        fast.push(if offset == 0 {
            Item::X86Instruction((*hit).clone())
        } else {
            jump("ne", &fixup(offset))
        });
    }
    fast.extend([
        inst(Opcode::Add, vec![Reg(*ptr), asm_arg(GROUP)]),
        inst(Opcode::Sub, vec![Reg(*count), asm_arg(GROUP)]),
        guard,
        jump("ae", &group),
        Item::X86Instruction((*cmp).clone()),
        jump("ae", header),
        inst(Opcode::Jmp, exit),
    ]);

    // Share the cold exits. A hit at offset k falls through k/8 steps
    // to restore the original pointer and remaining count without changing flags.
    for offset in (1..GROUP / 8).rev() {
        fast.push(Item::Label(fixup(offset * 8)));
        for (reg, delta) in [(*ptr, 8), (*count, -8)] {
            fast.push(inst(
                Opcode::Lea,
                vec![Reg(reg), asm_arg(memory(reg, delta))],
            ));
        }
    }
    fast.push(inst(Opcode::Jmp, hit.operands.clone()));
    items.splice(align..=align, fast);
}

fn live_after(items: &[Item], return_gprs: u32, call_inputs: &[Option<u64>]) -> Vec<u64> {
    let mut call_inputs = call_inputs.iter().copied();
    analyze_liveness(items, ALL_GPRS, |inst, info| {
        let read_operands = |start| {
            inst.operands[start..]
                .iter()
                .fold(0, |mask, op| mask | read_bits(op))
        };
        match inst.opcode {
            Opcode::Call => {
                // Keep every possible input for calls emitted outside
                // typed lowering. An indirect target is an extra read.
                let args = call_inputs
                    .next()
                    .flatten()
                    .unwrap_or(both_halves(ARGUMENT_GPRS));
                info.reads = args | read_operands(0);
                info.writes = both_halves(CALLER_SAVED_GPRS);
            }
            Opcode::Ret => {
                info.reads =
                    (ALL_GPRS & !both_halves(CALLER_SAVED_GPRS)) | both_halves(return_gprs);
            }
            Opcode::Jmp | Opcode::Jcc(_) | Opcode::Ud2 => {}
            _ => {
                if let Some((write, start)) = effects(inst) {
                    info.reads = read_operands(start);
                    info.writes = write
                        .filter(|reg| reg.width >= 32)
                        .map_or(0, |reg| both_halves(register_mask(reg)));
                    if let Some([dst, src]) = copy_registers(inst) {
                        // A copy's upper input bits only matter when some
                        // continuation observes its upper output bits.
                        let source = register_mask(src);
                        info.reads &= !upper_half(source);
                        info.copy_upper = [register_mask(dst), source];
                    }
                }
            }
        }
    })
}

const CF: u64 = 1 << 0;
const PF: u64 = 1 << 1;
const AF: u64 = 1 << 2;
const ZF: u64 = 1 << 3;
const SF: u64 = 1 << 4;
const OF: u64 = 1 << 5;
const STATUS: u64 = CF | PF | AF | ZF | SF | OF;

/// Remove a comparison whose registers and flags are unchanged since the same
/// comparison, also below a branch that falls through.
fn remove_repeated_compares(program: &mut Program) {
    let mut last: Option<&Instruction> = None;
    let mut repeated = Vec::new();
    for (index, item) in program.items.iter().enumerate() {
        if comment(item) {
            continue;
        }
        let Item::X86Instruction(inst) = item else {
            last = None;
            continue;
        };
        if last == Some(inst) {
            repeated.push(index);
            continue;
        }
        let compared = matches!(inst.opcode, Opcode::Cmp | Opcode::Test)
            && !inst.lock
            && inst.operands.iter().all(|arg| match arg {
                Operand::Register(r) => r.class == RegisterClass::Gpr,
                Operand::Memory(_) => false,
                Operand::Immediate(_) => true,
            });
        if compared {
            last = Some(inst);
        } else if !matches!(inst.opcode, Opcode::Jcc(_)) {
            last = last.filter(|compare| {
                let inputs = compare
                    .operands
                    .iter()
                    .fold(0, |bits, arg| bits | reads(arg));
                !inst.lock
                    && preserves_status(inst.opcode)
                    && effects(inst).is_some_and(|(written, _)| {
                        written.is_none_or(|dst| register_mask(dst) & inputs == 0)
                    })
            });
        }
    }
    remove_marked(program, repeated.into_iter());
}

/// Reuse the flags on a physical register when every continuation agrees.
pub(super) fn reuse_result_flags(program: &mut Program) {
    remove_repeated_compares(program);
    let mut producer = None;
    let mut candidates = Vec::new();
    for (index, item) in program.items.iter().enumerate() {
        if comment(item) {
            continue;
        }
        let Item::X86Instruction(inst) = item else {
            producer = None;
            continue;
        };
        if inst.lock {
            producer = None;
            continue;
        }
        if let Some((register, flags)) = producer
            && zero_test(inst) == Some(register)
        {
            candidates.push((index, flags));
        }
        if preserves_status(inst.opcode) {
            producer = producer.filter(|(register, _)| {
                effects(inst).is_some_and(|(written, _)| {
                    written.is_none_or(|dst| register_mask(dst) != register_mask(*register))
                }) || inst.opcode == Opcode::Nop
            });
        } else {
            producer = result_flags(inst);
        }
    }
    if candidates.is_empty() {
        return;
    }
    let live = analyze_liveness(&program.items, STATUS, status_effects);
    remove_marked(
        program,
        candidates
            .into_iter()
            .filter_map(|(index, valid)| (live[index] & !valid == 0).then_some(index)),
    );
}

fn zero_test(inst: &Instruction) -> Option<Register> {
    match (inst.opcode, inst.operands.as_slice()) {
        (Opcode::Test, [Operand::Register(lhs), Operand::Register(rhs)]) if lhs == rhs => {
            Some(*lhs)
        }
        (Opcode::Cmp, [Operand::Register(lhs), Operand::Immediate(rhs)])
            if rhs.modifier == Modifier::None
                && rhs.expression.constant == 0
                && rhs.expression.add.is_none()
                && rhs.expression.subtract.is_none() =>
        {
            Some(*lhs)
        }
        _ => None,
    }
}

fn result_flags(inst: &Instruction) -> Option<(Register, u64)> {
    let Some(Operand::Register(dst)) = inst.operands.first() else {
        return None;
    };
    if dst.class != RegisterClass::Gpr {
        return None;
    }
    let flags = match inst.opcode {
        Opcode::And | Opcode::Or | Opcode::Xor => STATUS & !AF,
        Opcode::Add | Opcode::Sub | Opcode::Neg | Opcode::Inc | Opcode::Dec => ZF | SF,
        _ => return None,
    };
    Some((*dst, flags))
}

fn preserves_status(opcode: Opcode) -> bool {
    matches!(
        opcode,
        Opcode::Mov
            | Opcode::Movabs
            | Opcode::Movsx
            | Opcode::Movsxd
            | Opcode::Movzx
            | Opcode::Lea
            | Opcode::Movss
            | Opcode::Movsd
            | Opcode::Movaps
            | Opcode::Movups
            | Opcode::Movapd
            | Opcode::Movupd
            | Opcode::Movd
            | Opcode::Movq
            | Opcode::Bswap
            | Opcode::Not
            | Opcode::Nop
            | Opcode::Setcc(_)
            | Opcode::Cmovcc(_)
    )
}

fn status_effects(inst: &Instruction, info: &mut Flow) {
    match inst.opcode {
        Opcode::Jcc(cc) | Opcode::Setcc(cc) | Opcode::Cmovcc(cc) => {
            // A branch leaving the known CFG can expose flags at its target.
            let reads = match cc / 2 {
                0 => OF,
                1 => CF,
                2 => ZF,
                3 => CF | ZF,
                4 => SF,
                5 => PF,
                6 => SF | OF,
                7 => ZF | SF | OF,
                _ => STATUS,
            };
            if !matches!(inst.opcode, Opcode::Jcc(_)) || info.target.is_some() {
                info.reads = reads;
            }
        }
        Opcode::And
        | Opcode::Or
        | Opcode::Xor
        | Opcode::Add
        | Opcode::Sub
        | Opcode::Neg
        | Opcode::Cmp
        | Opcode::Test
        | Opcode::Ucomiss
        | Opcode::Ucomisd
        | Opcode::Comiss
        | Opcode::Comisd => {
            info.reads = 0;
            info.writes = STATUS;
        }
        Opcode::Inc | Opcode::Dec => {
            info.reads = 0;
            info.writes = STATUS & !CF;
        }
        // Normal returns and traps have no continuing flag value.
        Opcode::Ret | Opcode::Ud2 | Opcode::Push | Opcode::Pop => info.reads = 0,
        opcode if preserves_status(opcode) => info.reads = 0,
        _ => {}
    }
}

fn analyze_liveness(
    items: &[Item],
    unknown: u64,
    mut instruction_effects: impl FnMut(&Instruction, &mut Flow),
) -> Vec<u64> {
    let labels: FxHashMap<&str, usize> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match item {
            Item::Label(label) => Some((label.as_str(), index)),
            _ => None,
        })
        .collect();
    // Labels and branches are disjoint. Each label heads a list of its
    // incoming branches in descending item order. That lets the initial
    // sweep stop at the first forward branch.
    let mut incoming = vec![usize::MAX; items.len()];
    let flow: Vec<_> = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let mut info = Flow {
                reads: unknown,
                writes: 0,
                fallthrough: true,
                label: matches!(item, Item::Label(_)),
                target: None,
                copy_upper: [0; 2],
            };
            let Item::X86Instruction(inst) = item else {
                if info.label || matches!(item, Item::Directive(Directive::Cfi(_))) || comment(item)
                {
                    info.reads = 0;
                }
                return info;
            };
            if inst.lock {
                return info;
            }
            match inst.opcode {
                Opcode::Jmp | Opcode::Jcc(_) => {
                    info.fallthrough = inst.opcode != Opcode::Jmp;
                    if let [Operand::Immediate(address)] = inst.operands.as_slice()
                        && address.modifier == Modifier::None
                        && address.expression.constant == 0
                        && address.expression.subtract.is_none()
                        && let Some(name) = address.expression.add.as_deref()
                        && let Some(&target) = labels.get(name)
                    {
                        info.target = Some(target);
                        info.reads = 0;
                        incoming[index] = std::mem::replace(&mut incoming[target], index);
                    }
                }
                Opcode::Ret => {
                    info.fallthrough = false;
                }
                Opcode::Ud2 => info.fallthrough = false,
                _ => {}
            }
            instruction_effects(inst, &mut info);
            info
        })
        .collect();
    let mut before = vec![0; items.len() + 1];
    let mut after = vec![0; items.len()];
    before[items.len()] = unknown;
    let mut pending = Vec::new();
    let mut queued = vec![false; items.len()];
    let enqueue = |label: usize, first, pending: &mut Vec<usize>, queued: &mut [bool]| {
        let mut branch = incoming[label];
        while branch != usize::MAX && branch >= first {
            if !std::mem::replace(&mut queued[branch], true) {
                pending.push(branch);
            }
            branch = incoming[branch];
        }
    };
    // The initial reverse sweep already visits fallthrough predecessors and
    // forward branches after their successors. Revisit only back edges.
    for (index, entry) in flow.iter().enumerate().rev() {
        if entry.update(index, &mut before, &mut after) && entry.label {
            enqueue(index, index + 1, &mut pending, &mut queued);
        }
    }
    // Propagate changes through fallthrough directly. Only branches need
    // queue entries, including forward branches whose targets change again.
    while let Some(branch) = pending.pop() {
        queued[branch] = false;
        let mut index = branch;
        loop {
            let entry = &flow[index];
            if !entry.update(index, &mut before, &mut after) {
                break;
            }
            if entry.label {
                enqueue(index, 0, &mut pending, &mut queued);
            }
            if index == 0 || !flow[index - 1].fallthrough {
                break;
            }
            index -= 1;
        }
    }
    after
}

fn remove_marked(program: &mut Program, indices: impl Iterator<Item = usize>) {
    let mut indices = indices.peekable();
    if indices.peek().is_none() {
        return;
    }
    let mut index = 0;
    program.items.retain(|_| {
        let remove = indices.next_if_eq(&index).is_some();
        index += 1;
        !remove
    });
}

/// Return the explicit GPR write and the first operand read.
fn effects(instruction: &Instruction) -> Option<(Option<Register>, usize)> {
    let (write, read_start) = match (instruction.opcode, instruction.operands.as_slice()) {
        (Opcode::Cmp | Opcode::Test, [_, _]) | (Opcode::Push, [_]) => (None, 0),
        (
            Opcode::Ucomiss
            | Opcode::Ucomisd
            | Opcode::Comiss
            | Opcode::Comisd
            | Opcode::Xorps
            | Opcode::Xorpd
            | Opcode::Movaps
            | Opcode::Movups
            | Opcode::Movapd
            | Opcode::Movupd
            | Opcode::Addss
            | Opcode::Addsd
            | Opcode::Subss
            | Opcode::Subsd
            | Opcode::Mulss
            | Opcode::Mulsd
            | Opcode::Divss
            | Opcode::Divsd,
            [_, _],
        ) => (None, 0),
        (Opcode::Pop, [Operand::Register(reg)]) if reg.class == RegisterClass::Gpr => {
            (Some(*reg), 1)
        }
        (
            Opcode::Mov
            | Opcode::Movabs
            | Opcode::Lea
            | Opcode::Movsx
            | Opcode::Movsxd
            | Opcode::Movzx
            | Opcode::Movd
            | Opcode::Movq
            | Opcode::Movss
            | Opcode::Movsd
            | Opcode::Cvttss2si
            | Opcode::Cvttsd2si,
            [dst, _],
        ) => match dst {
            Operand::Register(reg) if reg.class == RegisterClass::Gpr => (Some(*reg), 1),
            _ => (None, 0),
        },
        (Opcode::Imul, [Operand::Register(dst), _, Operand::Immediate(_)]) => (Some(*dst), 1),
        (Opcode::Imul, [Operand::Register(dst), _]) | (Opcode::Bswap, [Operand::Register(dst)]) => {
            (Some(*dst), 0)
        }
        (
            Opcode::Shl | Opcode::Shr | Opcode::Sar | Opcode::Rol | Opcode::Ror | Opcode::Cmovcc(_),
            [Operand::Register(dst), _],
        ) if dst.class == RegisterClass::Gpr => (Some(*dst), 0),
        (Opcode::Xor | Opcode::Sub, [Operand::Register(dst), Operand::Register(src)])
            if dst == src && dst.class == RegisterClass::Gpr && matches!(dst.width, 32 | 64) =>
        {
            (Some(*dst), 2)
        }
        (
            Opcode::Add
            | Opcode::Sub
            | Opcode::Adc
            | Opcode::Sbb
            | Opcode::And
            | Opcode::Or
            | Opcode::Xor
            | Opcode::Neg
            | Opcode::Not
            | Opcode::Inc
            | Opcode::Dec
            | Opcode::Setcc(_),
            [dst, ..],
        ) => match dst {
            Operand::Register(reg) if reg.class == RegisterClass::Gpr => (Some(*reg), 0),
            _ => (None, 0),
        },
        _ => return None,
    };
    Some((write, read_start))
}

fn replace_read(operand: &mut Operand, dst: Register, src: u8) -> bool {
    let replace = |reg: &mut Register| {
        if register_mask(*reg) & register_mask(dst) == 0 {
            return true;
        }
        // MOV into a 32-bit register also clears its high half. The source
        // only supplies the low half unless the copy itself was 64-bit.
        if reg.high_byte || reg.width > dst.width {
            return false;
        }
        reg.number = src;
        true
    };
    match operand {
        Operand::Register(reg) => replace(reg),
        Operand::Memory(mem) => {
            // Avoid changing the default segment when replacing a base.
            if mem.base.is_some_and(|reg| {
                register_mask(reg) & register_mask(dst) != 0
                    && matches!(dst.number, 4 | 5 | 12 | 13) != matches!(src, 4 | 5 | 12 | 13)
            }) {
                return false;
            }
            mem.base.as_mut().is_none_or(replace) && mem.index.as_mut().is_none_or(replace)
        }
        Operand::Immediate(_) => true,
    }
}

fn comment(item: &Item) -> bool {
    matches!(item, Item::Text(text) if text.starts_with("\t# "))
}

fn retarget_before_copy(
    prefix: &mut [Item],
    from: Register,
    to: Register,
    across_blocks: bool,
) -> Option<usize> {
    const RETARGET_WINDOW: usize = 5;
    let protected = register_mask(from) | register_mask(to);
    let window = if across_blocks { RETARGET_WINDOW } else { 1 };
    for (index, item) in prefix
        .iter_mut()
        .enumerate()
        .rev()
        .filter(|(_, item)| !comment(item))
        .take(window)
    {
        if across_blocks && retarget_zero(item, from, to) {
            return Some(index);
        }
        if retarget(item, from, to) {
            return Some(index);
        }
        // Move the definition earlier only across independent, nonfaulting
        // register assignments. Labels and unwind directives end the search.
        let Item::X86Instruction(inst) = item else {
            break;
        };
        if !register_setup(inst) || inst.operands.iter().any(|arg| reads(arg) & protected != 0) {
            break;
        }
    }
    None
}

fn retarget_zero(item: &mut Item, from: Register, to: Register) -> bool {
    let Item::X86Instruction(Instruction {
        opcode: Opcode::Xor | Opcode::Sub,
        operands,
        lock: false,
    }) = item
    else {
        return false;
    };
    let [Operand::Register(lhs), Operand::Register(rhs)] = operands.as_slice() else {
        return false;
    };
    if lhs != rhs
        || lhs.class != RegisterClass::Gpr
        || lhs.number != from.number
        || !matches!(lhs.width, 32 | 64)
    {
        return false;
    }
    // Both widths produce zero and the same flags. The 32-bit write
    // clears the upper half, so it can also replace a 64-bit copy.
    operands.fill(Operand::Register(Register { width: 32, ..to }));
    true
}

fn register_setup(inst: &Instruction) -> bool {
    matches!(
        (inst.opcode, inst.lock, inst.operands.as_slice()),
        (
            Opcode::Mov | Opcode::Movabs | Opcode::Lea,
            false,
            [Operand::Register(dst), src],
        ) if dst.class == RegisterClass::Gpr
            && !matches!(dst.number, 4 | 5)
            && (!matches!(src, Operand::Memory(_)) || inst.opcode == Opcode::Lea)
    )
}

fn retarget(item: &mut Item, from: Register, to: Register) -> bool {
    let Some((_, Operand::Register(dst), src)) = operands(item) else {
        return false;
    };
    if dst.number != from.number
        || dst.width > from.width
        || matches!(src, Operand::Register(reg) if reg.high_byte)
    {
        return false;
    }
    let width = dst.width;
    let Item::X86Instruction(instruction) = item else {
        unreachable!("expected the producer instruction");
    };
    // A 32-bit producer already cleared the upper bits, so changing its
    // destination replaces even a 64-bit copy. Loads stay at the same point.
    instruction.operands[0] = Operand::Register(Register { width, ..to });
    true
}

fn operands(item: &Item) -> Option<(Opcode, &Operand, &Operand)> {
    let Item::X86Instruction(Instruction {
        opcode:
            opcode @ (Opcode::Mov
            | Opcode::Movabs
            | Opcode::Lea
            | Opcode::Movsx
            | Opcode::Movsxd
            | Opcode::Movzx),
        operands,
        lock: false,
    }) = item
    else {
        return None;
    };
    let [dst, src] = operands.as_slice() else {
        return None;
    };
    if matches!(src, Operand::Register(r) if r.class != RegisterClass::Gpr) {
        return None;
    }
    match dst {
        Operand::Register(r)
            if r.class == RegisterClass::Gpr
                && matches!(r.width, 32 | 64)
                && !matches!(r.number, 4 | 5) =>
        {
            Some((*opcode, dst, src))
        }
        Operand::Memory(_) => Some((*opcode, dst, src)),
        _ => None,
    }
}

fn register_mask(reg: Register) -> u32 {
    if reg.class != RegisterClass::Gpr {
        return 0;
    }
    // AH..BH use encoding numbers 4..7 and read registers 0..3.
    1 << (reg.number - if reg.high_byte { 4 } else { 0 })
}

fn reads(operand: &Operand) -> u32 {
    match operand {
        Operand::Register(r) => register_mask(*r),
        Operand::Memory(m) => m.base.map_or(0, register_mask) | m.index.map_or(0, register_mask),
        Operand::Immediate(_) => 0,
    }
}

fn dead_before(item: &Item, dead: u32) -> u32 {
    let Item::X86Instruction(instruction) = item else {
        return 0;
    };
    if instruction.lock {
        return 0;
    }
    let operands = instruction.operands.as_slice();
    match (instruction.opcode, operands) {
        (Opcode::Xor | Opcode::Sub, [Operand::Register(dst), Operand::Register(src)])
            if dst == src
                && dst.class == RegisterClass::Gpr
                && matches!(dst.width, 32 | 64)
                && !matches!(dst.number, 4 | 5) =>
        {
            // A zero idiom replaces the whole register independently of
            // its previous contents.
            dead | register_mask(*dst)
        }
        (
            Opcode::Cmp
            | Opcode::Test
            | Opcode::Add
            | Opcode::Sub
            | Opcode::Inc
            | Opcode::Dec
            | Opcode::And
            | Opcode::Or
            | Opcode::Xor
            | Opcode::Sar
            | Opcode::Shr
            | Opcode::Shl
            | Opcode::Setcc(_)
            | Opcode::Cmovcc(_),
            _,
        ) => {
            // An explicit register or address can read any part of a
            // register. Ignore definitions here to stay conservative.
            dead & !operands
                .iter()
                .fold(0, |mask, operand| mask | reads(operand))
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_asm_ir::x86::parse_program;

    #[test]
    fn reuses_result_flags_for_every_compatible_consumer() {
        for producer in ["and rax, rdx", "or rax, rdx", "xor rax, rdx"] {
            let consumers =
                "mov r11, rax\nseto cl\ncmovb rbx, rdx\njg .Ldone\nsetp cl\n.Ldone:\nret";
            check_result_flags(producer, "test rax, rax", consumers, true);
            check_result_flags(producer, "cmp rax, 0", consumers, true);
        }
        for producer in [
            "add eax, edx",
            "sub eax, edx",
            "neg eax",
            "inc eax",
            "dec eax",
        ] {
            let consumers = "sete cl\ncmovne ebx, edx\njs .Ldone\nsetns cl\n.Ldone:\nret";
            check_result_flags(producer, "test eax, eax", consumers, true);
        }
    }

    #[test]
    fn keeps_zero_tests_when_producer_or_consumer_disagrees() {
        let branch = "jne .Ldone\n.Ldone:\nret";
        for producer in [
            "shl eax, cl",
            "sar eax, cl",
            "rol eax, cl",
            "ror eax, cl",
            "imul eax, edx",
            "lea eax, [rax + rdx]",
            "mov eax, edx",
            "and rax, rdx",
            "and eax, edx\ncmp ecx, 0",
            "and eax, edx\nmov ah, cl",
            "and eax, edx\nmov eax, ecx",
            "and eax, edx\n.Lentry:",
        ] {
            check_result_flags(producer, "test eax, eax", branch, false);
        }
        for consumers in [
            "setne cl\ncmovb ebx, edx\nret",
            "setne cl\nsetg cl\nret",
            "setne cl\nsetp cl\nret",
            "jne .Ldone\nret\n.Ldone:\nsetl cl\nret",
            "jne .Ldone\nseta cl\n.Ldone:\nret",
            "jne .Ldone\n.Ldone:\ninc ecx\nsetc cl\nret",
            "jne .Ldone\n.Ldone:\nshl ecx, cl\nsetg cl\nret",
        ] {
            check_result_flags("add eax, edx", "cmp eax, 0", consumers, false);
        }
        check_result_flags("and eax, edx", "cmp eax, 0", "adc ebx, 0\nret", false);
    }

    #[test]
    fn removes_only_comparisons_whose_registers_and_flags_are_unchanged() {
        let compare = "cmp edi, esi";
        for between in [
            "",
            "seta al\nmovzx eax, al",
            "ja .Labove",
            "mov rdx, qword ptr [rsi]\nlea rcx, [rdi + rsi]",
            "cmovl eax, edi",
        ] {
            let program =
                |second: &str| format!("{compare}\n{between}\n{second}\nsetb cl\n.Labove:\nret");
            let mut before = parse_program(&program(compare)).unwrap();
            remove_repeated_compares(&mut before);
            assert_eq!(before, parse_program(&program("")).unwrap(), "{between}");
        }
        for between in [
            ".Lentry:",
            "mov edi, eax",
            "seta dil",
            "add eax, edx",
            "call other",
            "cmp esi, edi",
            "cmovl esi, eax",
        ] {
            let source = format!("{compare}\n{between}\n{compare}\nsetb cl\nret");
            let mut before = parse_program(&source).unwrap();
            remove_repeated_compares(&mut before);
            assert_eq!(before, parse_program(&source).unwrap(), "{between}");
        }
        // Memory can change between two reads.
        let source = "cmp dword ptr [rdi], 1\nmov dword ptr [rsi], eax\ncmp dword ptr [rdi], 1\nsete al\nret";
        let mut before = parse_program(source).unwrap();
        remove_repeated_compares(&mut before);
        assert_eq!(before, parse_program(source).unwrap());
    }

    fn check_result_flags(producer: &str, test: &str, consumers: &str, remove: bool) {
        let input = format!("{producer}\n{test}\n{consumers}");
        let expected = if remove {
            format!("{producer}\n{consumers}")
        } else {
            input.clone()
        };
        let mut program = parse_program(&input).unwrap();
        reuse_result_flags(&mut program);
        assert_eq!(program, parse_program(&expected).unwrap(), "{input}");
    }

    fn check(input: &str, expected: &str) {
        let mut program = parse_program(input).unwrap();
        compact(&mut program, false, C_RETURN_GPRS, &[]);
        assert_eq!(program, parse_program(expected).unwrap());
    }

    fn check_forward(input: &str, expected: &str) {
        let mut program = parse_program(input).unwrap();
        forward(
            &mut program,
            &mut InstructionSizer::new(Default::default()),
            false,
            C_RETURN_GPRS,
            &[],
        );
        assert_eq!(program, parse_program(expected).unwrap());
    }

    #[test]
    fn forwards_call_results_through_explicit_register_and_address_uses() {
        check_forward(
            "call result\nmov rsi, rax\ntest rsi, rsi\nmovzx esi, byte ptr [rsi + 8]",
            "call result\ntest rax, rax\nmovzx esi, byte ptr [rax + 8]",
        );
        check_forward(
            "mov rsi, rax\nmov rax, qword ptr [rsi + 8]\npop rbx\nret",
            "mov rax, qword ptr [rax + 8]\npop rbx\nret",
        );
        check_forward(
            "mov rsi, rax\nmov rdx, rsi\npop rbx\nret",
            "mov rdx, rax\npop rbx\nret",
        );
    }

    #[test]
    fn forwards_past_float_and_shift_instructions_without_rewriting_cl() {
        check_forward(
            "mov rsi, rax\nucomisd xmm0, xmm1\nshl r8, cl\nmovsd xmm2, qword ptr [rsi]\nxor esi, esi",
            "ucomisd xmm0, xmm1\nshl r8, cl\nmovsd xmm2, qword ptr [rax]\nxor esi, esi",
        );
        for input in [
            "mov ecx, eax\nshl r8, cl\nxor ecx, ecx",
            "mov rsi, rax\ncmove rsi, r8\nmov rax, rsi\nret",
        ] {
            check_forward(input, input);
        }
    }

    #[test]
    fn forwards_32_bit_copies_without_losing_zero_extension() {
        check_forward(
            "mov esi, eax\ncmp esi, 7\nmov esi, ecx",
            "cmp eax, 7\nmov esi, ecx",
        );
        check_forward(
            "mov eax, 4096\nmov esi, eax\nmov rax, qword ptr [rsi]\nxor esi, esi\nret",
            "mov eax, 4096\nmov rax, qword ptr [rax]\nxor esi, esi\nret",
        );
        check_forward(
            "mov eax, edx\nmov esi, eax\ncmp eax, 1\nmov rax, qword ptr [rsi]\nxor esi, esi\nret",
            "mov esi, edx\ncmp edx, 1\nmov rax, qword ptr [rsi]\nxor esi, esi\nret",
        );
        for input in [
            "mov esi, eax\nmov rax, qword ptr [rsi]\nxor esi, esi\nret",
            "mov eax, 4096\n.Lentry:\nmov esi, eax\nmov rax, qword ptr [rsi]\nxor esi, esi\nret",
        ] {
            check_forward(input, input);
        }
    }

    #[test]
    fn forwards_only_with_a_complete_overwrite_and_legal_registers() {
        for input in [
            "mov rsi, rax\nmov sil, 1\nmov esi, esi",
            "mov rsi, rax\ncall uses_rsi\nxor esi, esi",
            "mov rsi, rax\n.Lentry:\nxor esi, esi",
            "mov rsi, rax\nmov al, 1\nmov rax, qword ptr [rsi]\nret",
            "mov rsi, rax\nmov ah, 1\nmov rax, qword ptr [rsi]\nret",
            "mov rsi, rax\nadd rsi, 1\nret",
            "mov rdi, r8\nmov byte ptr [rdi], ah\nxor edi, edi",
            "mov rdi, r13\nmov eax, dword ptr [rdi]\nxor edi, edi",
            "mov rdx, rax\nret",
        ] {
            check_forward(input, input);
        }
    }

    #[test]
    fn forwards_when_the_destination_is_dead_on_every_successor() {
        let original = "mov rsi, rax\ncmp qword ptr [rsi], 0\nje .Lone\n\
                        mov rsi, rcx\njmp .Ldone\n.Lone:\nmov rsi, r8\n\
                        .Ldone:\nmov rax, rsi\nret";
        let mut program = parse_program(original).unwrap();
        forward(
            &mut program,
            &mut InstructionSizer::new(Default::default()),
            true,
            C_RETURN_GPRS,
            &[],
        );
        let expected = original
            .replace("mov rsi, rax\n", "")
            .replace("[rsi]", "[rax]");
        assert_eq!(program, parse_program(&expected).unwrap());

        let live_on_one_edge = original.replace("mov rsi, r8", "mov r8, rsi");
        let initial = parse_program(&live_on_one_edge).unwrap();
        let mut program = initial.clone();
        forward(
            &mut program,
            &mut InstructionSizer::new(Default::default()),
            true,
            C_RETURN_GPRS,
            &[],
        );
        assert_eq!(program.items.first(), initial.items.first());

        let loop_head = parse_program(
            ".Lhead:\ncmp qword ptr [rsi], 0\nje .Ldone\n\
             mov rsi, rax\njmp .Lhead\n.Ldone:\nret",
        )
        .unwrap();
        let mut program = loop_head.clone();
        forward(
            &mut program,
            &mut InstructionSizer::new(Default::default()),
            true,
            C_RETURN_GPRS,
            &[],
        );
        assert_eq!(program, loop_head);
    }

    #[test]
    fn liveness_revisits_forward_branches_into_changed_blocks() {
        let program =
            parse_program("jmp .Llate\n.Lread:\nmov rax, rsi\nret\n.Llate:\njmp .Lread").unwrap();
        let live = live_after(&program.items, C_RETURN_GPRS, &[]);
        assert_eq!(live[0] & gpr_read(6, true), gpr_read(6, true));
    }

    #[test]
    fn retargets_past_independent_register_assignments() {
        let original = "lea r11, [r14 + 8]\nmov esi, 3\nmov rdi, r11\ncall f\nret";
        let mut program = parse_program(original).unwrap();
        compact(&mut program, true, C_RETURN_GPRS, &[]);
        assert_eq!(
            program,
            parse_program("lea rdi, [r14 + 8]\nmov esi, 3\ncall f\nret").unwrap()
        );
        for between in [
            "mov esi, edi",
            "mov esi, r11d",
            "mov esi, dword ptr [r14]",
            ".Lentry:",
        ] {
            let original = original.replace("mov esi, 3", between);
            let initial = parse_program(&original).unwrap();
            let mut program = initial.clone();
            compact(&mut program, true, C_RETURN_GPRS, &[]);
            assert_eq!(program, initial, "{original}");
        }
    }

    #[test]
    fn retargets_call_setup_without_losing_indirect_targets_or_abi_inputs() {
        let mut program = parse_program("lea r11, [r14 + 8]\nmov rdi, r11\ncall f\nret").unwrap();
        compact(&mut program, true, C_RETURN_GPRS, &[]);
        assert_eq!(
            program,
            parse_program("lea rdi, [r14 + 8]\ncall f\nret").unwrap()
        );
        for input in [
            "lea r11, [r14 + 8]\nmov rdi, r11\ncall r11\nret",
            "mov eax, 1\nmov rdi, rax\ncall f\nret",
            "lea rbx, [r14 + 8]\nmov rdi, rbx\ncall f\nret",
        ] {
            let initial = parse_program(input).unwrap();
            let mut program = initial.clone();
            compact(&mut program, true, C_RETURN_GPRS, &[]);
            assert_eq!(program, initial, "{input}");
        }
    }

    #[test]
    fn preserves_extra_fast_results_on_both_liveness_paths() {
        let original = parse_program("mov rdi, r11\nret").unwrap();
        for across_blocks in [true, false] {
            let mut program = original.clone();
            let return_gprs = C_RETURN_GPRS | (1 << 7);
            forward(
                &mut program,
                &mut InstructionSizer::new(Default::default()),
                across_blocks,
                return_gprs,
                &[],
            );
            compact(&mut program, across_blocks, return_gprs, &[]);
            assert_eq!(program, original);
        }
    }

    #[test]
    fn reuses_logical_flags_only_for_the_same_register_and_width() {
        for (op, reg) in [
            ("and eax, 1", "eax"),
            ("or r8, r9", "r8"),
            ("xor dl, cl", "dl"),
        ] {
            check(
                &format!("{op}\ntest {reg}, {reg}\njne done"),
                &format!("{op}\njne done"),
            );
        }
        for input in [
            "add eax, 1\ntest eax, eax\njb done",
            "and eax, 1\ntest al, al\njne done",
            "xor eax, ebx\ntest ebx, ebx\njne done",
            "or eax, ebx\ntest eax, ebx\njne done",
            "and eax, 1\n.Lentry:\ntest eax, eax\njne done",
        ] {
            check(input, input);
        }
    }

    #[test]
    fn folds_a_load_past_independent_register_work() {
        let source = "movzx eax, byte ptr [rdi]\nadd rsi, 1\ncmp al, 7\nmov eax, 0\nret";
        let mut program = parse_program(source).unwrap();
        fold_loads(
            &mut program,
            &mut InstructionSizer::new(Default::default()),
            C_RETURN_GPRS,
            &[],
            true,
        );
        let expected = parse_program("add rsi, 1\ncmp byte ptr [rdi], 7\nmov eax, 0\nret").unwrap();
        assert_eq!(program, expected);

        for between in [
            "add rdi, 1",
            "mov ecx, eax",
            "mov rsi, qword ptr [rbx]",
            ".Lentry:",
        ] {
            let original = parse_program(&source.replace("add rsi, 1", between)).unwrap();
            let mut program = original.clone();
            fold_loads(
                &mut program,
                &mut InstructionSizer::new(Default::default()),
                C_RETURN_GPRS,
                &[],
                true,
            );
            assert_eq!(program, original, "{between}");
        }
    }

    #[test]
    fn uses_typed_call_inputs_and_keeps_unknown_and_indirect_inputs() {
        let mut program = parse_program(
            "mov rsi, r11\nmov rdi, r12\ncall typed\nmov rsi, r11\ncall helper\n\
             mov r10, r11\ncall r10\nret",
        )
        .unwrap();
        let inputs = call_inputs(&program, &[(2, gpr_read(7, false)), (6, 0)]);
        assert_eq!(inputs, [Some(gpr_read(7, false)), None, Some(0)]);
        forward(
            &mut program,
            &mut InstructionSizer::new(Default::default()),
            true,
            C_RETURN_GPRS,
            &inputs,
        );
        compact(&mut program, true, C_RETURN_GPRS, &inputs);
        let expected = parse_program(
            "mov rdi, r12\ncall typed\nmov rsi, r11\ncall helper\nmov r10, r11\ncall r10\nret",
        )
        .unwrap();
        assert_eq!(program, expected);
    }

    #[test]
    fn folds_exact_width_memory_operands_with_dead_temporaries() {
        for (input, expected) in [
            (
                "mov r11, qword ptr [rsi + 8]\nadd rax, r11\nret",
                "add rax, qword ptr [rsi + 8]\nret",
            ),
            (
                "mov r11w, word ptr [rax]\ncmp r11w, 65\nret",
                "cmp word ptr [rax], 65\nret",
            ),
            (
                "mov r10d, dword ptr [rdi]\ncmovne eax, r10d\nret",
                "cmovne eax, dword ptr [rdi]\nret",
            ),
            (
                "movsx r11d, word ptr [rax]\ncmp r11w, 65\nret",
                "cmp word ptr [rax], 65\nret",
            ),
            (
                "movzx r11d, byte ptr [rdi]\ntest r11b, r11b\nret",
                "test byte ptr [rdi], -1\nret",
            ),
        ] {
            let mut program = parse_program(input).unwrap();
            fold_loads(
                &mut program,
                &mut InstructionSizer::new(Default::default()),
                C_RETURN_GPRS,
                &[],
                true,
            );
            assert_eq!(program, parse_program(expected).unwrap());
        }
    }

    #[test]
    fn keeps_loads_when_folding_would_change_a_read_or_cross_an_entry() {
        for input in [
            "mov r11, qword ptr [rsi]\ncmp r11, r11\nret",
            "mov eax, dword ptr [rsi]\ncmp eax, 1\nret",
            "mov eax, dword ptr [rsi]\nmovzx edi, al\nxor eax, eax\nret",
            "mov r11, qword ptr [rsi]\n.Lother_entry:\nadd rax, r11\nret",
            "mov r11, qword ptr [rsi]\ncmp r11, 1\nje .Ldone\nmov rax, r11\n.Ldone:\nret",
            "mov r11, qword ptr [rsi]\ncmp r11, 1\nje .Ldone\n.Ldone:\nret",
            "mov r11, qword ptr [rsi]\ncmp r11, 1\nsetne cl\nmov edx, 0\nje .Ldone\n.Ldone:\nret",
            "movzx r11d, byte ptr [rdi]\ncmp r11d, 65\nret",
            "movsx r11d, byte ptr [rdi]\ncmp r11b, -1\nmov eax, r11d\nret",
        ] {
            let initial = parse_program(input).unwrap();
            let mut program = initial.clone();
            fold_loads(
                &mut program,
                &mut InstructionSizer::new(Default::default()),
                C_RETURN_GPRS,
                &[],
                true,
            );
            assert_eq!(program, initial, "{input}");
        }
    }

    #[test]
    fn a_cached_scan_word_requires_a_stable_register_and_one_entry() {
        let module = keel_ir::parse("func @f() {\nblock0:\n return\n}").unwrap();
        let body = ".Lscan:
            movq xmm13, rsi
            movq xmm14, qword ptr [rdi]
            pcmpeqb xmm13, xmm14
            pmovmskb eax, xmm13
            test al, al
            jne .Lexit
        .Lstep:
            add rdi, 8
            sub rdx, 8
            cmp rdx, 8
            jae .Lscan
        .Lexit:
            ret";
        for (source, cached, grouped) in [
            (body.to_owned(), true, true),
            (body.replace("jae", "jge"), true, false),
            (body.replace("cmp rdx, 8", "cmp rdx, 16"), true, false),
            (body.replace("add rdi, 8", "add rdi, 4"), true, false),
            (body.replace("[rdi]", "[rdi + 8]"), true, false),
            (body.replace("rdx", "rdi"), true, false),
            (body.replace("add rdi", "add rsi"), false, false),
            (body.replace("eax", "esi"), false, false),
            (format!("je .Lscan\n{body}"), false, false),
            (format!("je .Lstep\n{body}"), false, false),
            (
                body.replace("add rdi", "mov rsi, r8\nadd rdi"),
                false,
                false,
            ),
        ] {
            let mut program = parse_program(&source).unwrap();
            let label = program
                .items
                .iter()
                .position(|item| matches!(item, Item::Label(_)))
                .unwrap();
            program
                .items
                .insert(label, Item::Directive(Directive::Align(5)));
            let before = program.clone();
            hoist_scan_words(&mut program, &module.functions[0]);
            assert_eq!(program != before, cached, "{source}");
            let comparisons = program
                .items
                .iter()
                .filter(|item| {
                    matches!(item,
                        Item::X86Instruction(inst) if inst.opcode == Opcode::Pcmpeqb
                    )
                })
                .count();
            assert_eq!(comparisons, if grouped { 9 } else { 1 }, "{source}");
        }
    }

    #[test]
    fn low_masks_require_zero_upper_bits_and_dead_flags() {
        for (input, expected) in [
            (
                "movzx r9d, byte ptr [rsi]\nxor r9, rdi\nshr rdi, 8\nand r9, 255\nmov eax, dword ptr [rdx + r9 * 4]\nxor eax, edi",
                "movzx r9d, byte ptr [rsi]\nxor r9b, dil\nshr rdi, 8\nmov eax, dword ptr [rdx + r9 * 4]\nxor eax, edi",
            ),
            (
                "movzx eax, word ptr [rdi]\nor eax, esi\nand eax, 65535\nret",
                "movzx eax, word ptr [rdi]\nor ax, si\nret",
            ),
        ] {
            let mut program = parse_program(input).unwrap();
            shorten_zero_extended(&mut program);
            assert_eq!(program, parse_program(expected).unwrap());
        }

        let masked = "movzx eax, byte ptr [rdi]\nxor eax, esi\nand eax, 255\nret";
        for input in [
            masked.replace("byte ptr", "word ptr"),
            masked.replace("xor", "mov ah, 1\nxor"),
            masked.replace("xor", ".Ljoin:\nxor"),
            masked.replace("esi", "dword ptr [rsi]"),
            masked.replace("255", "127"),
            masked.replace("and", "shr eax, 1\nand"),
            masked.replace("and", "shr edx, cl\nand"),
            masked.replace("ret", "sets dl\nret"),
            masked.replace("ret", "cmovs edx, esi\nret"),
            masked.replace("ret", "jne .Ldone\n.Ldone:\nret"),
        ] {
            let original = parse_program(&input).unwrap();
            let mut program = original.clone();
            shorten_zero_extended(&mut program);
            assert_eq!(program, original, "{input}");
        }
    }

    #[test]
    fn narrows_only_when_upper_bits_are_dead_or_known_zero() {
        let mut narrow = parse_program("mov rsi, rdi\nadd esi, 1\nmov eax, esi\nret").unwrap();
        compact(&mut narrow, true, C_RETURN_GPRS, &[]);
        assert_eq!(
            narrow,
            parse_program("mov esi, edi\nadd esi, 1\nmov eax, esi\nret").unwrap()
        );
        let pointer = parse_program("mov rsi, rdi\nmov rax, qword ptr [rsi]\nret").unwrap();
        let mut checked = pointer.clone();
        compact(&mut checked, true, C_RETURN_GPRS, &[]);
        assert_eq!(checked, pointer);

        let mut known =
            parse_program("movzx esi, byte ptr [rdi]\nmovzx esi, sil\nmov rax, rsi\nret").unwrap();
        shorten_zero_extended(&mut known);
        assert_eq!(
            known,
            parse_program("movzx esi, byte ptr [rdi]\nmov eax, esi\nret").unwrap()
        );
        let original = parse_program(
            "movzx eax, byte ptr [rdi]\nmov ah, 1\nmovzx eax, al\n.Ljoin:\nmov rdi, rax",
        )
        .unwrap();
        let mut checked = original.clone();
        shorten_zero_extended(&mut checked);
        assert_eq!(checked, original);
    }

    #[test]
    fn retargets_loads_and_preserves_zero_extension() {
        check(
            "mov eax, dword ptr [rcx + rax]\nmov rdx, rax\nmov eax, esi",
            "mov edx, dword ptr [rcx + rax]\nmov eax, esi",
        );
    }

    #[test]
    fn retargets_zero_to_the_copy_destination_when_the_source_dies() {
        let mut program =
            parse_program("sub rdi, rdi\nmov ecx, 4\nmov rax, rdi\nsete cl\nret").unwrap();
        compact(&mut program, true, C_RETURN_GPRS, &[]);
        assert_eq!(
            program,
            parse_program("sub eax, eax\nmov ecx, 4\nsete cl\nret").unwrap()
        );

        for input in [
            "xor edi, edi\nmov rax, rdi\nmov rdx, qword ptr [rdi]\nret",
            "xor edi, edi\nmov rcx, rax\nmov rax, rdi\nmov qword ptr [rdx], rcx\nret",
            "xor di, di\nmov rax, rdi\nret",
        ] {
            let original = parse_program(input).unwrap();
            let mut program = original.clone();
            compact(&mut program, true, C_RETURN_GPRS, &[]);
            assert_eq!(program, original, "{input}");
        }
    }

    #[test]
    fn discards_dead_register_writes_but_preserves_loads() {
        check(
            "mov eax, 7\nmov ebx, dword ptr [rdi]\nmov eax, ecx\nmov ebx, edx",
            "mov ebx, dword ptr [rdi]\nmov eax, ecx\nmov ebx, edx",
        );
    }

    #[test]
    fn preserves_reads_boundaries_and_high_byte_encodings() {
        let input = concat!(
            "mov eax, 7\nmov byte ptr [rdx], ah\nmov eax, edx\n",
            "movzx ecx, ah\nmov r8d, ecx\nmov ecx, edx\n",
            "mov eax, 9\n.Lentry:\nmov eax, edx",
        );
        check(input, input);
    }

    #[test]
    fn sees_overwrites_across_integer_instructions() {
        check(
            "mov eax, 7\ntest rcx, rcx\nxor eax, eax",
            "test rcx, rcx\nxor eax, eax",
        );
        let input = "mov eax, 7\ncmp dword ptr [rcx + rax], 9\nxor eax, eax";
        check(input, input);
    }
}
