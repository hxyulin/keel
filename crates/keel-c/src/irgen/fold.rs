//! Frontend folds of literal operations, identities and branch conditions.

use super::*;

/// How deep `fold_int` looks, bounding the work for any tree. Flag masks
/// spelled `A | B | C | ...` are long left-leaning chains.
pub(super) const FOLD_DEPTH: u32 = 32;

/// Whether `x op k` is `x` for integer `x` of type `ty`.
pub(super) fn right_identity(op: BinOp, k: i64, ty: &Ty, layout: CDataLayout) -> bool {
    match op {
        BinOp::Add | BinOp::Sub | BinOp::Or | BinOp::Xor | BinOp::Shl | BinOp::Shr => k == 0,
        BinOp::Mul | BinOp::Div => k == 1,
        BinOp::And => k == crate::eval::wrap_literal(-1, ty, layout),
        _ => false,
    }
}

/// Whether `k op x` is `x`.
pub(super) fn left_identity(op: BinOp, k: i64, ty: &Ty, layout: CDataLayout) -> bool {
    matches!(
        op,
        BinOp::Add | BinOp::Or | BinOp::Xor | BinOp::Mul | BinOp::And
    ) && right_identity(op, k, ty, layout)
}

/// A literal, or an operation on literals, whose evaluation does nothing
/// and cannot fail.
pub(super) fn inert(e: &Expr<'_>, layout: CDataLayout) -> bool {
    match &e.kind {
        ExprKind::Int(_) | ExprKind::Float(_) => true,
        ExprKind::Cast(a) => convertible(&a.ty, &e.ty) && inert(a, layout),
        _ => fold_int(e, FOLD_DEPTH, layout).is_some(),
    }
}

/// Whether `FnGen::convert` (or a cast to `void`) accepts this conversion.
pub(super) fn convertible(from: &Ty, to: &Ty) -> bool {
    let wide = |t: &Ty| t.int_kind().is_some_and(|k| k.size() == 16);
    *to == Ty::Void
        || from.is_scalar()
            && to.is_scalar()
            && from.unusable().is_none()
            && to.unusable().is_none()
            && !((from.is_float() || from.is_complex()) && (to.is_ptr() || wide(to)))
            && !((to.is_float() || to.is_complex()) && (from.is_ptr() || wide(from)))
}

/// An expression that is non-zero exactly when `e` is, and evaluates the
/// same way: conversions to `_Bool`, between pointers and to an integer at
/// least as wide, and `__builtin_expect` with inert expectations.
pub(super) fn same_truth<'e, 'a>(e: &'e Expr<'a>, layout: CDataLayout) -> Option<&'e Expr<'a>> {
    match &e.kind {
        ExprKind::Cast(a) => {
            let to_bool = e.ty == Ty::Int(IntKind::Bool)
                && (a.ty.is_integer() || a.ty.is_ptr() || a.ty.is_real_float());
            let keeps = to_bool
                || e.ty.is_ptr() && a.ty.is_ptr()
                || matches!((e.ty.int_kind(), a.ty.int_kind()),
                    (Some(to), Some(from)) if to.size_with_layout(layout) >= from.size_with_layout(layout));
            keeps.then_some(&**a)
        }
        ExprKind::Builtin(Builtin::Hint | Builtin::Expect, args)
            if args[1..].iter().all(|e| inert(e, layout)) =>
        {
            Some(&args[0])
        }
        _ => None,
    }
}

/// `e` with `same_truth` applied as far as it goes.
fn strip_truth<'e, 'a>(mut e: &'e Expr<'a>, layout: CDataLayout) -> &'e Expr<'a> {
    while let Some(inner) = same_truth(e, layout) {
        e = inner;
    }
    e
}

pub(super) fn expect_truth(mut expression: &Expr<'_>, layout: CDataLayout) -> Option<bool> {
    let mut inverted = false;
    loop {
        match &expression.kind {
            ExprKind::Builtin(Builtin::Expect, args) => {
                let expected = fold_int(&args[1], FOLD_DEPTH, layout)? != 0;
                return Some(expected ^ inverted);
            }
            ExprKind::Unary(UnOp::Not, inner) => {
                expression = inner;
                inverted = !inverted;
            }
            _ => expression = same_truth(expression, layout)?,
        }
    }
}

/// An integer comparison `a op b` under truth-preserving wrappers, so that
/// `(a op b) != 0` is `a op b`. Float comparisons are excluded: with NaN,
/// negating one is not the opposite comparison.
pub(super) fn int_comparison<'e, 'a>(
    e: &'e Expr<'a>,
    layout: CDataLayout,
) -> Option<(BinOp, &'e Expr<'a>, &'e Expr<'a>)> {
    match &strip_truth(e, layout).kind {
        ExprKind::Binary(op, a, b) if op.is_comparison() && !a.ty.is_float() => Some((*op, a, b)),
        _ => None,
    }
}

/// Keep the likely-success path of an unsigned range check on a newly
/// assigned value in fallthrough order. Reverse postorder visits the
/// second edge first in the final layout.
pub(super) fn expected_fallthrough<'e, 'a>(
    expression: &'e Expr<'a>,
    layout: CDataLayout,
) -> Option<(BinOp, &'e Expr<'a>, &'e Expr<'a>)> {
    let ExprKind::Builtin(Builtin::Expect, args) = expression.kind else {
        return None;
    };
    if fold_int(&args[1], FOLD_DEPTH, layout) != Some(1) {
        return None;
    }
    let mut cond = same_truth(expression, layout)?;
    let mut negate = true;
    loop {
        cond = strip_truth(cond, layout);
        match cond.kind {
            ExprKind::Unary(UnOp::Not, inner) => {
                cond = inner;
                negate = !negate;
            }
            ExprKind::Binary(op @ (BinOp::Lt | BinOp::Le), a, b)
                if negate
                    && a.ty.int_kind().is_some_and(|kind| !kind.signed())
                    && matches!(strip_truth(a, layout).kind, ExprKind::Assign(..))
                    && fold_int(b, FOLD_DEPTH, layout).is_some_and(|bound| bound >= 0) =>
            {
                return Some((negated(op), a, b));
            }
            _ => return None,
        }
    }
}

/// The condition and the only arm to emit, if `e` is a conditional with a
/// constant condition and no label in its other arm.
pub(super) fn selected_arm<'e, 'a>(
    e: &'e Expr<'a>,
    layout: CDataLayout,
) -> Option<(&'e Expr<'a>, &'e Expr<'a>)> {
    let ExprKind::Cond(cond, yes, no) = e.kind else {
        return None;
    };
    let (arm, other) = if fold_int(cond, FOLD_DEPTH, layout)? != 0 {
        (yes, no)
    } else {
        (no, yes)
    };
    no_statements(other, 64).then_some((cond, arm))
}

/// Whether `e` contains no statement (so no label) and no compound literal,
/// looking at most `budget` nodes deep.
pub(super) fn no_statements(e: &Expr<'_>, budget: u32) -> bool {
    let Some(budget) = budget.checked_sub(1) else {
        return false;
    };
    !matches!(
        e.kind,
        ExprKind::CompoundLit(..) | ExprKind::StmtExpr { .. }
    ) && e
        .kind
        .visit_operands(|operand, _| no_statements(operand, budget).then_some(()).ok_or(()))
        .is_ok()
}

/// The comparison true exactly when `op` is false.
pub(super) fn negated(op: BinOp) -> BinOp {
    match op {
        BinOp::Eq => BinOp::Ne,
        BinOp::Ne => BinOp::Eq,
        BinOp::Lt => BinOp::Ge,
        BinOp::Ge => BinOp::Lt,
        BinOp::Le => BinOp::Gt,
        BinOp::Gt => BinOp::Le,
        _ => unreachable!("not a comparison"),
    }
}

/// `x != 0` or `x == 0` with integer `x` and a literal zero: whether it is
/// `!=`, and `x`.
pub(super) fn zero_test<'e, 'a>(e: &'e Expr<'a>) -> Option<(bool, &'e Expr<'a>)> {
    match &e.kind {
        ExprKind::Binary(op, x, z) => Some((zero_test_op(*op, x, z)?, x)),
        _ => None,
    }
}

/// `zero_test` of `x op z`.
pub(super) fn zero_test_op(op: BinOp, x: &Expr<'_>, z: &Expr<'_>) -> Option<bool> {
    (matches!(op, BinOp::Ne | BinOp::Eq) && x.ty.is_integer() && matches!(z.kind, ExprKind::Int(0)))
        .then_some(op == BinOp::Ne)
}
