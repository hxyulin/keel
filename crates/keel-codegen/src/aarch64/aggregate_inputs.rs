use crate::abi::{self, ArgKind, ArgLoc, Slot, StructClass};
use crate::aggregate_inputs::{self, ArgumentLocation, Placement};
use crate::aggregate_results::Pieces;
use crate::regalloc::Loc;
use keel_ir::{Function, InstData, Layout, Purpose};
use std::borrow::Cow;

/// The argument or result registers of an aggregate, if they each hold one
/// scalar.
pub(super) fn register_pieces(layout: &Layout) -> Option<Pieces> {
    match abi::classify(layout) {
        StructClass::Hfa { ty, count } if ty.is_float() => Some(Pieces {
            ty,
            count: count as usize,
        }),
        StructClass::Gprs { .. } => Pieces::words(layout),
        _ => None,
    }
}

impl ArgumentLocation for ArgLoc {
    fn pieces(&self, layout: &Layout) -> Option<Pieces> {
        matches!(self, Self::InRegs(_)).then(|| register_pieces(layout))?
    }

    fn piece_register(&self, index: usize) -> Option<Loc> {
        match self {
            Self::InRegs(parts) => parts.get(index).copied(),
            _ => None,
        }
    }

    fn scalar_register(&self) -> Option<Loc> {
        match self {
            Self::Value(Slot::Reg(register)) => Some(*register),
            _ => None,
        }
    }
}

pub(super) fn promote(f: &mut Cow<'_, Function>, debug: bool, linux: bool, scheduled: bool) {
    // Large dispatches trade register lifetimes for a smaller frame.
    if !scheduled
        || debug
        || !f
            .sig
            .params
            .iter()
            .any(|p| matches!(p.purpose, Purpose::ByVal(_)))
        || f.layout_insts().any(|(_, inst)| {
            matches!(f.inst_data(inst), InstData::Switch { cases, .. } if cases.len() >= 24)
        })
    {
        return;
    }

    aggregate_inputs::promote(f, debug, |sig| {
        let kinds: Vec<_> = sig
            .params
            .iter()
            .map(|p| ArgKind::of(p.ty, &p.purpose))
            .collect();
        let (locs, stack) = abi::arg_locs_for(&kinds, kinds.len(), linux);
        Placement {
            locs,
            stack,
            stack_align: 16,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incoming_words_preserve_stack_arguments_and_observable_homes() {
        let source = "
decl @observe(ptr)
func @read(ptr byval [2 x i64], i64, ptr byval [2 x i64], i64, i64, i64, ptr byval [2 x i64], i64) -> i64 cc(c) {
block0(v0:ptr, v1:i64, v2:ptr, v3:i64, v4:i64, v5:i64, v6:ptr, v7:i64):
    v8 = load.i64 v0
    v9 = iconst.i64 12
    v10 = ptradd v2, v9
    v11 = load.i32 align 4 v10
    v12 = uext.i64 v11
    v13 = load.i64 v6
    v14 = xor v8, v12
    v15 = xor v14, v13
    v16 = xor v15, v7
    return v16
}
";
        let module = keel_ir::parse(source).unwrap();
        let original = &module.functions[0];
        for linux in [false, true] {
            let mut candidate = Cow::Borrowed(original);
            promote(&mut candidate, false, linux, true);
            assert!(matches!(candidate, Cow::Owned(_)));
            let byval_positions: Vec<_> = candidate
                .sig
                .params
                .iter()
                .enumerate()
                .filter_map(|(index, param)| {
                    matches!(param.purpose, Purpose::ByVal(_)).then_some(index)
                })
                .collect();
            assert_eq!(byval_positions, [8]);
            keel_ir::verify_module(&keel_ir::parse(&format!("{candidate}")).unwrap()).unwrap();
            let mut unscheduled = Cow::Borrowed(original);
            promote(&mut unscheduled, false, linux, false);
            assert!(matches!(unscheduled, Cow::Borrowed(_)));
        }

        let escaped = source.replace(
            "    v8 =",
            "    call @observe(v0)\n    call @observe(v2)\n    v8 =",
        );
        let escaped = keel_ir::parse(&escaped).unwrap();
        let mut candidate = Cow::Borrowed(&escaped.functions[0]);
        promote(&mut candidate, false, false, true);
        assert!(matches!(candidate, Cow::Borrowed(_)));
    }
}
