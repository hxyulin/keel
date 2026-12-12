//! Check label uses as parsed, including jumps in operands omitted from the AST.

use super::{Error, HashMap, HashSet, Loc, Parser, R, Stmt};
use crate::ast_visit::{Visitor, walk_stmt};

#[derive(Clone, Copy)]
pub(super) enum Barrier {
    Vm,
    Vla,
    Cleanup,
    StatementExpr,
}

/// Regions are numbered in opening order, starting at one. Descendants
/// occupy a contiguous interval ending at `last`. Zero is the function root.
struct Region {
    parent: usize,
    scope: Option<usize>,
    last: usize,
    exits: usize,
    barrier: Barrier,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum LabelUse {
    Address,
    Goto,
    AsmGoto,
}

#[derive(Default)]
pub(super) struct Labels<'a> {
    declarations: Vec<(&'a str, &'a str, Loc, bool, usize)>,
    references: Vec<(&'a str, &'a str, Loc, LabelUse, usize)>,
    regions: Vec<Region>,
    pub(super) current: usize,
    /// Highest region named by a pending jump or label.
    retained: usize,
    computed: Option<(usize, Loc)>,
}

/// Only functions with labels inside active exit actions need a map in IR generation.
#[derive(Debug, Default)]
pub(crate) struct LabelDepths<'a>(Option<Box<HashMap<&'a str, usize>>>);

impl LabelDepths<'_> {
    pub(crate) fn depth(&self, label: &str) -> usize {
        self.0
            .as_ref()
            .and_then(|m| m.get(label))
            .copied()
            .unwrap_or(0)
    }
}

impl<'a> Labels<'a> {
    fn exits(&self, region: usize) -> usize {
        if region == 0 {
            0
        } else {
            self.regions[region - 1].exits
        }
    }

    pub(super) fn enter(&mut self, scope: Option<usize>, barrier: Barrier) {
        let exits = self.exits(self.current)
            + usize::from(matches!(barrier, Barrier::Vla | Barrier::Cleanup));
        self.regions.push(Region {
            parent: self.current,
            scope,
            last: usize::MAX,
            exits,
            barrier,
        });
        self.current = self.regions.len();
    }

    pub(super) fn leave(&mut self, scope: usize) {
        while self.current != 0 {
            let region = &mut self.regions[self.current - 1];
            if region.scope != Some(scope) {
                break;
            }
            // Reuse the slot when no pending edge can name this subtree.
            // A retained interval must exclude any subsequently reused IDs.
            let parent = region.parent;
            if self.current > self.retained {
                self.regions.pop();
            } else {
                region.last = self.retained;
            }
            self.current = parent;
        }
    }

    pub(super) fn declaration(&mut self, name: &'a str, resolved: &'a str, loc: Loc, unused: bool) {
        self.retained = self.retained.max(self.current);
        self.declarations
            .push((name, resolved, loc, unused, self.current));
    }

    pub(super) fn reference(&mut self, name: &'a str, resolved: &'a str, loc: Loc, kind: LabelUse) {
        self.retained = self.retained.max(self.current);
        self.references
            .push((name, resolved, loc, kind, self.current));
    }

    // All dynamic gotos share one dispatch block and every address-taken label.
    // Checking a common source region avoids a cross product of edges and labels.
    pub(super) fn computed(&mut self, loc: Loc) -> R<()> {
        if self
            .computed
            .is_some_and(|(source, _)| source != self.current)
        {
            return Err(Error::new(
                loc,
                "computed goto across declaration or statement-expression regions is not supported",
            ));
        }
        self.retained = self.retained.max(self.current);
        self.computed = Some((self.current, loc));
        Ok(())
    }

    pub(super) fn case(&self, source: usize, loc: Loc) -> R<()> {
        if self.current != source {
            let message = match self.regions[self.current - 1].barrier {
                Barrier::Vm | Barrier::Vla => {
                    "switch enters the scope of a variably modified declaration"
                }
                Barrier::Cleanup => "switch bypasses initialization of a cleanup local",
                Barrier::StatementExpr => "switch enters a statement expression",
            };
            return Err(Error::new(loc, message));
        }
        Ok(())
    }

    pub(super) fn check(
        self,
        body: &[Stmt<'a>],
        warn_unused: bool,
        warnings: &mut Vec<Error>,
    ) -> R<LabelDepths<'a>> {
        let mut declared = HashMap::default();
        for &(name, resolved, loc, _, region) in &self.declarations {
            if declared.insert(resolved, region).is_some() {
                return Err(Error::new(loc, format!("duplicate label `{name}`")));
            }
        }
        for &(name, resolved, loc, kind, source) in &self.references {
            let Some(&target) = declared.get(resolved) else {
                return Err(Error::new(loc, format!("undefined label `{name}`")));
            };
            let (source, loc) = if kind == LabelUse::Address {
                let Some(edge) = self.computed else { continue };
                edge
            } else {
                (source, loc)
            };
            if source == target {
                continue;
            }
            if target != 0 && !(target..=self.regions[target - 1].last).contains(&source) {
                let message = match self.regions[target - 1].barrier {
                    Barrier::Vm | Barrier::Vla => {
                        "goto enters the scope of a variably modified declaration"
                    }
                    Barrier::Cleanup => "goto bypasses initialization of a cleanup local",
                    Barrier::StatementExpr if !retained(body, resolved) => {
                        "goto enters an unevaluated operand"
                    }
                    Barrier::StatementExpr => "goto enters a statement expression",
                };
                return Err(Error::new(loc, message));
            }
            // Only direct jumps, including literal &&label, emit exit actions.
            match kind {
                LabelUse::Goto => {}
                LabelUse::Address => {
                    return Err(Error::new(
                        loc,
                        "computed goto across declaration or statement-expression regions is not supported",
                    ));
                }
                LabelUse::AsmGoto => {
                    return Err(Error::new(
                        loc,
                        "asm goto across declaration or statement-expression regions is not supported",
                    ));
                }
            }
        }
        if warn_unused {
            let referenced: HashSet<_> = self.references.iter().map(|r| r.1).collect();
            for &(name, resolved, loc, unused, _) in &self.declarations {
                if !unused && !referenced.contains(resolved) {
                    warnings.push(Error::new(
                        loc,
                        format!("unused label `{name}` [-Wunused-label]"),
                    ));
                }
            }
        }
        if self.regions.is_empty() {
            return Ok(LabelDepths::default());
        }
        declared.retain(|_, region| {
            *region = self.exits(*region);
            *region != 0
        });
        Ok(LabelDepths(
            (!declared.is_empty()).then(|| Box::new(declared)),
        ))
    }
}

impl<'a> Parser<'a> {
    /// Records a label use and returns its unique name.
    pub(crate) fn reference_label(&mut self, name: &'a str, loc: Loc, kind: LabelUse) -> &'a str {
        let resolved = self.resolve_label(name);
        if let Some(state) = &mut self.fs {
            state.labels.reference(name, resolved, loc, kind);
        }
        resolved
    }
}

/// Only an invalid entry into a statement expression needs this diagnostic distinction.
fn retained(body: &[Stmt<'_>], name: &str) -> bool {
    struct Find<'a>(&'a str);
    impl<'a> Visitor<'a> for Find<'_> {
        type Error = ();
        fn statement(&mut self, stmt: &Stmt<'a>) -> Result<(), ()> {
            if matches!(stmt, Stmt::Label(label) if *label == self.0) {
                return Err(());
            }
            walk_stmt(self, stmt)
        }
    }
    Find(name).statements(body).is_err()
}
