//! Prove the location of each register before replacing a byval argument.
use super::aggregate_inputs::register_pieces;
use crate::abi::{self, ArgKind, ArgLoc, Slot};
use crate::aggregate_outputs::Plan;
use keel_ir::{Purpose, Signature};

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
        .map(|(param, location)| match &param.purpose {
            Purpose::ByVal(layout) if matches!(location, ArgLoc::InRegs(_)) => {
                register_pieces(layout)
            }
            _ => None,
        })
        .collect();

    let plan = Plan::new(old, split, (0..old.params.len()).collect(), prefer_loads)?;
    let after = placement(&plan.signature);
    if before.stack_bytes != after.stack_bytes || before.copy_bytes != after.copy_bytes {
        return None;
    }
    let mut offset = 0;
    for (index, (location, split)) in before.locations.iter().zip(&plan.split).enumerate() {
        if split.is_some() {
            let ArgLoc::InRegs(regs) = location else {
                unreachable!()
            };
            for &register in regs {
                if after.locations[offset] != ArgLoc::Value(Slot::Reg(register)) {
                    return None;
                }
                offset += 1;
            }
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
