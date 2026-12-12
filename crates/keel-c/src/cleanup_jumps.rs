//! Declaration lifetimes for jumps past cleanup locals and variably modified types.

use crate::Error;
use crate::ast::{Expr, ExprKind, ExprUse, FuncDef, LocalId, Stmt};
use crate::ast_visit::{Visitor, walk_expr, walk_stmt};
use keel_ir::fxhash::FxHashMap as HashMap;
use std::convert::Infallible;

#[derive(Clone, Default)]
struct Region {
    /// Mirrors IR lowering's exit actions, including stack restores.
    exits: Vec<LocalId>,
    /// VM scopes include typedefs and pointers, even without an exit action.
    vm: Vec<usize>,
    statement_expressions: Vec<usize>,
}

/// Lowering only needs the number of exit actions retained at each label.
/// Keep ordinary function definitions free of a per-label allocation.
#[derive(Debug, Default)]
pub(crate) struct CleanupJumps<'a>(Option<Box<HashMap<&'a str, usize>>>);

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
    labels: HashMap<&'a str, Region>,
    current: Region,
    next_vm: usize,
    edges: Vec<Edge<'a>>,
    /// The regions of the enclosing switch statements.
    switches: Vec<Region>,
    /// What is wrong with the first invalid jump to a `case` or `default`.
    invalid_case: Option<&'static str>,
}

impl<'a> CleanupJumps<'a> {
    pub(crate) fn analyze(def: &FuncDef<'a>) -> Result<Self, Error> {
        let mut scan = Scan {
            def,
            labels: HashMap::default(),
            current: Region::default(),
            next_vm: 0,
            edges: Vec::new(),
            switches: Vec::new(),
            invalid_case: None,
        };
        scan.statements(def.body).unwrap();
        if let Some(message) = scan.invalid_case {
            return Err(Error::new(def.loc, message));
        }
        for edge in &scan.edges {
            let Some(target) = scan.labels.get(edge.target) else {
                // Lowering reports labels in unevaluated operands.
                continue;
            };
            if !edge.source.vm.starts_with(&target.vm) {
                return Err(Error::new(
                    def.loc,
                    "goto enters the scope of a variably modified declaration",
                ));
            }
            if !edge.source.exits.starts_with(&target.exits) {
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
            // Only direct jumps (including literal &&label) emit exit actions.
            if !matches!(edge.kind, JumpKind::Direct)
                && (edge.source.vm != target.vm
                    || edge.source.exits != target.exits
                    || edge.source.statement_expressions != target.statement_expressions)
            {
                return Err(Error::new(
                    def.loc,
                    match edge.kind {
                        JumpKind::Computed => {
                            "computed goto across declaration or statement-expression regions is not supported"
                        }
                        JumpKind::Asm => {
                            "asm goto across declaration or statement-expression regions is not supported"
                        }
                        JumpKind::Direct => {
                            unreachable!("direct jumps passed indirect-edge validation")
                        }
                    },
                ));
            }
        }
        let mut depths = Self::default();
        for (label, region) in scan.labels {
            if !region.exits.is_empty() {
                depths
                    .0
                    .get_or_insert_default()
                    .insert(label, region.exits.len());
            }
        }
        Ok(depths)
    }

    pub(crate) fn depth(&self, label: &str) -> usize {
        self.0
            .as_ref()
            .and_then(|depths| depths.get(label))
            .copied()
            .unwrap_or(0)
    }
}

impl<'a> Scan<'a, '_> {
    fn enter_vm(&mut self) {
        self.current.vm.push(self.next_vm);
        self.next_vm += 1;
    }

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
            Stmt::VmTypedef => self.enter_vm(),
            Stmt::Init(id, ..) | Stmt::Declare(id) => {
                let local = &self.def.locals[*id];
                if self.def.has_vm && local.ty.variably_modified() {
                    self.enter_vm();
                }
                walk_stmt(self, stmt)?;
                if local.ty.runtime_sized() {
                    self.current.exits.push(*id);
                }
                if local.cleanup.is_some() {
                    self.current.exits.push(*id);
                }
            }
            Stmt::Label(label) => {
                self.labels.insert(label, self.current.clone());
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
                if !source.vm.starts_with(&self.current.vm) {
                    self.invalid_case =
                        Some("switch enters the scope of a variably modified declaration");
                } else if !source.exits.starts_with(&self.current.exits) {
                    self.invalid_case = Some("switch bypasses initialization of a cleanup local");
                } else if !source
                    .statement_expressions
                    .starts_with(&self.current.statement_expressions)
                {
                    self.invalid_case = Some("switch enters a statement expression");
                }
            }
            Stmt::Scoped(..) => {
                let depth = self.current.exits.len();
                let vm = self.current.vm.len();
                walk_stmt(self, stmt)?;
                self.current.exits.truncate(depth);
                self.current.vm.truncate(vm);
            }
            _ => return walk_stmt(self, stmt),
        }
        Ok(())
    }

    fn expression(&mut self, expr: &Expr<'a>, _: ExprUse) -> Result<(), Infallible> {
        let ExprKind::StmtExpr { scope, .. } = &expr.kind else {
            return walk_expr(self, expr);
        };
        let depth = self.current.exits.len();
        let vm = self.current.vm.len();
        self.current.statement_expressions.push(*scope);
        walk_expr(self, expr)?;
        self.current.exits.truncate(depth);
        self.current.vm.truncate(vm);
        self.current.statement_expressions.pop();
        Ok(())
    }
}
