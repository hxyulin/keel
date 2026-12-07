//! Checks value and cleanup contracts against the complete declaration tables.

use super::{R, fold::selected_arm};
use crate::ast::{Expr, ExprKind, ExprUse, FuncDef};
use crate::ast_visit::{Visitor, walk_expr};
use crate::types::{FuncTy, Ty};
use crate::unit::Unit;
use crate::{Error, Loc};

/// Rejects unsupported values in everything that could be emitted.
pub(super) struct ValueCheck<'g, 'a>(pub(super) &'g Unit<'a>);

impl<'a> Visitor<'a> for ValueCheck<'_, 'a> {
    type Error = Error;

    fn expression(&mut self, e: &Expr<'a>, use_: ExprUse) -> R<()> {
        self.0.check_value_expr(e, use_)?;
        // Type-generic macros such as glibc's `fpclassify` name a function
        // for each type and select one with a constant condition.
        if let Some((cond, arm)) = selected_arm(e, self.0.c_layout) {
            self.expr(cond)?;
            return self.expr(arm);
        }
        walk_expr(self, e)
    }
}

impl Unit<'_> {
    // Validate even discarded static/inline bodies against callback and
    // direct-call contracts added by later declarations in the unit.
    pub(super) fn validate_definition(&self, def: &FuncDef<'_>) -> R<()> {
        self.check_value_signature(def.ty, def.loc)?;
        // Run before pruning: discarded definitions cannot hide unsafe ABI
        // calls, varargs, aggregate reads/copies or unsupported locals.
        for local in def.locals.iter().filter(|l| !l.compound_literal) {
            self.check_value_type(&local.ty, def.loc)?;
        }
        ValueCheck(self).statements(def.body)?;
        if def.locals.iter().any(|l| l.cleanup.is_some()) {
            for &(g, loc) in &def.direct_calls {
                if crate::parse::nonlocal_exit(&self.globals[g]) {
                    return Err(Error::new(
                        loc,
                        "nonlocal exit/returns-twice call in a function containing cleanup locals is not supported yet",
                    ));
                }
            }
        }
        for (g, loc) in def.locals.iter().filter_map(|l| l.cleanup) {
            let callback = &self.globals[g];
            if callback.incompatible_return {
                return Err(Error::new(
                    loc,
                    "cleanup function has incompatible return-type redeclarations",
                ));
            }
            if crate::parse::nonlocal_exit(callback) || callback.function_attrs.noreturn {
                return Err(Error::new(loc, "cleanup callback must return normally"));
            }
        }
        Ok(())
    }

    fn check_value_expr(&self, e: &Expr<'_>, use_: ExprUse) -> R<()> {
        // Literal storage recorded during parsing may belong to an unevaluated
        // query. Reaching its expression here establishes actual materialization,
        // even when only its address (or a supported member) is requested.
        if let ExprKind::CompoundLit(..) = e.kind {
            self.check_value_type(&e.ty, e.loc)?;
        }
        if let ExprKind::Global(g) = e.kind
            && self.globals[g].compound_literal
        {
            self.check_value_type(&e.ty, e.loc)?;
            if let Some(init) = &self.globals[g].init {
                ValueCheck(self).initializer(init)?;
            }
        }
        // Array expressions decay to pointers. Taking an object's address or
        // computing a member address does not read the containing value.
        if use_ != ExprUse::Address && !matches!(e.ty, Ty::Array(_)) {
            self.check_value_type(&e.ty, e.loc)?;
        }
        if let ExprKind::Global(_) = e.kind
            && let Ty::Func(fty) = e.ty
        {
            self.check_value_signature(fty, e.loc)?;
        }
        if let ExprKind::Call(callee, _) = e.kind
            && let Some(fty) = callee.ty.pointee().and_then(Ty::func)
        {
            self.check_value_signature(fty, e.loc)?;
        }
        Ok(())
    }

    pub(super) fn check_value_type(&self, ty: &Ty, loc: Loc) -> R<()> {
        if let Some(name) = self.types().contents(ty).unsupported {
            return Err(Error::new(
                loc,
                format!("values containing `{name}` are not supported"),
            ));
        }
        Ok(())
    }

    fn check_value_signature(&self, fty: &FuncTy, loc: Loc) -> R<()> {
        if fty.microsoft_x64 {
            return Err(Error::new(
                loc,
                "evaluated ms_abi function calls, addresses and definitions require unsupported Microsoft x64 ABI lowering",
            ));
        }
        for ty in std::iter::once(&fty.ret).chain(fty.params) {
            self.check_value_type(ty, loc)?;
        }
        Ok(())
    }
}
