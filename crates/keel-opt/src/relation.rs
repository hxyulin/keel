//! Sets of ways in which two integers can compare.
use keel_ir::IntCC;

/// Signed and unsigned order at once: a set of the five states below.
pub(crate) type Relation = u8;
pub(crate) const EQ: Relation = 1;
const ULT_SLT: Relation = 2;
const ULT_SGT: Relation = 4;
const UGT_SLT: Relation = 8;
const UGT_SGT: Relation = 16;
pub(crate) const ANY: Relation = 31;

/// The states in which `cond` holds.
pub(crate) fn of(cond: IntCC) -> Relation {
    match cond {
        IntCC::Eq => EQ,
        IntCC::Ult => ULT_SLT | ULT_SGT,
        IntCC::Ugt => UGT_SLT | UGT_SGT,
        IntCC::Slt => ULT_SLT | UGT_SLT,
        IntCC::Sgt => ULT_SGT | UGT_SGT,
        IntCC::Ne | IntCC::Ule | IntCC::Uge | IntCC::Sle | IntCC::Sge => ANY & !of(cond.inverted()),
    }
}

/// The condition that holds in exactly these states.
pub(crate) fn condition(relation: Relation) -> Option<IntCC> {
    use IntCC::*;
    [Eq, Ne, Ult, Ule, Ugt, Uge, Slt, Sle, Sgt, Sge]
        .into_iter()
        .find(|&cond| of(cond) == relation)
}

/// The relation with its operands exchanged.
pub(crate) fn mirrored(relation: Relation) -> Relation {
    relation & EQ
        | (relation & ULT_SLT) << 3
        | (relation & UGT_SGT) >> 3
        | (relation & ULT_SGT) << 1
        | (relation & UGT_SLT) >> 1
}

/// How two `iconst` immediates compare. They are sign-extended, which keeps
/// both their signed and unsigned order.
pub(crate) fn of_constants(a: i64, b: i64) -> Relation {
    match ((a as u64) < b as u64, a < b) {
        _ if a == b => EQ,
        (true, true) => ULT_SLT,
        (true, false) => ULT_SGT,
        (false, true) => UGT_SLT,
        (false, false) => UGT_SGT,
    }
}
