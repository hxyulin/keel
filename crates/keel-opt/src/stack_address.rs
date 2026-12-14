//! Constant in-bounds fixed-stack address propagation shared by stack passes.
//!
//! Propagation never follows aliased definitions, negative offsets or offsets
//! beyond the one-past address of a fixed slot. Callers decide which access
//! types, lifetime operations and frame observers they can handle.

use crate::ir_match::int_const;
use keel_ir::fxhash::FxHashMap;
use keel_ir::{BinaryOp, EntityRef, Function, Inst, InstData, StackSlot, Type, Value};

pub(crate) type Addresses = FxHashMap<Value, (StackSlot, usize)>;

pub(crate) fn seed(f: &Function, inst: Inst, slot: StackSlot, addresses: &mut Addresses) {
    let value = f.first_result(inst);
    if f.resolve(value) == value {
        addresses.insert(value, (slot, 0));
    }
}

pub(crate) fn seeds(f: &Function, insts: impl Iterator<Item = Inst>) -> Addresses {
    let mut addresses = Addresses::default();
    for inst in insts {
        if let InstData::StackAddr { slot } = *f.inst_data(inst) {
            seed(f, inst, slot, &mut addresses);
        }
    }
    addresses
}

pub(crate) fn discover(
    f: &Function,
    insts: impl Iterator<Item = Inst> + Clone,
    max_scans: Option<usize>,
) -> Addresses {
    let mut addresses = seeds(f, insts.clone());
    if !addresses.is_empty() {
        propagate(f, insts, &mut addresses, max_scans);
    }
    addresses
}

/// Maximum access width when the pointer layout is unknown.
pub(crate) fn max_width(ty: Type) -> usize {
    ty.bytes().unwrap_or(8) as usize
}

pub(crate) fn access_end(
    f: &Function,
    slot: StackSlot,
    offset: usize,
    width: usize,
) -> Option<usize> {
    offset
        .checked_add(width)
        .filter(|&end| end <= f.stack_slot(slot).size as usize)
}

/// The C frontend often gives every slot a debugger-visible home in slot
/// order. Check the IDs because multiple variables can share a slot.
pub(crate) fn only_debug_homes(f: &Function) -> bool {
    f.num_stack_slots() == f.debug_vars.len()
        && f.debug_vars
            .iter()
            .enumerate()
            .all(|(i, v)| v.slot.index() == i)
}

pub(crate) fn propagate(
    f: &Function,
    insts: impl Iterator<Item = Inst> + Clone,
    addresses: &mut Addresses,
    max_scans: Option<usize>,
) {
    // Most functions present definitions before uses. A second sweep
    // is useful only if a missing base preceded a new address.
    for _ in 0..max_scans.unwrap_or(2) {
        let mut missing = false;
        let mut retry = false;
        for i in insts.clone() {
            if let InstData::Binary {
                op: BinaryOp::Ptradd,
                args,
            } = *f.inst_data(i)
            {
                let Some(&base) = addresses.get(&f.resolve(args[0])) else {
                    missing = true;
                    continue;
                };
                retry |= extend_address(f, addresses, base, i, args[1]) && missing;
            }
        }
        if !retry {
            return;
        }
    }
    if max_scans.is_none() {
        finish_paths(f, insts, addresses);
    }
}

fn extend_address(
    f: &Function,
    addresses: &mut Addresses,
    (slot, offset): (StackSlot, usize),
    inst: Inst,
    addend: Value,
) -> bool {
    let result = f.first_result(inst);
    if let Some(n) = int_const(f, addend).and_then(|n| usize::try_from(n).ok())
        && let Some(end) = access_end(f, slot, offset, n)
        && f.resolve(result) == result
    {
        return addresses.insert(result, (slot, end)).is_none();
    }
    false
}

/// A long chain in reverse layout would require a full scan per
/// addition. Visit the remaining users as their base becomes known.
fn finish_paths(f: &Function, insts: impl Iterator<Item = Inst>, addresses: &mut Addresses) {
    let mut users = crate::user_lists::UserLists::new(f.num_values(), 0);
    let mut ready = Vec::new();
    for i in insts {
        if let InstData::Binary {
            op: BinaryOp::Ptradd,
            args,
        } = *f.inst_data(i)
            && !addresses.contains_key(&f.first_result(i))
        {
            let base = f.resolve(args[0]);
            if users.last(base).is_none() && addresses.contains_key(&base) {
                ready.push(base);
            }
            users.push(base, i);
        }
    }
    while let Some(value) = ready.pop() {
        let base = addresses[&value];
        for i in users.get(value) {
            let InstData::Binary { args, .. } = *f.inst_data(i) else {
                unreachable!()
            };
            if extend_address(f, addresses, base, i, args[1]) {
                ready.push(f.first_result(i));
            }
        }
    }
}

/// Report the type of each ordinary access or `None` for an escaping use.
/// A recognized constant offset keeps the same slot and needs no report.
/// `RESOLVE_OFFSET` admits offset instructions whose result was already aliased
/// to a tracked address. It is used by the suffix cache's observation check.
pub(crate) fn for_each_use<const RESOLVE_OFFSET: bool>(
    f: &Function,
    inst: Inst,
    addresses: &Addresses,
    may_be_address: impl Fn(Value) -> bool,
    mut visit: impl FnMut(StackSlot, usize, Option<Type>),
) {
    let data = f.inst_data(inst);
    // Aggregate va_arg writes its home without an SSA address operand.
    if let InstData::AggregateVaArg { home, .. } = *data {
        visit(home, 0, None);
    }
    data.for_each_operand(|v| {
        let v = f.resolve(v);
        if !may_be_address(v) {
            return;
        }
        let Some(&(slot, offset)) = addresses.get(&v) else {
            return;
        };
        let ty = match *data {
            InstData::Load { addr, ty, flags } if !flags.volatile && f.resolve(addr) == v => {
                Some(ty)
            }
            InstData::Store { addr, value, flags }
                if !flags.volatile && f.resolve(addr) == v && f.resolve(value) != v =>
            {
                Some(f.value_type(value))
            }
            InstData::Binary {
                op: BinaryOp::Ptradd,
                args,
            } if f.resolve(args[0]) == v => {
                let result = f.first_result(inst);
                let result = if RESOLVE_OFFSET {
                    f.resolve(result)
                } else {
                    result
                };
                if addresses.contains_key(&result) {
                    return;
                }
                None
            }
            _ => None,
        };
        visit(slot, offset, ty);
    });
}

/// Frame observers excluded by both stack promotion passes.
pub(crate) fn observes_frame(f: &Function, inst: Inst, allow_empty_barriers: bool) -> bool {
    matches!(
        f.inst_data(inst),
        InstData::Invoke { .. } | InstData::LandingPad { .. }
    ) || observes_frame_besides_unwinding(f, inst, allow_empty_barriers)
}

/// [`observes_frame`] for a pass that handles exception edges itself. An
/// invoke reads a private slot no more than a call does, and a landing pad
/// only defines its two results.
pub(crate) fn observes_frame_besides_unwinding(
    f: &Function,
    inst: Inst,
    allow_empty_barriers: bool,
) -> bool {
    match f.inst_data(inst) {
        InstData::InlineAsm { asm, .. } => !(allow_empty_barriers && asm.is_empty_memory_barrier()),
        InstData::Intrinsic { id, .. } => matches!(
            id,
            keel_ir::Intrinsic::FrameAddress
                | keel_ir::Intrinsic::StackSave
                | keel_ir::Intrinsic::StackRestore
        ),
        InstData::Call { .. } | InstData::CallIndirect { .. } | InstData::Invoke { .. } => {
            f.call_signature(inst).is_some_and(|sig| sig.returns_twice)
        }
        _ => false,
    }
}
