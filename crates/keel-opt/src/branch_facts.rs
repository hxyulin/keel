//! Fold comparisons whose outcome the edges into a block already decide.
mod loop_tag;
pub(crate) use loop_tag::peel_loop_tag;
mod ranges;
mod thread;
use crate::relation::{self, ANY, EQ, Relation};
use keel_ir::dominators::{ControlFlowGraph, DominatorTree};
use keel_ir::fxhash::FxHashMap;
use keel_ir::{Block, Function, Inst, InstData, IntCC, Type, Value, ValueDef};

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

/// `value` as a comparison: itself, or that it is not zero.
fn truth(f: &Function, value: Value) -> (Pair, Relation) {
    comparison(f, value).unwrap_or((
        (Operand::of(f, value), Operand::Const(0)),
        relation::of(IntCC::Ne),
    ))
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

/// A switch with more cases than this gives its default edge no facts.
const MAX_CASES: usize = 8;

/// What held if control took one edge of `term`.
fn edge_facts(f: &Function, term: Inst, edge: usize, mut fact: impl FnMut(Pair, Relation)) {
    match f.inst_data(term) {
        InstData::Brif { cond, .. } => {
            let (pair, holds) = truth(f, *cond);
            fact(pair, if edge == 0 { holds } else { ANY & !holds });
        }
        InstData::Switch { arg, cases, .. } => {
            let value = Operand::of(f, *arg);
            let ty = f.value_type(f.resolve(*arg));
            let case = |&case: &i64| Operand::Const(canonical_case(ty, case));
            match edge.checked_sub(1) {
                Some(n) => fact((value, case(&cases[n])), EQ),
                None if cases.len() <= MAX_CASES => {
                    for n in cases.iter() {
                        fact((value, case(n)), ANY & !EQ);
                    }
                }
                None => {}
            }
        }
        _ => {}
    }
}

/// A case in the form an `iconst` of the switched type has.
fn canonical_case(ty: Type, case: i64) -> i64 {
    let shift = 64 - 8 * ty.bytes().unwrap_or(8).min(8);
    case << shift >> shift
}

/// The edge from `pred` to `block`, when there is only one.
fn only_edge(f: &Function, pred: Block, block: Block) -> Option<(Inst, usize)> {
    let term = *f.block_insts(pred).last()?;
    let mut edges = f.inst_data(term).branch_dests().iter().enumerate();
    let edge = edges.by_ref().find(|(_, dest)| dest.block == block)?.0;
    edges
        .all(|(_, dest)| dest.block != block)
        .then_some((term, edge))
}

/// The first fact of the edge from `pred` to `block`.
fn edge_fact(f: &Function, pred: Block, block: Block) -> Option<(Pair, Relation)> {
    let (term, edge) = only_edge(f, pred, block)?;
    let mut first = None;
    edge_facts(f, term, edge, |pair, relation| {
        first.get_or_insert((pair, relation));
    });
    first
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
    fn outcome(&self, f: &Function, cond: Value) -> Option<bool> {
        let (pair, holds) = truth(f, cond);
        let known = self.relation(pair);
        // No relation is left in code that cannot run.
        (known != 0 && (known & !holds == 0 || known & holds == 0)).then_some(known & holds != 0)
    }

    // A select can precede the branch that decides it. Forward only
    // the arm known on the particular edge or at the return.
    fn forward_selected_args(
        &mut self,
        f: &Function,
        term: Inst,
        edits: &mut Vec<(Inst, usize, usize, Value)>,
    ) {
        let mut forward = |edge, args: &[Value]| {
            let before = self.undo.len();
            for (index, &arg) in args.iter().enumerate() {
                let Some(def) = crate::ir_match::def(f, arg) else {
                    continue;
                };
                let InstData::Select {
                    args: [cond, yes, no],
                } = *f.inst_data(def)
                else {
                    continue;
                };
                // Only pay to record the edge when it carries a select.
                if self.undo.len() == before {
                    edge_facts(f, term, edge, |pair, holds| self.add(pair, holds));
                }
                if let Some(taken) = self.outcome(f, cond) {
                    edits.push((term, edge, index, if taken { yes } else { no }));
                }
            }
            self.restore(before);
        };
        match f.inst_data(term) {
            InstData::Jump { dest } => forward(0, &dest.args),
            InstData::Return { args } => forward(0, args),
            InstData::Brif { dests, .. } => {
                forward(0, &dests[0].args);
                forward(1, &dests[1].args);
            }
            _ => {}
        }
    }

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
            if let Some((term, edge)) = only_edge(f, *pred, block) {
                edge_facts(f, term, edge, |pair, relation| self.add(pair, relation));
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
            if let Some((term, index)) = only_edge(f, edge.0, edge.1) {
                edge_facts(f, term, index, |found, relation| {
                    let (found, relation) = ordered(found, relation);
                    if found == wanted {
                        known &= ordered(pair, relation).1;
                    }
                });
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
    let (term, edge) = only_edge(f, pred, block)?;
    Some(&f.inst_data(term).branch_dests()[edge].args)
}

pub fn run(f: &mut Function) -> bool {
    run_once(f, false)
}

/// How often to look for edges that earlier copies exposed.
const MAX_ROUNDS: usize = 2;

/// A register passed through a comment-only compiler barrier cannot
/// observe flags set on a predecessor edge. The barrier itself stays
/// pinned and is never part of a copied or bypassed check.
pub(crate) fn blocks_threading(data: &InstData) -> bool {
    use keel_ir::{AsmClobber, AsmOperand};
    let InstData::InlineAsm { asm, .. } = data else {
        return crate::gcm::observes_x86_flags(data);
    };
    let tied = matches!(
        asm.outputs.as_slice(),
        [(AsmOperand::Reg | AsmOperand::FloatReg, _)]
    ) && asm.inputs == [AsmOperand::Tied(0)]
        && asm
            .clobbers
            .iter()
            .all(|c| matches!(c, AsmClobber::Memory | AsmClobber::Flags));
    let comment = asm
        .template
        .trim()
        .strip_prefix("/*")
        .and_then(|s| s.strip_suffix("*/"));
    !(tied && comment.is_some_and(|s| !s.contains(['*', '\r', '\n'])))
}

/// Also sends edges past joins whose branch they decide.
pub(crate) fn run_threading(f: &mut Function) -> bool {
    // A join, what leads to it and what it chooses from take four blocks.
    let fixed = f.blocks().nth(3).is_none()
        || f.attrs.optnone
        || f.attrs.naked
        || f.attrs.interrupt
        || f.debug_loc.is_some()
        || !f.debug_vars.is_empty()
        || f.layout_insts().any(|(_, inst)| {
            let data = f.inst_data(inst);
            f.inst_loc(inst).is_some() || blocks_threading(data)
        });
    if fixed {
        return run_once(f, false);
    }
    let mut changed = false;
    for _ in 0..MAX_ROUNDS {
        if !run_once(f, true) {
            break;
        }
        crate::phi_simplify::run(f);
        changed = true;
    }
    changed
}

fn run_once(f: &mut Function, thread: bool) -> bool {
    let Some(entry) = f.entry_block() else {
        return false;
    };
    if !thread
        && !f.layout_insts().any(|(_, inst)| match *f.inst_data(inst) {
            InstData::Brif { cond, .. } | InstData::Select { args: [cond, ..] } => {
                comparison(f, cond).is_some()
            }
            _ => false,
        })
    {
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
    let mut forwarded = Vec::new();
    let mut joins = thread::Joins::new();
    let mut threads = Vec::new();
    while let Some((block, leaving)) = stack.pop() {
        if let Some(len) = leaving {
            facts.restore(len);
            continue;
        }
        stack.push((block, Some(facts.undo.len())));
        if block != entry {
            facts.enter(f, block);
        }
        if let Some(&term) = f.block_insts(block).last() {
            facts.forward_selected_args(f, term, &mut forwarded);
        }
        for &i in f.block_insts(block) {
            let (InstData::Brif { cond, .. } | InstData::Select { args: [cond, ..] }) =
                f.inst_data(i)
            else {
                continue;
            };
            if let Some(taken) = facts.outcome(f, *cond) {
                folds.push((i, taken));
            }
        }
        if thread {
            thread::collect(f, &facts, &mut joins, block, &mut threads);
        }
        for &child in children[block].iter().rev() {
            stack.push((child, None));
        }
    }
    if !threads.is_empty() {
        let loops = analysis.loops(f);
        threads.retain(|t| t.worthwhile(f, &analysis.cfg, loops));
    }
    for &(term, edge, index, value) in &forwarded {
        match f.inst_data_mut(term) {
            InstData::Return { args } => args[index] = value,
            branch => branch.branch_dests_mut()[edge].args[index] = value,
        }
    }
    let threaded = thread::run(f, &analysis.cfg, threads);
    if folds.is_empty() && forwarded.is_empty() && !threaded {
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
