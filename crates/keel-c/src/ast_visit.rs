//! Walk the typed C tree while analyses decide what each visited node means.
use crate::ast::{Expr, ExprKind, ExprUse, Init, Stmt};

pub(crate) trait Visitor<'a>: Sized {
    type Error;

    // Cleanup tracking needs a loop's body before its trailing expression.
    const LOOP_BODY_FIRST: bool = false;

    fn statement(&mut self, stmt: &Stmt<'a>) -> Result<(), Self::Error> {
        walk_stmt(self, stmt)
    }

    fn statements(&mut self, stmts: &[Stmt<'a>]) -> Result<(), Self::Error> {
        for stmt in stmts {
            self.statement(stmt)?;
        }
        Ok(())
    }

    fn expression(&mut self, expr: &Expr<'a>, _: ExprUse) -> Result<(), Self::Error> {
        walk_expr(self, expr)
    }

    fn expr(&mut self, expr: &Expr<'a>) -> Result<(), Self::Error> {
        self.expression(expr, ExprUse::Value)
    }

    fn initializer(&mut self, init: &Init<'a>) -> Result<(), Self::Error> {
        for expr in init.expressions() {
            self.expr(expr)?;
        }
        Ok(())
    }
}

pub(crate) fn walk_stmt<'a, V: Visitor<'a>>(v: &mut V, stmt: &Stmt<'a>) -> Result<(), V::Error> {
    match stmt {
        Stmt::Expr(expr) | Stmt::Return(Some(expr), _) => v.expr(expr),
        Stmt::GotoIndirect(expr) => v.expression(expr, ExprUse::IndirectGoto),
        Stmt::Init(_, init, _) => v.initializer(init),
        Stmt::Asm(asm) => {
            for (expr, _) in asm.outputs {
                v.expr(expr)?;
            }
            for expr in asm.inputs {
                v.expr(expr)?;
            }
            Ok(())
        }
        Stmt::Block(stmts) | Stmt::Scoped(_, stmts) => v.statements(stmts),
        Stmt::If(..) => {
            // Loop over an `else if` chain, which can be long.
            let mut next = stmt;
            while let Stmt::If(cond, yes, no) = next {
                v.expr(cond)?;
                v.statement(yes)?;
                let Some(no) = no else {
                    return Ok(());
                };
                next = no;
            }
            v.statement(next)
        }
        Stmt::While(cond, body) => {
            v.expr(cond)?;
            v.statement(body)
        }
        Stmt::Switch { cond, body, .. } => {
            v.expr(cond)?;
            v.statement(body)
        }
        Stmt::DoWhile(body, cond) => loop_tail(v, body, Some(cond)),
        Stmt::For {
            init,
            cond,
            step,
            body,
        } => {
            if let Some(init) = init {
                v.statement(init)?;
            }
            if let Some(cond) = cond {
                v.expr(cond)?;
            }
            loop_tail(v, body, *step)
        }
        Stmt::Declare(_)
        | Stmt::VmTypedef
        | Stmt::Case(..)
        | Stmt::Fallthrough
        | Stmt::Break(_)
        | Stmt::Continue(_)
        | Stmt::Return(None, _)
        | Stmt::Goto(..)
        | Stmt::Label(_) => Ok(()),
    }
}

fn loop_tail<'a, V: Visitor<'a>>(
    v: &mut V,
    body: &Stmt<'a>,
    trailing: Option<&Expr<'a>>,
) -> Result<(), V::Error> {
    if V::LOOP_BODY_FIRST {
        v.statement(body)?;
    }
    if let Some(expr) = trailing {
        v.expr(expr)?;
    }
    if !V::LOOP_BODY_FIRST {
        v.statement(body)?;
    }
    Ok(())
}

pub(crate) fn walk_expr<'a, V: Visitor<'a>>(v: &mut V, expr: &Expr<'a>) -> Result<(), V::Error> {
    match &expr.kind {
        ExprKind::CompoundLit(_, init) => v.initializer(init),
        ExprKind::StmtExpr { stmts, value, .. } => {
            v.statements(stmts)?;
            if let Some(value) = value {
                v.expr(value)?;
            }
            Ok(())
        }
        _ => expr
            .kind
            .visit_operands(|operand, use_| v.expression(operand, use_)),
    }
}
