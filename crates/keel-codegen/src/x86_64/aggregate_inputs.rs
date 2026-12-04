use super::sysv::{self, ArgLoc, Class, Slot};
use crate::aggregate_inputs::{self, ArgumentLocation, Placement};
use crate::aggregate_results::Pieces;
use crate::regalloc::Loc;
use keel_ir::{Function, Layout, Type};
use std::borrow::Cow;

/// An aggregate of only floats, in one or two XMM registers. Each register
/// holds eight bytes, so two `float` members share one.
fn floats(layout: &Layout) -> Option<Pieces> {
    let size = layout.checked_size()?;
    let sse = matches!(size, 8 | 16)
        && layout.align() <= 8
        && layout.leaves().iter().all(|(_, ty)| ty.is_float())
        && sysv::classify(layout)?
            .iter()
            .all(|class| *class == Class::Sse);
    sse.then_some(Pieces {
        ty: Type::F64,
        count: size as usize / 8,
    })
}

/// The registers of an argument or result made of two integers or of floats.
pub(super) fn register_pieces(layout: &Layout) -> Option<Pieces> {
    Pieces::pair(layout).or_else(|| floats(layout))
}

impl ArgumentLocation for ArgLoc {
    fn pieces(&self, layout: &Layout) -> Option<Pieces> {
        let Self::InRegs(parts) = self else {
            return None;
        };
        let pieces = floats(layout).or_else(|| Pieces::words(layout))?;
        let complete = parts.len() == pieces.count
            && parts.iter().enumerate().all(|(index, part)| {
                part.offset as usize == 8 * index
                    && matches!(part.loc, Loc::FReg(_)) == pieces.ty.is_float()
            });
        complete.then_some(pieces)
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
