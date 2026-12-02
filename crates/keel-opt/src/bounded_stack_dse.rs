//! Bounded block-local overwrites of private, in-bounds stack bytes (opt-in).
use crate::stack_address::{self, access_end};
use keel_ir::fxhash::FxHashSet;
use keel_ir::{Function, InstData, Type};

const MAX_INSTS: usize = 8192;
const MAX_PENDING: usize = 64;

pub fn run(f: &mut Function) -> bool {
    run_scoped(f, false)
}

/// The first asm may observe or expose the frame. Only remove stores already
/// overwritten in the entry block before any asm has executed.
pub(crate) fn run_entry_before_asm(f: &mut Function) -> bool {
    run_scoped(f, true)
}

fn run_scoped(f: &mut Function, entry_before_asm: bool) -> bool {
    if !f.debug_vars.is_empty() || f.debug_loc.is_some() || f.num_values() > 32768 {
        return false;
    }
    let entry = f.entry_block();
    if entry_before_asm
        && !entry.is_some_and(|block| {
            f.block_insts(block)
                .iter()
                .any(|&i| matches!(f.inst_data(i), InstData::InlineAsm { .. }))
        })
    {
        return false;
    }
    let insts: Vec<_> = f
        .layout_insts()
        .take(MAX_INSTS + 1)
        .map(|(_, i)| i)
        .collect();
    if insts.len() > MAX_INSTS
        || insts.iter().any(|&i| match f.inst_data(i) {
            InstData::InlineAsm { .. } => !entry_before_asm,
            InstData::Invoke { .. }
            | InstData::LandingPad { .. }
            | InstData::Intrinsic {
                id:
                    keel_ir::Intrinsic::FrameAddress
                    | keel_ir::Intrinsic::StackSave
                    | keel_ir::Intrinsic::StackRestore,
                ..
            } => true,
            InstData::Call { .. } | InstData::CallIndirect { .. } => {
                entry_before_asm && f.call_signature(i).is_some_and(|sig| sig.returns_twice)
            }
            _ => false,
        })
    {
        return false;
    }
    let addresses = stack_address::discover(f, insts.iter().copied(), Some(8));
    let mut escaped = FxHashSet::default();
    for &i in &insts {
        if let InstData::AggregateVaArg { home, .. } = f.inst_data(i) {
            escaped.insert(*home);
        }
        if f.lifetime_marker_slot(i).is_some() {
            continue;
        }
        stack_address::for_each_use::<false>(
            f,
            i,
            &addresses,
            |_| true,
            |slot, offset, ty| {
                if ty
                    .and_then(Type::bytes)
                    .and_then(|width| access_end(f, slot, offset, width as usize))
                    .is_none()
                {
                    escaped.insert(slot);
                }
            },
        );
    }
    let private_range = |f: &Function, addr, ty: Type| {
        let &(slot, offset) = addresses.get(&f.resolve(addr))?;
        if escaped.contains(&slot) {
            return None;
        }
        let end = access_end(f, slot, offset, ty.bytes()? as usize)?;
        Some((slot, offset, end))
    };
    let blocks: Vec<_> = f
        .blocks()
        .filter(|b| !entry_before_asm || Some(*b) == entry)
        .collect();
    let mut changed = false;
    for b in blocks {
        let mut pending = Vec::new();
        let mut dead = FxHashSet::default();
        for &i in f.block_insts(b) {
            if entry_before_asm && matches!(f.inst_data(i), InstData::InlineAsm { .. }) {
                break;
            }
            if f.inst_loc(i).is_some() {
                pending.clear();
                continue;
            }
            match *f.inst_data(i) {
                InstData::Store { addr, value, flags } if !flags.volatile && flags.notrap => {
                    let Some((slot, offset, end)) = private_range(f, addr, f.value_type(value))
                    else {
                        pending.clear();
                        continue;
                    };
                    pending.retain(|&(old, s, start, stop)| {
                        let overwritten = s == slot && offset <= start && end >= stop;
                        if overwritten {
                            dead.insert(old);
                        }
                        !overwritten
                    });
                    if pending.len() == MAX_PENDING {
                        pending.clear();
                    }
                    pending.push((i, slot, offset, end));
                }
                InstData::Load { addr, ty, flags } if !flags.volatile && flags.notrap => {
                    let Some((slot, offset, end)) = private_range(f, addr, ty) else {
                        pending.clear();
                        continue;
                    };
                    // This read cannot fault or observe bytes in a different
                    // private object or a disjoint range of this object.
                    pending
                        .retain(|&(_, s, start, stop)| s != slot || end <= start || offset >= stop);
                }
                // Unknown reads, calls, atomics, traps and lifetime resets end
                // the overwrite window.
                ref d
                    if !d.is_pinned()
                        && !d.memory_effects().may_read()
                        && !d.memory_effects().may_write() => {}
                InstData::StackAddr { .. } => {}
                _ => pending.clear(),
            }
        }
        let removed: Vec<_> = f
            .block_insts(b)
            .iter()
            .copied()
            .filter(|i| dead.contains(i))
            .collect();
        changed |= !removed.is_empty();
        f.remove_insts(b, &removed);
    }
    changed
}
