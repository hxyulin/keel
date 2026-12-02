//! Computed-goto dispatch tables and the expression visitors that find them.

use super::*;
use crate::ast_visit::{Visitor, walk_expr};

/// A bounded fusion of `goto *constant_table[index]` into the existing
/// shared switch. Numeric label values and ordinary table uses never change.
pub(super) struct DispatchTable {
    pub(super) global: usize,
    pub(super) labels: Vec<usize>,
}

/// Deliberately accept only the parser's ordinary pointer-array subscript.
/// In particular, do not strip casts, commute pointer arithmetic, or infer
/// equivalence after modular multiplication by the element size.
pub(super) fn dispatch_index<'e, 'a>(target: &'e Expr<'a>) -> Option<(usize, &'e Expr<'a>)> {
    let ExprKind::Deref(address) = &target.kind else {
        return None;
    };
    let ExprKind::PtrAdd(base, index, 8) = &address.kind else {
        return None;
    };
    let ExprKind::Addr(array) = &base.kind else {
        return None;
    };
    let ExprKind::Global(global) = array.kind else {
        return None;
    };
    if !matches!(target.ty, Ty::Ptr(_)) || !matches!(index.ty, Ty::Int(IntKind::Long)) {
        return None;
    }
    Some((global, index))
}

// Global::is_const describes emitted data, and currently loses the pointer
// qualifier for arrays. Prove source immutability from the retained type shape
// instead; never mistake const pointees for const pointer elements.
fn constant_elements(sugar: &Sugar, defs: &[TypedefDef<'_>]) -> bool {
    match sugar {
        Sugar::Const(_) => true,
        Sugar::Array(inner) | Sugar::Restrict(inner) | Sugar::Volatile(inner) => {
            constant_elements(inner, defs)
        }
        Sugar::Typedef(i) => constant_elements(&defs[*i].sugar, defs),
        _ => false,
    }
}

impl DispatchTable {
    pub(super) fn for_function(p: &crate::unit::Unit<'_>, def: &FuncDef<'_>) -> Option<Self> {
        if def.label_addrs.is_empty() {
            return None;
        }
        let mut selected = None;
        for stmt in def.body {
            visit_stmt_exprs(stmt, &mut |target, use_| {
                if use_ != ExprUse::IndirectGoto {
                    return Some(());
                }
                let (global, _) = dispatch_index(target)?;
                if target.sugar.is_volatile(p.typedefs) {
                    return None;
                }
                if selected.is_some_and(|previous| previous != global) {
                    return None;
                }
                selected = Some(global);
                Some(())
            })?;
        }
        let global = selected?;
        let object = &p.globals[global];
        if !object.internal
            || !object.defined
            || !constant_elements(&object.sugar, p.typedefs)
            || object.thread_local
            || object.sugar.is_volatile(p.typedefs)
        {
            return None;
        }
        let Ty::Array(&ArrayTy {
            elem: element,
            len: Some(len),
            ..
        }) = object.ty
        else {
            return None;
        };
        if !matches!(element, Ty::Ptr(_))
            || len == 0
            || len > 4096
            || len > 2 * def.label_addrs.len() as u64
        {
            return None;
        }
        let mut labels = vec![0; len as usize];
        for item in object.init.as_ref()?.items {
            let InitItem::Expr {
                offset,
                expr,
                bits: None,
            } = item
            else {
                return None;
            };
            if offset % 8 != 0 || offset / 8 >= len || !matches!(expr.ty, Ty::Ptr(_)) {
                return None;
            }
            let label = eval(expr)?.int()?;
            let label = usize::try_from(label).ok()?;
            if label > def.label_addrs.len() {
                return None;
            }
            // Match data(): zero-fill first, then apply flattened writes in
            // order, including repeated and designated initializers.
            labels[*offset as usize / 8] = label;
        }
        Some(Self { global, labels })
    }
}

/// Inspect evaluated expressions, including GNU statement expressions. Keep
/// address computations distinct from value reads and identify indirect gotos
/// for dispatch-table recognition. Returning None stops the traversal.
pub(super) fn visit_stmt_exprs(
    stmt: &Stmt<'_>,
    f: &mut impl FnMut(&Expr<'_>, ExprUse) -> Option<()>,
) -> Option<()> {
    Expressions(f).statement(stmt).ok()
}

pub(super) fn visit_init_exprs(
    init: &Init<'_>,
    f: &mut impl FnMut(&Expr<'_>, ExprUse) -> Option<()>,
) -> Option<()> {
    Expressions(f).initializer(init).ok()
}

struct Expressions<F>(F);

impl<'a, F: FnMut(&Expr<'a>, ExprUse) -> Option<()>> Visitor<'a> for Expressions<F> {
    type Error = ();

    fn expression(&mut self, expr: &Expr<'a>, use_: ExprUse) -> Result<(), ()> {
        (self.0)(expr, use_).ok_or(())?;
        walk_expr(self, expr)
    }
}
