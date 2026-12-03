//! Declaration-lifetime regions for cleanup-aware C jumps.

use crate::Error;
use crate::ast::{Expr, ExprKind, ExprUse, FuncDef, LocalId, Stmt};
use crate::ast_visit::{Visitor, walk_expr, walk_stmt};
use keel_ir::fxhash::FxHashMap as HashMap;
use std::convert::Infallible;

#[derive(Clone, Default)]
struct Region {
    cleanups: Vec<LocalId>,
    statement_expressions: Vec<usize>,
}

/// Labels carry declaration regions, not just enclosing compound scopes.
#[derive(Default)]
pub(crate) struct CleanupJumps<'a> {
    labels: HashMap<&'a str, Region>,
}

#[derive(Clone, Copy)]
enum JumpKind {
    Direct,
    Computed,
    Asm,
}

struct Edge<'a> {
    source: Region,
    target: &'a str,
    kind: JumpKind,
}

struct Scan<'a, 'f> {
    def: &'f FuncDef<'a>,
    jumps: CleanupJumps<'a>,
    current: Region,
    edges: Vec<Edge<'a>>,
    /// The regions of the enclosing switch statements.
    switches: Vec<Region>,
    /// What is wrong with the first invalid jump to a `case` or `default`.
    invalid_case: Option<&'static str>,
}

impl<'a> CleanupJumps<'a> {
    pub(crate) fn analyze(def: &FuncDef<'a>) -> Result<Self, Error> {
        if !def.locals.iter().any(|local| local.cleanup.is_some()) {
            return Ok(Self::default());
        }
        let mut scan = Scan {
            def,
            jumps: Self::default(),
            current: Region::default(),
            edges: Vec::new(),
            switches: Vec::new(),
            invalid_case: None,
        };
        scan.statements(def.body).unwrap();
        if let Some(message) = scan.invalid_case {
            return Err(Error::new(def.loc, message));
        }
        if def.has_vm && !scan.edges.is_empty() {
            return Err(Error::new(
                def.loc,
                "goto in a function containing variably modified types (VLAs) is not supported yet",
            ));
        }
        for edge in &scan.edges {
            let Some(target) = scan.jumps.labels.get(edge.target) else {
                // Lowering reports labels in unevaluated operands.
                continue;
            };
            if !edge.source.cleanups.starts_with(&target.cleanups) {
                return Err(Error::new(
                    def.loc,
                    "goto bypasses initialization of a cleanup local",
                ));
            }
            if !edge
                .source
                .statement_expressions
                .starts_with(&target.statement_expressions)
            {
                return Err(Error::new(def.loc, "goto enters a statement expression"));
            }
            // Clang rejects dynamic indirect and asm edges that bypass either
            // initialization or teardown. A literal &&label is a direct edge.
            if !matches!(edge.kind, JumpKind::Direct)
                && (edge.source.cleanups != target.cleanups
                    || edge.source.statement_expressions != target.statement_expressions)
            {
                return Err(Error::new(
                    def.loc,
                    match edge.kind {
                        JumpKind::Computed => {
                            "computed goto across cleanup or statement-expression regions is not supported"
                        }
                        JumpKind::Asm => {
                            "asm goto across cleanup or statement-expression regions is not supported"
                        }
                        JumpKind::Direct => {
                            unreachable!("direct jumps passed indirect-edge validation")
                        }
                    },
                ));
            }
        }
        Ok(scan.jumps)
    }

    pub(crate) fn depth(&self, label: &str) -> usize {
        self.labels
            .get(label)
            .map_or(0, |region| region.cleanups.len())
    }
}

impl<'a> Scan<'a, '_> {
    fn edge(&mut self, target: &'a str, kind: JumpKind) {
        self.edges.push(Edge {
            source: self.current.clone(),
            target,
            kind,
        });
    }
}

impl<'a> Visitor<'a> for Scan<'a, '_> {
    type Error = Infallible;
    const LOOP_BODY_FIRST: bool = true;

    fn statement(&mut self, stmt: &Stmt<'a>) -> Result<(), Infallible> {
        match stmt {
            Stmt::Init(id, ..) | Stmt::Declare(id) => {
                walk_stmt(self, stmt)?;
                if self.def.locals[*id].cleanup.is_some() {
                    self.current.cleanups.push(*id);
                }
            }
            Stmt::Label(label) => {
                self.jumps.labels.insert(label, self.current.clone());
            }
            Stmt::Goto(label, _) => self.edge(label, JumpKind::Direct),
            Stmt::GotoIndirect(expr) => {
                walk_stmt(self, stmt)?;
                if let ExprKind::LabelAddr(label) = expr.kind {
                    self.edge(self.def.label_addrs[label - 1], JumpKind::Direct);
                } else {
                    for label in &self.def.label_addrs {
                        self.edge(label, JumpKind::Computed);
                    }
                }
            }
            Stmt::Asm(asm) => {
                walk_stmt(self, stmt)?;
                for label in asm.goto_labels {
                    self.edge(label, JumpKind::Asm);
                }
            }
            Stmt::Switch { .. } => {
                self.switches.push(self.current.clone());
                walk_stmt(self, stmt)?;
                self.switches.pop();
            }
            Stmt::Case(..) => {
                let source = self.switches.last().unwrap();
                if !source.cleanups.starts_with(&self.current.cleanups) {
                    self.invalid_case = Some("switch bypasses initialization of a cleanup local");
                } else if !source
                    .statement_expressions
                    .starts_with(&self.current.statement_expressions)
                {
                    self.invalid_case = Some("switch enters a statement expression");
                }
            }
            Stmt::Scoped(..) => {
                let depth = self.current.cleanups.len();
                walk_stmt(self, stmt)?;
                self.current.cleanups.truncate(depth);
            }
            _ => return walk_stmt(self, stmt),
        }
        Ok(())
    }

    fn expression(&mut self, expr: &Expr<'a>, _: ExprUse) -> Result<(), Infallible> {
        let ExprKind::StmtExpr { scope, .. } = &expr.kind else {
            return walk_expr(self, expr);
        };
        let depth = self.current.cleanups.len();
        self.current.statement_expressions.push(*scope);
        walk_expr(self, expr)?;
        self.current.cleanups.truncate(depth);
        self.current.statement_expressions.pop();
        Ok(())
    }
}
