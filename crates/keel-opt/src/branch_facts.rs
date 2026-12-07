//! Fold comparisons whose outcome the edges into a block already decide.
mod ranges;
use crate::relation::{self, ANY, EQ, Relation};
use keel_ir::dominators::{ControlFlowGraph, DominatorTree};
use keel_ir::fxhash::FxHashMap;
use keel_ir::{Block, Function, InstData, IntCC, Value, ValueDef};

/// Join blocks with more incoming edges than this gain no facts.
const MAX_JOIN_EDGES: usize = 8;
/// How many single-predecessor blocks to look through before a join.
const MAX_EDGE_WALK: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Operand {
    Value(Value),
    /// Constants compare by value: code motion repeats them in several blocks.
    Const(i64),
}
impl Operand {
    fn of(f: &Function, value: Value) -> Self {
        let value = f.resolve(value);
        crate::ir_match::int_const(f, value).map_or(Self::Value(value), Self::Const)
    }
}

/// A pair in a fixed order, so `a < b` and `b > a` share one entry.
type Pair = (Operand, Operand);
fn ordered((a, b): Pair, relation: Relation) -> (Pair, Relation) {
    if a <= b {
        return ((a, b), relation);
    }
    ((b, a), relation::mirrored(relation))
}

/// What the operands alone say. Constants are sign-extended, which keeps both
/// their signed and unsigned order.
fn intrinsic(pair: Pair) -> Relation {
    match pair {
        (a, b) if a == b => EQ,
        (Operand::Const(a), Operand::Const(b)) => relation::of_constants(a, b),
        (Operand::Const(0), _) | (_, Operand::Const(-1)) => ANY & !relation::of(IntCC::Ugt),
        (_, Operand::Const(0)) | (Operand::Const(-1), _) => ANY & !relation::of(IntCC::Ult),
        _ => ANY,
    }
}

fn comparison(f: &Function, value: Value) -> Option<(Pair, Relation)> {
    let ValueDef::Result(i, 0) = f.value_def(f.resolve(value)) else {
        return None;
    };
    let InstData::Icmp { cond, args } = *f.inst_data(i) else {
        return None;
    };
    let pair = (Operand::of(f, args[0]), Operand::of(f, args[1]));
    Some((pair, relation::of(cond)))
}

/// The comparison that held if control went from `pred` to `block`.
fn edge_fact(f: &Function, pred: Block, block: Block) -> Option<(Pair, Relation)> {
    let InstData::Brif { cond, dests } = f.inst_data(*f.block_insts(pred).last()?) else {
        return None;
    };
    if dests[0].block == dests[1].block {
        return None;
    }
    let (pair, holds) = comparison(f, *cond)?;
    let relation = if dests[0].block == block {
        holds
    } else {
        ANY & !holds
    };
    Some((pair, relation))
}

fn key(f: &Function, value: Value) -> Option<InstData> {
    let ValueDef::Result(i, 0) = f.value_def(f.resolve(value)) else {
        return None;
    };
    matches!(f.inst_data(i), InstData::Icmp { .. })
        .then(|| crate::gvn::canonical(f, f.inst_data(i), None).into_owned())
}
fn inverse(data: &InstData) -> InstData {
    let InstData::Icmp { cond, args } = *data else {
        unreachable!("comparison key")
    };
    InstData::Icmp {
        cond: cond.inverted(),
        args,
    }
}

struct Facts<'a> {
    cfg: &'a ControlFlowGraph,
    dom: &'a DominatorTree,
    known: FxHashMap<Pair, Relation>,
    /// Entries to restore when leaving a dominator subtree.
    undo: Vec<(Pair, Option<Relation>)>,
}

impl Facts<'_> {
    fn relation(&self, pair: Pair) -> Relation {
        let key = ordered(pair, ANY).0;
        let known = self.known.get(&key).copied().unwrap_or(ANY);
        intrinsic(pair) & ordered(pair, known).1
    }

    fn add(&mut self, pair: Pair, relation: Relation) {
        let (pair, relation) = ordered(pair, relation);
        let previous = self.known.get(&pair).copied();
        self.known.insert(pair, previous.unwrap_or(ANY) & relation);
        self.undo.push((pair, previous));
    }

    fn restore(&mut self, len: usize) {
        for (pair, previous) in self.undo.drain(len..).rev() {
            match previous {
                Some(relation) => self.known.insert(pair, relation),
                None => self.known.remove(&pair),
            };
        }
    }

    /// Facts that hold on every edge into `block`.
    fn enter(&mut self, f: &Function, block: Block) {
        let preds = self.cfg.preds(block);
        if let [pred] = preds {
            if let Some((pair, relation)) = edge_fact(f, *pred, block) {
                self.add(pair, relation);
            }
            return;
        }
        if preds.len() > MAX_JOIN_EDGES {
            return;
        }
        // A rotated loop tests `i < n` before its first iteration and after
        // each one, on different values that all become the same parameter.
        let Some((pred, (pair, _))) = preds
            .iter()
            .find_map(|&pred| Some((pred, edge_fact(f, pred, block)?)))
        else {
            return;
        };
        let Some(args) = edge_args(f, pred, block) else {
            return;
        };
        let names = |operand: Operand| {
            let params = f.block_params(block).iter().zip(args);
            let passed = params
                .filter(move |&(_, &arg)| Operand::of(f, arg) == operand)
                .map(|(&param, _)| Operand::Value(param));
            let own = match operand {
                Operand::Const(_) => Some(operand),
                Operand::Value(v) => self.outlives(f, v, block).then_some(operand),
            };
            passed.chain(own).collect::<Vec<_>>()
        };
        let (left, right) = (names(pair.0), names(pair.1));
        for &a in &left {
            for &b in &right {
                let holds = preds.iter().try_fold(0, |all, &pred| {
                    let args = edge_args(f, pred, block)?;
                    let substitute = |operand| match operand {
                        Operand::Value(v) => f
                            .block_params(block)
                            .iter()
                            .position(|&param| param == v)
                            .map_or(operand, |i| Operand::of(f, args[i])),
                        Operand::Const(_) => operand,
                    };
                    let on_edge = self.on_edge(f, pred, block, (substitute(a), substitute(b)));
                    (on_edge != ANY).then_some(all | on_edge)
                });
                if let Some(relation) = holds
                    && relation != ANY
                {
                    self.add((a, b), relation);
                }
            }
        }
    }

    /// Whether `value` is the same at the end of every predecessor of `block`
    /// and at its start.
    fn outlives(&self, f: &Function, value: Value, block: Block) -> bool {
        let home = match f.value_def(value) {
            ValueDef::Param(home, _) => home,
            ValueDef::Result(i, _) => f.inst_block(i),
            _ => return false,
        };
        home != block && self.dom.dominates(home, block)
    }

    /// What is known about `pair` when control moves from `pred` to `block`.
    fn on_edge(&self, f: &Function, pred: Block, block: Block, pair: Pair) -> Relation {
        let wanted = ordered(pair, ANY).0;
        let mut known = self.relation(pair);
        let mut edge = (pred, block);
        for _ in 0..MAX_EDGE_WALK {
            if let Some((found, relation)) = edge_fact(f, edge.0, edge.1) {
                let (found, relation) = ordered(found, relation);
                if found == wanted {
                    known &= ordered(pair, relation).1;
                }
            }
            let &[above] = self.cfg.preds(edge.0) else {
                break;
            };
            edge = (above, edge.0);
        }
        known
    }
}

/// The arguments of the only edge from `pred` to `block`.
fn edge_args(f: &Function, pred: Block, block: Block) -> Option<&[Value]> {
    let term = *f.block_insts(pred).last()?;
    let mut dests = f
        .inst_data(term)
        .branch_dests()
        .iter()
        .filter(|d| d.block == block);
    let dest = dests.next()?;
    dests.next().is_none().then_some(&*dest.args)
}

pub fn run(f: &mut Function) -> bool {
    let Some(entry) = f.entry_block() else {
        return false;
    };
    if !f.layout_insts().any(|(_, inst)| match *f.inst_data(inst) {
        InstData::Brif { cond, .. } | InstData::Select { args: [cond, ..] } => {
            comparison(f, cond).is_some()
        }
        _ => false,
    }) {
        return false;
    }
    let analysis = crate::analysis::get(f);
    let children = analysis.dom.children();
    let mut facts = Facts {
        cfg: &analysis.cfg,
        dom: &analysis.dom,
        known: FxHashMap::default(),
        undo: Vec::new(),
    };
    let mut stack = vec![(entry, None)];
    let mut folds = Vec::new();
    while let Some((block, leaving)) = stack.pop() {
        if let Some(len) = leaving {
            facts.restore(len);
            continue;
        }
        stack.push((block, Some(facts.undo.len())));
        if block != entry {
            facts.enter(f, block);
        }
        for &i in f.block_insts(block) {
            let (InstData::Brif { cond, .. } | InstData::Select { args: [cond, ..] }) =
                f.inst_data(i)
            else {
                continue;
            };
            if let Some((pair, holds)) = comparison(f, *cond) {
                let known = facts.relation(pair);
                // No relation is left in code that cannot run.
                if known != 0 && (known & !holds == 0 || known & holds == 0) {
                    folds.push((i, known & holds != 0));
                }
            }
        }
        for &child in children[block].iter().rev() {
            stack.push((child, None));
        }
    }
    if folds.is_empty() {
        return false;
    }
    for (i, taken) in folds {
        match f.inst_data(i) {
            InstData::Brif { dests, .. } => {
                let dest = dests[usize::from(!taken)].clone();
                f.replace_inst(i, InstData::Jump { dest });
            }
            &InstData::Select { args: [_, a, b] } => {
                f.replace_all_uses(f.first_result(i), if taken { a } else { b });
                f.remove_inst(i);
            }
            _ => unreachable!("only branches and selections are folded"),
        }
    }
    crate::simplify_cfg::run(f);
    crate::dce::run(f);
    true
}

/// Explicit range propagation leaves the default exact-comparison pass intact.
pub fn run_ranges(f: &mut Function) -> bool {
    let changed = run(f);
    ranges::run(f) || changed
}

/// Apply scoped bounds only to checked arithmetic in the default pipelines.
pub(crate) fn run_checked_ranges(f: &mut Function, known: Vec<(u128, u128)>) -> bool {
    ranges::run_checked(f, known)
}

/// Scoped unsigned bounds without changing the function or enabling range folds.
pub(crate) fn unsigned_at(
    f: &Function,
    at: keel_ir::Block,
    value: keel_ir::Value,
) -> Option<(u64, u64)> {
    ranges::unsigned_at(f, at, value)
}
