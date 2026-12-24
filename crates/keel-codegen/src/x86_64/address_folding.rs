//! Fold selected pointer arithmetic into ordinary x86 memory operands.
use crate::cover::Cover;
use crate::select::{IndexedAddress, Machine, Selection};
use keel_ir::dominators::{ControlFlowGraph, DominatorTree};
use keel_ir::fxhash::FxHashMap;
use keel_ir::loops::LoopInfo;
use keel_ir::{BinaryOp, EntityRef, Function, Inst, InstData, Type, Value, ValueDef};

struct Access {
    inst: Inst,
    address: Value,
    displacement: i64,
}

struct Address {
    base: Value,
    displacement: i64,
    index: Option<(Value, u8)>,
    shift_inst: Option<Inst>,
}

pub(super) fn fold(
    func: &Function,
    selection: &mut Selection,
    fields: &mut FxHashMap<Value, super::StackField>,
) {
    let stepping = func.debug_values.is_empty();
    let debug = stepping && !func.debug_vars.is_empty();
    if !selection.enabled(Cover::IndexedAddress) && !selection.enabled(Cover::OffsetAddress)
        || stepping && !debug && func.debug_loc.is_some()
        || func.layout_insts().any(|(_, inst)| {
            stepping && !debug && func.inst_loc(inst).is_some()
                || matches!(
                    func.inst_data(inst),
                    InstData::InlineAsm { .. } | InstData::X86RflagsRegion { .. }
                )
                || matches!(func.inst_data(inst), InstData::Intrinsic { id, .. }
                    if matches!(id, keel_ir::Intrinsic::X86RflagsRead | keel_ir::Intrinsic::X86RflagsSwap)
                        || id.x86_string_port_io().is_some_and(|(_, _, _, owned)| owned))
        })
    {
        return;
    }

    let mut scales = FxHashMap::<Inst, Vec<(Inst, Value)>>::default();
    let mut uses = FxHashMap::<Value, Vec<Access>>::default();
    for (_, inst) in func.layout_insts() {
        let Some(address) = memory_address(func, selection, inst) else {
            continue;
        };
        if let Some(mode) = selection.indexed_addresses.get(&address) {
            if !debug
                && mode.shift == 0
                && let ValueDef::Result(shift, 0) = func.value_def(mode.index)
                && matches!(
                    func.inst_data(shift),
                    InstData::Binary {
                        op: BinaryOp::Shl,
                        ..
                    }
                )
            {
                scales.entry(shift).or_default().push((inst, address));
            }
            continue;
        }
        if debug {
            let Some(field) = debug_field(func, address, inst) else {
                continue;
            };
            // Single-use offsets may already have been selected. Shared
            // addresses still need all the use and ownership checks below.
            fields.insert(address, field);
        }
        let (base, displacement) = selection
            .addresses
            .get(&address)
            .copied()
            .unwrap_or((address, 0));
        if ptradd(func, base).is_some() {
            uses.entry(base).or_default().push(Access {
                inst,
                address,
                displacement,
            });
        }
    }
    if uses.is_empty() && scales.is_empty() {
        return;
    }

    let mut counts = vec![0; func.num_values()];
    for (_, inst) in func.layout_insts() {
        selection.for_each_operand(func, inst, |operand| counts[operand.index()] += 1);
    }
    // A copy often uses the same byte offset for the source and destination.
    // Fold both scales together only if no other operand needs the offset.
    for (shift, pair) in scales {
        let offset = func.first_result(shift);
        if pair.len() != 2
            || counts[offset.index()] != 2
            || !selection.is_free(shift)
            || func.is_removed(shift)
            || func.inst_loc(shift).is_some()
            || pair.iter().any(|&(inst, _)| {
                func.inst_block(inst) != func.inst_block(shift)
                    || !selection.operands(func, inst).contains(&offset)
            })
        {
            continue;
        }
        let Some((index, amount)) = crate::select::x86_scaled_index(func, shift) else {
            continue;
        };
        if let ValueDef::Result(def, _) = func.value_def(index)
            && (selection.covered(def) || func.is_removed(def))
        {
            continue;
        }
        for (inst, address) in pair {
            let mut operands = selection.operands(func, inst);
            let pos = operands.iter().position(|&v| v == offset).unwrap();
            operands[pos] = index;
            let mode = selection.indexed_addresses.get_mut(&address).unwrap();
            mode.index = index;
            mode.shift = amount;
            selection.set_remaining_operands(inst, operands);
            counts[index.index()] += 1;
        }
        selection.cover(shift);
    }
    let mut loops = None;
    for (value, accesses) in uses {
        if counts[value.index()] != accesses.len() {
            continue;
        }
        let Some((inst, args)) = ptradd(func, value) else {
            continue;
        };
        let Some(address) = form(func, selection, inst, args, &counts) else {
            continue;
        };
        let cover = if address.index.is_some() {
            Cover::IndexedAddress
        } else {
            Cover::OffsetAddress
        };
        if !selection.enabled(cover) {
            continue;
        }
        let displacement = |access: &Access| {
            i32::try_from(access.displacement.checked_add(address.displacement)?).ok()
        };
        if accesses.iter().any(|access| displacement(access).is_none()) {
            continue;
        }
        if accesses.len() > 1
            && address.index.is_some_and(|(_, shift)| {
                shift != 0 || accesses.iter().any(|access| access.displacement != 0)
            })
        {
            // Keep the shared simple address when folding would make every
            // access pay for a complex indexed mode.
            continue;
        }
        let block = func.inst_block(inst);
        let mut crossed = accesses
            .iter()
            .map(|access| func.inst_block(access.inst))
            .filter(|&use_block| use_block != block);
        if let Some(first) = crossed.next() {
            let loops = loops.get_or_insert_with(|| {
                let cfg = ControlFlowGraph::compute(func);
                let dom = DominatorTree::compute(func, &cfg);
                LoopInfo::compute(func, &cfg, &dom)
            });
            if std::iter::once(first)
                .chain(crossed)
                .any(|use_block| loops.depth(use_block) > loops.depth(block))
            {
                continue;
            }
        }
        if accesses
            .iter()
            .any(|access| !selection.operands(func, access.inst).contains(&value))
        {
            continue;
        }

        for access in accesses {
            let offset = displacement(&access).expect("checked every displacement");
            let mut operands = selection.operands(func, access.inst);
            let pos = operands
                .iter()
                .position(|&operand| operand == value)
                .expect("checked every access operand");
            operands[pos] = address.base;
            counts[address.base.index()] += 1;
            if let Some((index, shift)) = address.index {
                operands.push(index);
                counts[index.index()] += 1;
                selection.addresses.remove(&access.address);
                selection.indexed_addresses.insert(
                    access.address,
                    IndexedAddress {
                        base: address.base,
                        index,
                        shift,
                        displacement: offset,
                        extend: None,
                    },
                );
            } else {
                selection
                    .addresses
                    .insert(access.address, (address.base, i64::from(offset)));
            }
            // A store keeps the record of a value folded as an immediate:
            // the base or the index may be that same value, read here from
            // a register.
            selection.set_remaining_operands(access.inst, operands);
        }
        if selection.owner(inst).is_none() {
            selection.claim(cover, inst);
        }
        selection.cover(inst);
        if let Some(shift) = address.shift_inst {
            selection.cover(shift);
        }
    }
}

// A debugger may change any home at a line stop. Only fold the
// unlocated calculation of its address, never a load or store.
fn debug_field(func: &Function, addr: Value, inst: Inst) -> Option<super::StackField> {
    let ty = match *func.inst_data(inst) {
        InstData::Load { ty, .. } => ty,
        InstData::Store { value, .. } => func.value_type(func.resolve(value)),
        _ => return None,
    };
    let (add, [base, offset]) = ptradd(func, addr)?;
    let unlocated = |value| {
        matches!(
            func.value_def(value),
            ValueDef::Result(def, _) if func.inst_loc(def).is_none()
        )
    };
    if func.inst_loc(add).is_some() || !unlocated(base) || !unlocated(offset) {
        return None;
    }
    let delta = i32::try_from(crate::fold::iconst(func, offset)?).ok()?;
    let field = super::fixed_stack_offset(func, base, i64::from(delta))?;
    let width = if ty == Type::Ptr { 8 } else { ty.bytes()? };
    let size = func.stack_slot(keel_ir::StackSlot::new(field.slot)).size as usize;
    (!ty.is_vector() && width <= 8 && field.offset + width as usize <= size).then_some(field)
}

fn memory_address(func: &Function, selection: &Selection, inst: Inst) -> Option<Value> {
    if selection.covered(inst) || selection.has_constraint(inst) {
        return None;
    }
    // A load selected into an ALU or register comparison still has a memory
    // operand. Its selected address leaves now belong to that consumer.
    if let Some(&addr) = selection
        .binary_memory
        .get(&inst)
        .or_else(|| selection.compare_memory.get(&inst))
    {
        return Some(func.resolve(addr));
    }
    if let Some(update) = selection.memory_update_branches.get(&inst) {
        return Some(func.resolve(update.addr));
    }
    if !selection.is_free(inst) && !selection.memory_update_stores.contains_key(&inst) {
        return None;
    }
    let (address, ty) = match *func.inst_data(inst) {
        InstData::Load { addr, ty, .. } => (addr, ty),
        InstData::Store { addr, value, .. } => (addr, func.value_type(func.resolve(value))),
        _ => return None,
    };
    let address = func.resolve(address);
    // Keep vector offsets constant. When a load already owns an outer
    // displacement, folding its base could silently add a variable index.
    (ty == Type::Ptr
        || ty.bytes().is_some_and(|size| size <= 8)
        || ty.is_vector()
            && !selection.addresses.contains_key(&address)
            && ptradd(func, address)
                .is_some_and(|(_, [_, offset])| crate::fold::iconst(func, offset).is_some()))
    .then_some(address)
}

fn ptradd(func: &Function, value: Value) -> Option<(Inst, [Value; 2])> {
    let ValueDef::Result(inst, 0) = func.value_def(value) else {
        return None;
    };
    let InstData::Binary {
        op: BinaryOp::Ptradd,
        args,
    } = *func.inst_data(inst)
    else {
        return None;
    };
    let args = args.map(|arg| func.resolve(arg));
    (func.value_type(args[1]) == Type::I64).then_some((inst, args))
}

fn form(
    func: &Function,
    selection: &Selection,
    inst: Inst,
    [base, offset]: [Value; 2],
    counts: &[usize],
) -> Option<Address> {
    let available = |value| match func.value_def(value) {
        ValueDef::Result(def, _) => !selection.covered(def) && !func.is_removed(def),
        _ => true,
    };
    if selection.covered(inst)
        || selection.has_constraint(inst)
        || func.is_removed(inst)
        || !available(base)
    {
        return None;
    }
    let mut address = Address {
        base,
        index: None,
        displacement: 0,
        shift_inst: None,
    };
    if let Some(matched) = selection.matches.get(&inst) {
        if !matches!(matched.machine, Machine::Lea)
            || matched.args.first() != Some(&base)
            || !available(matched.args[1])
        {
            return None;
        }
        address.index = Some((matched.args[1], matched.shift));
    } else if !selection.is_free(inst) {
        return None;
    } else if let Some(displacement) = crate::fold::iconst(func, offset) {
        address.displacement = displacement;
    } else {
        if !available(offset) {
            return None;
        }
        address.index = Some((offset, 0));
        if counts[offset.index()] == 1
            && let ValueDef::Result(shift, 0) = func.value_def(offset)
            && selection.is_free(shift)
            && func.inst_block(shift) == func.inst_block(inst)
            && let Some((index, amount)) = crate::select::x86_scaled_index(func, shift)
            && available(index)
        {
            address.index = Some((index, amount));
            address.shift_inst = Some(shift);
        }
    }
    Some(address)
}
