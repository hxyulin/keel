//! Send an edge past a join whose branch it already decides.
//!
//! The edge may decide the branch by a constant it passes, by the condition
//! that led to it or by one that dominates it. It then runs its own copy of
//! the join's instructions and goes straight to the successor. Every path
//! still runs the same instructions in the same order, except the branch.
//!
//! Values of the join that later code reads get parameters in the blocks
//! where paths through the join and through a copy meet again.

use super::{EQ, Facts, Operand, edge_facts, ordered, truth};
use crate::const_fold::{constant_ref, fold};
use crate::ir_edit::substitute_inputs;
use crate::relation::Relation;
use keel_ir::dominators::ControlFlowGraph;
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::loops::LoopInfo;
use keel_ir::{
    Block, BlockCall, ConvertOp, EntityRef, Function, InsertPoint, Inst, InstData, Value, ValueDef,
};

/// How many instructions a copy may repeat, besides constants and addresses.
const MAX_COPIED: usize = 4;
/// How many of a join's edges to consider.
const MAX_EDGES: usize = 16;
/// Work for one run: copied instructions and blocks visited to place
/// parameters, for each value.
const MAX_WORK: usize = 1 << 16;

/// An edge, by its branch and index, and the successor that `join` chooses
/// for it.
pub(super) struct Thread {
    source: Inst,
    edge: usize,
    join: Block,
    // None retains an intervening guard on a peeled loop entry.
    arm: Option<usize>,
}

impl Thread {
    /// Whether the edge runs as often as the join's other edges. A loop that
    /// leaves through the join passes it values. Another path to the blocks
    /// after the join gives those values a second home there, and the loop can
    /// pay for the moves in every iteration.
    pub(super) fn worthwhile(
        &self,
        f: &Function,
        cfg: &ControlFlowGraph,
        loops: &LoopInfo,
    ) -> bool {
        let depth = loops.depth(f.inst_block(self.source));
        cfg.preds(self.join)
            .iter()
            .all(|&p| loops.depth(p) <= depth)
    }
}

/// Blocks that a copy may stand in for, found on first use.
pub(super) struct Joins(FxHashMap<Block, bool>);

impl Joins {
    pub(super) fn new() -> Self {
        Self(FxHashMap::default())
    }

    fn accepts(&mut self, f: &Function, facts: &Facts<'_>, block: Block) -> bool {
        *self.0.entry(block).or_insert_with(|| {
            let Some((&term, body)) = f.block_insts(block).split_last() else {
                return false;
            };
            let preds = facts.cfg.preds(block);
            let copied = body.iter().filter(|&&i| !free(f.inst_data(i))).count();
            matches!(
                f.inst_data(term),
                InstData::Brif { .. } | InstData::Switch { .. }
            ) && (2..=MAX_EDGES).contains(&preds.len())
                && copied <= MAX_COPIED
                && body.iter().all(|&i| copyable(f.inst_data(i)))
                && f.entry_block() != Some(block)
                // A copy of a loop's header would open a second way in.
                && !preds.iter().any(|&p| facts.dom.dominates(block, p))
        })
    }
}

fn free(data: &InstData) -> bool {
    matches!(
        data,
        InstData::Iconst { .. }
            | InstData::Fconst { .. }
            | InstData::StackAddr { .. }
            | InstData::SymbolAddr { .. }
    )
}

fn copyable(data: &InstData) -> bool {
    free(data)
        || match data {
            InstData::Binary { .. }
            | InstData::Unary { .. }
            | InstData::Convert { .. }
            | InstData::Icmp { .. }
            | InstData::Fcmp { .. }
            | InstData::Select { .. } => true,
            InstData::Load { flags, .. } | InstData::Store { flags, .. } => !flags.volatile,
            _ => false,
        }
}

/// Collects the edges out of `block` that decide their destination's branch.
/// `facts` holds what is known in `block`.
pub(super) fn collect(
    f: &Function,
    facts: &Facts<'_>,
    joins: &mut Joins,
    block: Block,
    threads: &mut Vec<Thread>,
) {
    let Some(&source) = f.block_insts(block).last() else {
        return;
    };
    let data = f.inst_data(source);
    if !matches!(
        data,
        InstData::Jump { .. } | InstData::Brif { .. } | InstData::Switch { .. }
    ) {
        return;
    }
    for (edge, dest) in data.branch_dests().iter().enumerate() {
        if !joins.accepts(f, facts, dest.block) {
            continue;
        }
        let Some(arm) = decide(f, facts, source, edge, dest) else {
            continue;
        };
        let &term = f.block_insts(dest.block).last().expect("a branch");
        let target = f.inst_data(term).branch_dests()[arm].block;
        // Keep the latch of a loop.
        if !facts.dom.dominates(target, dest.block) {
            threads.push(Thread {
                source,
                edge,
                join: dest.block,
                arm: Some(arm),
            });
        }
    }
}

/// Which successor `dest.block` chooses when control comes by this edge.
fn decide(
    f: &Function,
    facts: &Facts<'_>,
    source: Inst,
    edge: usize,
    dest: &BlockCall,
) -> Option<usize> {
    let (&term, body) = f.block_insts(dest.block).split_last()?;
    let params = f.block_params(dest.block);
    let passed = |v: Value| {
        let v = f.resolve(v);
        params
            .iter()
            .position(|&p| p == v)
            .map_or(v, |n| f.resolve(dest.args[n]))
    };
    // What the join computes from constants alone. Without a constant from the
    // edge, an earlier pass has folded it.
    let mut literals: Vec<(Value, InstData)> = Vec::new();
    let constant = dest.args.iter().any(|&v| constant_ref(f, v).is_some());
    for &i in body.iter().filter(|_| constant) {
        let lookup = |v| {
            let v = passed(v);
            let computed = literals.iter().find(|(of, _)| *of == v);
            computed
                .map(|(_, literal)| literal)
                .or_else(|| constant_ref(f, v))
        };
        // A result tag can select a null error pointer even when the
        // payload on the other arm is unknown. Keep the pointer cast
        // until a matching ptrtoint exposes its integer bits.
        let value = match *f.inst_data(i) {
            InstData::Select {
                args: [cond, yes, no],
            } => {
                let Some(InstData::Iconst { imm, .. }) = lookup(cond) else {
                    continue;
                };
                let arm = if *imm == 0 { no } else { yes };
                lookup(arm)
                    .or_else(|| {
                        let def = crate::ir_match::def(f, passed(arm))?;
                        let cast = f.inst_data(def);
                        matches!(
                            cast,
                            InstData::Convert {
                                op: ConvertOp::IntToPtr,
                                ..
                            }
                        )
                        .then_some(cast)
                    })
                    .cloned()
            }
            InstData::Convert {
                op: ConvertOp::PtrToInt,
                arg,
                ..
            } => {
                let Some(InstData::Convert {
                    op: ConvertOp::IntToPtr,
                    arg,
                    ..
                }) = lookup(arg)
                else {
                    continue;
                };
                lookup(*arg).cloned()
            }
            ref data => fold(data, lookup),
        };
        if let Some(value) = value {
            literals.push((f.first_result(i), value));
        }
    }
    let on_edge = |operand: Operand| match operand {
        Operand::Value(v) => {
            let v = passed(v);
            match literals.iter().find(|(of, _)| *of == v) {
                Some((_, InstData::Iconst { imm, .. })) => Operand::Const(*imm),
                _ => Operand::of(f, v),
            }
        }
        Operand::Const(_) => operand,
    };
    let known = |pair: (Operand, Operand)| -> Relation {
        let wanted = ordered(pair, 0).0;
        let mut known = facts.relation(pair);
        edge_facts(f, source, edge, |found, relation| {
            let (found, relation) = ordered(found, relation);
            if found == wanted {
                known &= ordered(pair, relation).1;
            }
        });
        known
    };
    let holds = |value: Value| {
        // The condition may be a comparison that the edge passes.
        let value = match on_edge(Operand::of(f, value)) {
            Operand::Const(imm) => return Some(imm != 0),
            Operand::Value(v) => v,
        };
        let ((a, b), holds) = truth(f, value);
        let known = known((on_edge(a), on_edge(b)));
        // No relation is left in code that cannot run.
        (known != 0 && (known & !holds == 0 || known & holds == 0)).then_some(known & holds != 0)
    };
    match f.inst_data(term) {
        InstData::Brif { cond, .. } => Some(usize::from(!holds(*cond)?)),
        InstData::Switch { arg, cases, .. } => {
            let value = on_edge(Operand::of(f, *arg));
            let ty = f.value_type(f.resolve(*arg));
            let mut missed = 0;
            for (n, &case) in cases.iter().enumerate() {
                let known = known((value, Operand::Const(super::canonical_case(ty, case))));
                if known == EQ {
                    return Some(n + 1);
                }
                missed += usize::from(known & EQ == 0);
            }
            (missed == cases.len()).then_some(0)
        }
        _ => None,
    }
}

/// One block that computes a join's values: the join or one of its copies.
struct Source {
    block: Block,
    values: FxHashMap<Value, Value>,
}

/// Where a value comes from at the start of a block.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reaching {
    Source(usize),
    /// A parameter of this block.
    Param(Block),
}

struct Threader<'a> {
    f: &'a mut Function,
    cfg: &'a ControlFlowGraph,
    /// How many blocks `cfg` covers.
    blocks: usize,
    /// Predecessors that differ from the original ones.
    preds: FxHashMap<Block, Vec<Block>>,
    /// Who reads each value of a join outside of it.
    users: FxHashMap<Value, Vec<Inst>>,
    work: usize,
}

pub(super) fn run(f: &mut Function, cfg: &ControlFlowGraph, threads: Vec<Thread>) -> bool {
    if threads.is_empty() {
        return false;
    }
    let mut order: Vec<Block> = Vec::new();
    let mut by_join: FxHashMap<Block, Vec<Thread>> = FxHashMap::default();
    for thread in threads {
        let of = by_join.entry(thread.join).or_default();
        if of.is_empty() {
            order.push(thread.join);
        }
        of.push(thread);
    }
    let mut users: FxHashMap<Value, Vec<Inst>> = FxHashMap::default();
    for &join in &order {
        for &param in f.block_params(join) {
            users.insert(param, Vec::new());
        }
        for &i in f.block_insts(join) {
            for &result in f.inst_results(i) {
                users.insert(result, Vec::new());
            }
        }
    }
    for (_, inst) in f.layout_insts() {
        f.inst_data(inst)
            .for_each_operand(|v| note_user(f, &mut users, inst, v));
    }
    let mut threader = Threader {
        blocks: f.num_blocks(),
        f,
        cfg,
        preds: FxHashMap::default(),
        users,
        work: MAX_WORK,
    };
    let mut changed = false;
    for join in order {
        changed |= threader.thread(join, &by_join[&join]);
    }
    changed
}

/// Records that `inst` reads `v`, if `v` is another block's and has a list.
fn note_user(f: &Function, users: &mut FxHashMap<Value, Vec<Inst>>, inst: Inst, v: Value) {
    let v = f.resolve(v);
    let home = match f.value_def(v) {
        ValueDef::Result(i, _) => Some(f.inst_block(i)),
        ValueDef::Param(b, _) => Some(b),
        _ => None,
    };
    if home != Some(f.inst_block(inst))
        && let Some(list) = users.get_mut(&v)
        && list.last() != Some(&inst)
    {
        list.push(inst);
    }
}

impl Threader<'_> {
    fn preds(&self, block: Block) -> &[Block] {
        match self.preds.get(&block) {
            Some(preds) => preds,
            None if block.index() < self.blocks => self.cfg.preds(block),
            None => &[],
        }
    }

    fn preds_mut(&mut self, block: Block) -> &mut Vec<Block> {
        if !self.preds.contains_key(&block) {
            let preds = self.preds(block).to_vec();
            self.preds.insert(block, preds);
        }
        self.preds.get_mut(&block).expect("inserted above")
    }

    fn thread(&mut self, join: Block, threads: &[Thread]) -> bool {
        let values: Vec<Value> = {
            let params = self.f.block_params(join).iter().copied();
            let results = self.f.block_insts(join).iter();
            params
                .chain(results.flat_map(|&i| self.f.inst_results(i)).copied())
                .filter(|v| !self.users[v].is_empty())
                .collect()
        };
        // Bound the search before the first edit.
        let mut region = Vec::new();
        for &value in &values {
            let blocks = self.region(join, value);
            let Some(left) = self.work.checked_sub(blocks.len() + 1) else {
                return false;
            };
            self.work = left;
            region.push(blocks);
        }
        let mut arms: Vec<_> = threads.iter().map(|t| t.arm).collect();
        arms.sort_unstable();
        arms.dedup();
        let copied = arms.len() * self.f.block_insts(join).len();
        let Some(left) = self.work.checked_sub(copied) else {
            return false;
        };
        self.work = left;
        let mut sources = Vec::new();
        for arm in arms {
            let source = self.copy(join, arm);
            for thread in threads.iter().filter(|t| t.arm == arm) {
                let from = self.f.inst_block(thread.source);
                let mut dest = self.f.inst_data(thread.source).branch_dests()[thread.edge].clone();
                dest.block = source.block;
                self.f.replace_branch_dest(thread.source, thread.edge, dest);
                let preds = self.preds_mut(source.block);
                if !preds.contains(&from) {
                    preds.push(from);
                }
                let dests = self.f.inst_data(thread.source).branch_dests();
                if !dests.iter().any(|dest| dest.block == join) {
                    self.preds_mut(join).retain(|&p| p != from);
                }
            }
            sources.push(source);
        }
        if !self.preds(join).is_empty() {
            let identity = values.iter().map(|&v| (v, v)).collect();
            sources.push(Source {
                block: join,
                values: identity,
            });
        }
        for (value, region) in values.into_iter().zip(region) {
            self.repair(value, &region, &sources);
        }
        true
    }

    /// Copy the join, keeping its branch unless the incoming edge decides it.
    fn copy(&mut self, join: Block, arm: Option<usize>) -> Source {
        let block = self.f.create_block();
        let mut map: Vec<(Value, Value)> = Vec::new();
        for param in self.f.block_params(join).to_vec() {
            let copy = self.f.append_block_param(block, self.f.value_type(param));
            map.push((param, copy));
        }
        for inst in self.f.block_insts(join).to_vec() {
            let mut data = self.f.inst_data(inst).clone();
            if data.is_terminator()
                && let Some(arm) = arm
            {
                let dest = data.branch_dests()[arm].clone();
                data = InstData::Jump { dest };
            }
            data.for_each_operand_mut(|v| {
                let old = self.f.resolve(*v);
                *v = map.iter().find(|(of, _)| *of == old).map_or(old, |m| m.1);
            });

            let copy = self.f.insert_inst(InsertPoint::End(block), data);
            self.f.set_inst_loc(copy, self.f.inst_loc(inst));
            let results = self.f.inst_results(inst).to_vec();
            map.extend(results.into_iter().zip(self.f.inst_results(copy).to_vec()));
            // The copy reads values of other joins.
            let f = &*self.f;
            f.inst_data(copy)
                .for_each_operand(|v| note_user(f, &mut self.users, copy, v));
            for edge in 0..self.f.inst_data(copy).branch_dests().len() {
                let target = self.f.inst_data(copy).branch_dests()[edge].block;
                self.preds_mut(target).push(block);
            }
        }
        self.preds.entry(block).or_default();
        Source {
            block,
            values: map.into_iter().collect(),
        }
    }

    /// The blocks on paths from `join` to the uses of its `value`.
    fn region(&self, join: Block, value: Value) -> Vec<Block> {
        let mut seen = FxHashSet::default();
        let mut blocks = Vec::new();
        for &user in &self.users[&value] {
            let block = self.f.inst_block(user);
            if block != join && seen.insert(block) {
                blocks.push(block);
            }
        }
        let mut next = 0;
        while let Some(&block) = blocks.get(next) {
            next += 1;
            for &pred in self.preds(block) {
                if pred != join && seen.insert(pred) {
                    blocks.push(pred);
                }
            }
        }
        blocks
    }

    /// Makes every use of `value` read the copy that reaches it.
    fn repair(&mut self, value: Value, region: &[Block], sources: &[Source]) {
        let mut reaching: FxHashMap<Block, Reaching> = FxHashMap::default();
        let out = |reaching: &FxHashMap<Block, Reaching>, block: Block| {
            sources
                .iter()
                .position(|source| source.block == block)
                .map(Reaching::Source)
                .or_else(|| reaching.get(&block).copied())
        };
        // A block's entry changes at most twice, so this ends.
        loop {
            let mut changed = false;
            for &block in region.iter().rev() {
                let old = reaching.get(&block).copied();
                let mut new = old;
                if new == Some(Reaching::Param(block)) {
                    continue;
                }
                for &pred in self.preds(block) {
                    match (new, out(&reaching, pred)) {
                        (None, from) => new = from,
                        (Some(a), Some(b)) if a != b => new = Some(Reaching::Param(block)),
                        _ => {}
                    }
                }
                if new != old {
                    changed = true;
                    reaching.insert(block, new.expect("a changed entry"));
                }
            }
            if !changed {
                break;
            }
        }
        let ty = self.f.value_type(value);
        let mut params: FxHashMap<Block, Value> = FxHashMap::default();
        for &block in region {
            if reaching.get(&block) == Some(&Reaching::Param(block)) {
                let param = self.f.append_block_param(block, ty);
                params.insert(block, param);
                // The block may itself be a join that is still to come.
                self.users.insert(param, Vec::new());
            }
        }
        let read = |at: Option<Reaching>| match at {
            Some(Reaching::Source(n)) => sources[n].values[&value],
            Some(Reaching::Param(block)) => params[&block],
            // Only code that cannot run has no source.
            None => value,
        };
        for &block in region {
            if !params.contains_key(&block) {
                continue;
            }
            for pred in self.preds(block).to_vec() {
                let passed = read(out(&reaching, pred));
                let &term = self.f.block_insts(pred).last().expect("a terminator");
                for edge in 0..self.f.inst_data(term).branch_dests().len() {
                    let dest = &self.f.inst_data(term).branch_dests()[edge];
                    if dest.block == block {
                        let mut dest = dest.clone();
                        dest.args.push(passed);
                        self.f.replace_branch_dest(term, edge, dest);
                        note_user(self.f, &mut self.users, term, passed);
                    }
                }
            }
        }
        for user in self.users[&value].clone() {
            let new = read(reaching.get(&self.f.inst_block(user)).copied());
            if new != value {
                substitute_inputs(self.f, user, &[(value, new)]);
                note_user(self.f, &mut self.users, user, new);
            }
        }
    }
}

/// Duplicate one incoming edge's destination, optionally taking a known arm.
pub(super) fn peel(
    f: &mut Function,
    source: Inst,
    edge: usize,
    arm: Option<usize>,
) -> Option<Block> {
    let join = f.inst_data(source).branch_dests()[edge].block;
    let analysis = crate::analysis::get(f);
    run(
        f,
        &analysis.cfg,
        vec![Thread {
            source,
            edge,
            join,
            arm,
        }],
    )
    .then(|| f.inst_data(source).branch_dests()[edge].block)
}
