//! Source uses of declarations and labels for the unused-warning group.

use super::{Attrs, Error, Expr, ExprKind, Global, HashSet, Loc, Local, LocalId, Parser, Stmt, Ty};
use crate::UnusedWarnings;
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
struct Declaration {
    loc: Loc,
    suppressed: bool,
}

struct Uses {
    decl: Declaration,
    references: usize,
    writes: usize,
}

/// BTreeMap keeps diagnostics in declaration order. No tracking structures
/// are allocated for a translation unit with these warnings disabled.
#[derive(Default)]
pub(super) struct Objects(BTreeMap<usize, Uses>);

impl Objects {
    pub(super) fn declaration(&mut self, id: usize, loc: Loc, suppressed: bool) {
        let uses = self.0.entry(id).or_insert(Uses {
            decl: Declaration { loc, suppressed },
            references: 0,
            writes: 0,
        });
        uses.decl.suppressed |= suppressed;
    }

    pub(super) fn reference(&mut self, id: usize) {
        if let Some(uses) = self.0.get_mut(&id) {
            uses.references += 1;
        }
    }

    fn write(&mut self, id: usize) {
        if let Some(uses) = self.0.get_mut(&id) {
            uses.writes += 1;
        }
    }

    pub(super) fn local_warnings(
        self,
        checks: UnusedWarnings,
        params: &[LocalId],
        locals: &[Local<'_>],
        warnings: &mut Vec<Error>,
    ) {
        for (id, uses) in self.0 {
            if uses.decl.suppressed || uses.references > uses.writes || locals[id].cleanup.is_some()
            {
                continue;
            }
            let name = locals[id].name;
            let warning = match (params.contains(&id), uses.writes != 0) {
                (true, true) if checks.set_parameters => {
                    format!("parameter `{name}` set but not used [-Wunused-but-set-parameter]")
                }
                (true, false) if checks.parameters => {
                    format!("unused parameter `{name}` [-Wunused-parameter]")
                }
                (false, true) if checks.set_variables => {
                    format!("variable `{name}` set but not used [-Wunused-but-set-variable]")
                }
                (false, false) if checks.variables => {
                    format!("unused variable `{name}` [-Wunused-variable]")
                }
                _ => continue,
            };
            warnings.push(Error::new(uses.decl.loc, warning));
        }
    }

    pub(super) fn global_warnings(
        self,
        checks: UnusedWarnings,
        globals: &[Global<'_>],
        warnings: &mut Vec<Error>,
    ) {
        for (id, uses) in self.0 {
            let global = &globals[id];
            if uses.decl.suppressed
                || uses.references != 0
                || !global.internal
                || global.used
                || global.retain.is_some()
                || global.lifecycle.is_some()
            {
                continue;
            }
            let name = global.name;
            let warning = if global.ty.func().is_some() && checks.functions {
                if global.func.is_none() {
                    format!(
                        "function `{name}` declared static but never defined [-Wunused-function]"
                    )
                } else {
                    format!("unused function `{name}` [-Wunused-function]")
                }
            } else if global.defined && global.ty.func().is_none() {
                if global.is_const {
                    // The group enables level 1, which excludes headers.
                    if !checks.const_variables || uses.decl.loc.file != 0 {
                        continue;
                    }
                    format!("unused variable `{name}` [-Wunused-const-variable]")
                } else if checks.variables {
                    format!("unused variable `{name}` [-Wunused-variable]")
                } else {
                    continue;
                }
            } else {
                continue;
            };
            warnings.push(Error::new(uses.decl.loc, warning));
        }
    }
}

/// The labels of a function: names in the source, unique names, locations.
#[derive(Default)]
pub(super) struct Labels<'a> {
    /// The last part says whether `unused` silences the warning.
    declarations: Vec<(&'a str, &'a str, Loc, bool)>,
    references: Vec<(&'a str, &'a str, Loc)>,
}

impl<'a> Labels<'a> {
    pub(super) fn declaration(
        &mut self,
        source: &'a str,
        resolved: &'a str,
        loc: Loc,
        unused: bool,
    ) {
        self.declarations.push((source, resolved, loc, unused));
    }

    pub(super) fn check(self, warn_unused: bool, warnings: &mut Vec<Error>) -> Result<(), Error> {
        let mut declared = HashSet::default();
        for &(source, resolved, loc, _) in &self.declarations {
            if !declared.insert(resolved) {
                return Err(Error::new(loc, format!("duplicate label `{source}`")));
            }
        }
        for &(source, resolved, loc) in &self.references {
            if !declared.contains(resolved) {
                return Err(Error::new(loc, format!("undefined label `{source}`")));
            }
        }
        if warn_unused {
            let referenced: HashSet<_> = self.references.iter().map(|r| r.1).collect();
            for (source, resolved, loc, unused) in self.declarations {
                if !unused && !referenced.contains(resolved) {
                    warnings.push(Error::new(
                        loc,
                        format!("unused label `{source}` [-Wunused-label]"),
                    ));
                }
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Typedefs {
    declarations: Vec<(usize, Loc)>,
    references: HashSet<usize>,
}

impl Typedefs {
    pub(super) fn declaration(&mut self, id: usize, loc: Loc) {
        self.declarations.push((id, loc));
    }

    pub(super) fn reference(&mut self, id: usize) {
        self.references.insert(id);
    }

    pub(super) fn emit(self, names: &[crate::types::TypedefDef<'_>], warnings: &mut Vec<Error>) {
        for (id, loc) in self.declarations {
            if !self.references.contains(&id) {
                warnings.push(Error::new(
                    loc,
                    format!(
                        "unused local typedef `{}` [-Wunused-local-typedefs]",
                        names[id].name
                    ),
                ));
            }
        }
    }
}

impl<'a> Parser<'a> {
    pub(super) fn unused_local_declaration(&mut self, id: LocalId, loc: Loc, attrs: &Attrs) {
        if let Some(objects) = self
            .fs
            .as_mut()
            .and_then(|state| state.unused_objects.as_mut())
        {
            objects.declaration(id, loc, attrs.unused);
        }
    }

    pub(crate) fn record_store_without_read(&mut self, dest: &Expr<'a>) {
        if let ExprKind::Local(id) = dest.kind
            && let Some(objects) = self
                .fs
                .as_mut()
                .and_then(|state| state.unused_objects.as_mut())
        {
            objects.write(id);
        }
    }

    /// Records a use of the label `name` and returns its unique name.
    pub(crate) fn reference_label(&mut self, name: &'a str, loc: Loc) -> &'a str {
        let resolved = self.resolve_label(name);
        if let Some(state) = &mut self.fs {
            state.labels.references.push((name, resolved, loc));
        }
        resolved
    }

    pub(crate) fn discarded_statement_items(&mut self, items: &[Stmt<'a>]) {
        if !(self.language.unused.values || self.language.unused.track_locals()) {
            return;
        }
        for mut item in items {
            if let Some((_, next)) = item.labeled() {
                item = next;
            }
            if let Stmt::Expr(expr) = item {
                self.discarded_value(expr);
            }
        }
    }

    /// An expression evaluated for its effects: reading an atomic object is one.
    pub(crate) fn discarded(&mut self, expr: Expr<'a>) -> Expr<'a> {
        let expr = self.read_atomic(expr);
        self.discarded_value(&expr);
        expr
    }

    pub(crate) fn read_atomic(&mut self, expr: Expr<'a>) -> Expr<'a> {
        match expr.ty {
            Ty::Atomic(_) => self.rvalue(expr),
            _ => expr,
        }
    }

    fn discarded_value(&mut self, expr: &Expr<'a>) {
        if !(self.language.unused.values || self.language.unused.track_locals()) {
            return;
        }
        self.discard_value(expr, self.language.unused.values);
    }

    fn discard_value(&mut self, expr: &Expr<'a>, diagnose: bool) {
        match expr.kind {
            ExprKind::IncDec { lhs, .. }
            | ExprKind::OpAssign { lhs, .. }
            | ExprKind::PtrOpAssign { lhs, .. } => self.record_store_without_read(lhs),
            // The parser checks the left operand when it consumes the comma.
            ExprKind::Comma(_, right) => self.discard_value(right, diagnose),
            ExprKind::Cond(_, left, right) => {
                self.discard_value(left, false);
                self.discard_value(right, false);
                self.warn_discarded_control_expression(expr, diagnose);
            }
            ExprKind::LogAnd(..) | ExprKind::LogOr(..) => {
                self.warn_discarded_control_expression(expr, diagnose);
            }
            ExprKind::Call(..)
            | ExprKind::Builtin(..)
            | ExprKind::StmtExpr { .. }
            | ExprKind::Assign(..)
            | ExprKind::VaStart(_)
            | ExprKind::VaArg(_) => {}
            _ if diagnose && expr.ty != Ty::Void && !expr.sugar.is_volatile(&self.typedefs) => {
                self.warnings.push(Error::new(
                    expr.loc,
                    "expression result unused [-Wunused-value]",
                ));
            }
            _ => {}
        }
    }

    fn warn_discarded_control_expression(&mut self, expr: &Expr<'a>, diagnose: bool) {
        if diagnose && expr.ty != Ty::Void && !self.may_have_side_effects(expr) {
            self.warnings.push(Error::new(
                expr.loc,
                "expression result unused [-Wunused-value]",
            ));
        }
    }

    // A conditional or short-circuit expression can intentionally guard a
    // side effect. Diagnose it as a whole, not each discarded arm.
    fn may_have_side_effects(&self, expr: &Expr<'a>) -> bool {
        if expr.sugar.is_volatile(&self.typedefs) || matches!(expr.ty, Ty::Atomic(_)) {
            return true;
        }
        match expr.kind {
            ExprKind::Assign(..)
            | ExprKind::IncDec { .. }
            | ExprKind::OpAssign { .. }
            | ExprKind::PtrOpAssign { .. }
            | ExprKind::StmtExpr { .. }
            | ExprKind::Call(..)
            | ExprKind::Builtin(..)
            | ExprKind::VaStart(_)
            | ExprKind::VaArg(_)
            | ExprKind::CompoundLit(..) => true,
            _ => expr
                .kind
                .visit_operands(|operand, _| {
                    (!self.may_have_side_effects(operand))
                        .then_some(())
                        .ok_or(())
                })
                .is_err(),
        }
    }
}
