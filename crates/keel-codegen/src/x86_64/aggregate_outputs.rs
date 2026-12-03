//! Replan the System V call before passing an aggregate as SSA words.
use super::aggregate_inputs::register_pieces;
use super::sysv::{self, ArgLoc, RegPiece, Slot};
use crate::aggregate_outputs::Plan;
use crate::aggregate_results::Pieces;
use keel_ir::{Purpose, Signature};

pub(super) fn plan(old: &Signature, call_alignment: u32, prefer_loads: bool) -> Option<Plan> {
    if !Plan::eligible(old) {
        return None;
    }
    let placement = |sig: &Signature| sysv::signature_arg_locs(sig, &super::param_kinds(sig));
    let before = placement(old);
    let split: Vec<_> = old
        .params
        .iter()
        .zip(&before.locs)
        .map(|(param, loc)| {
            let Purpose::ByVal(layout) = &param.purpose else {
                return None;
            };
            match loc {
                ArgLoc::InRegs(_) => register_pieces(layout),
                ArgLoc::OnStack(_) if usize::from(before.ints) == sysv::INT_ARGS.len() => {
                    Pieces::pair(layout)
                }
                _ => None,
            }
        })
        .collect();
    let on_stack = |loc: &ArgLoc| matches!(loc, ArgLoc::Value(Slot::Stack(_)) | ArgLoc::OnStack(_));
    let mut order: Vec<_> = (0..old.params.len()).collect();
    // A rolled-back pair can be placed on the stack before the last GP
    // register is assigned. In the backend's local signature, assign the
    // registers first so two separate scalar words cannot claim it.
    if split
        .iter()
        .zip(&before.locs)
        .any(|(split, loc)| split.is_some() && on_stack(loc))
    {
        order.sort_by_key(|&index| on_stack(&before.locs[index]));
    }
    let plan = Plan::new(old, split, order, prefer_loads)?;
    let after = placement(&plan.signature);
    if before.stack != after.stack
        || before.stack_align(call_alignment) != after.stack_align(call_alignment)
        || before.ints != after.ints
        || before.floats != after.floats
    {
        return None;
    }
    let mut positions = after.locs.iter();
    for &index in &plan.order {
        let loc = &before.locs[index];
        let Some(pieces) = plan.split[index] else {
            if Some(loc) != positions.next() {
                return None;
            }
            continue;
        };
        for piece in 0..pieces.count {
            let same = match (loc, positions.next()?) {
                (ArgLoc::InRegs(regs), ArgLoc::Value(Slot::Regs(register, None))) => {
                    regs.len() == pieces.count
                        && regs[piece]
                            == RegPiece {
                                offset: 8 * piece as u64,
                                loc: *register,
                            }
                }
                (ArgLoc::OnStack(from), ArgLoc::Value(Slot::Stack(at))) => {
                    *at == from + 8 * piece as u32
                }
                _ => false,
            };
            if !same {
                return None;
            }
        }
    }
    Some(plan)
}
