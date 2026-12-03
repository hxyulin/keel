use super::sysv::{self, ArgLoc, Slot};
use crate::aggregate_inputs::{self, ArgumentLocation, Placement};
use crate::aggregate_results::Pieces;
use crate::regalloc::Loc;
use keel_ir::{Function, Layout};
use std::borrow::Cow;

impl ArgumentLocation for ArgLoc {
    fn pieces(&self, layout: &Layout) -> Option<Pieces> {
        let Self::InRegs(parts) = self else {
            return None;
        };
        Pieces::words(layout).filter(|pieces| {
            parts.len() == pieces.count
                && parts.iter().enumerate().all(|(index, part)| {
                    part.offset as usize == 8 * index && matches!(part.loc, Loc::Reg(_))
                })
        })
    }

    fn piece_register(&self, index: usize) -> Option<Loc> {
        match self {
            Self::InRegs(parts) => parts.get(index).map(|part| part.loc),
            _ => None,
        }
    }

    fn scalar_register(&self) -> Option<Loc> {
        match self {
            Self::Value(Slot::Regs(register, None)) => Some(*register),
            _ => None,
        }
    }
}

pub(super) fn promote(f: &Function, debug: bool, call_alignment: u32) -> Cow<'_, Function> {
    aggregate_inputs::promote(f, debug, |sig| {
        let placement = sysv::signature_arg_locs(
            sig,
            &sig.params
                .iter()
                .map(|p| sysv::signature_param_kind(sig, p))
                .collect::<Vec<_>>(),
        );
        let stack_align = placement.stack_align(call_alignment);
        Placement {
            locs: placement.locs,
            stack: placement.stack,
            stack_align,
        }
    })
}
