//! Prove the location of each word before replacing a register byval pair.
use crate::abi::{self, ArgKind, ArgLoc, Slot};
use crate::aggregate_outputs::{Plan, is_pair};
use crate::regalloc::Loc;
use keel_ir::Signature;

pub(super) fn plan(old: &Signature, linux: bool, prefer_loads: bool) -> Option<Plan> {
    if !Plan::eligible(old) {
        return None;
    }
    let placement = |sig: &Signature| {
        let kinds: Vec<_> = sig
            .params
            .iter()
            .map(|p| ArgKind::of(p.ty, &p.purpose))
            .collect();
        abi::CallLayout::new(&kinds, sig.params.len(), linux)
    };
    let before = placement(old);
    let split: Vec<_> = old
        .params
        .iter()
        .zip(&before.locations)
        .map(|(param, location)| {
            is_pair(param)
                && matches!(location, ArgLoc::InRegs(regs)
                if matches!(regs.as_slice(), [Loc::Reg(_), Loc::Reg(_)]))
        })
        .collect();

    let plan = Plan::split_pairs(old, split, (0..old.params.len()).collect(), prefer_loads)?;
    let after = placement(&plan.signature);
    if before.stack_bytes != after.stack_bytes || before.copy_bytes != after.copy_bytes {
        return None;
    }
    let mut offset = 0;
    for (index, (location, &split)) in before.locations.iter().zip(&plan.split).enumerate() {
        if split {
            let ArgLoc::InRegs(regs) = location else {
                unreachable!()
            };
            if after.locations[offset..offset + 2]
                != [
                    ArgLoc::Value(Slot::Reg(regs[0])),
                    ArgLoc::Value(Slot::Reg(regs[1])),
                ]
            {
                return None;
            }
            offset += 2;
        } else {
            if *location != after.locations[offset]
                || before.copy_offsets.get(index).copied().flatten()
                    != after.copy_offsets.get(offset).copied().flatten()
            {
                return None;
            }
            offset += 1;
        }
    }
    Some(plan)
}
