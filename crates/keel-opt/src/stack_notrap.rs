//! Marks loads and stores `notrap` when they provably fall inside a fixed
//! stack slot.
//!
//! A fixed slot stays mapped for the whole frame, so an access within its
//! bounds cannot fault, even when the slot's address escapes. The address
//! must be a slot's `stack_addr` or a chain of constant, non-negative
//! `ptradd`s from it, as [`crate::stack_address::propagate`] proves. That
//! holds for slots with lifetime markers too: their bytes stay mapped, and
//! an access outside a lifetime is undefined whatever its flags say.
//! Alignment is not inferred. Volatile accesses are left alone.
use crate::stack_address::{self, access_end, max_width};
use keel_ir::{Function, InstData};

pub fn run(f: &mut Function) -> bool {
    if f.num_stack_slots() == 0 {
        return false;
    }
    let mut addresses = stack_address::seeds(f, f.layout_insts().map(|(_, i)| i));
    if addresses.is_empty() {
        return false;
    }
    // A `ptradd` operand's definition dominates it, so one scan in reverse
    // postorder finds every chain. Fast and Basic run this pass, so it must
    // not loop until nothing changes.
    let rpo = crate::fast::reverse_postorder(f);
    let insts = rpo.iter().flat_map(|&b| f.block_insts(b).iter().copied());
    stack_address::propagate(f, insts, &mut addresses, Some(1));
    let inside = |addr, ty, flags: keel_ir::MemoryFlags| {
        addresses
            .get(&f.resolve(addr))
            .is_some_and(|&(slot, offset)| {
                let slot_align = f.stack_slot(slot).align;
                flags.align <= slot_align
                    && offset.is_multiple_of(flags.align as usize)
                    && access_end(f, slot, offset, max_width(ty)).is_some()
            })
    };
    let work: Vec<_> = f
        .layout_insts()
        .filter(|&(_, i)| match *f.inst_data(i) {
            InstData::Load { flags, ty, addr } => {
                !flags.notrap && !flags.volatile && inside(addr, ty, flags)
            }
            InstData::Store { flags, value, addr } => {
                !flags.notrap
                    && !flags.volatile
                    && inside(addr, f.value_type(f.resolve(value)), flags)
            }
            _ => false,
        })
        .map(|(_, i)| i)
        .collect();
    for &i in &work {
        if let InstData::Load { mut flags, .. } | InstData::Store { mut flags, .. } =
            *f.inst_data(i)
        {
            flags.notrap = true;
            f.set_mem_flags(i, flags);
        }
    }
    !work.is_empty()
}
