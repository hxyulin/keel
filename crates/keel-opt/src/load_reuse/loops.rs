//! Carry exact memory values along bounded natural loops.

use crate::analysis::Analysis;
use crate::memory_alias::{AliasInfo, footprint};
use crate::memory_forward::{Fact, Facts, invalidates_reads, load_result};
use keel_ir::{
    Block, BlockCall, EntityRef, Function, InsertPoint, Inst, InstData, MemoryFlags, Type, Value,
    ValueDef,
};

use std::cell::Cell;

const MAX_BLOCKS: usize = 16;
const MAX_INSTS: usize = 128;
const MAX_FIELDS: usize = 8;

thread_local! {
    static HITS: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
}

pub(crate) fn clear_hits() {
    HITS.set((0, 0));
}

pub(crate) fn take_hits() -> impl Iterator<Item = (&'static str, u64)> {
    let (forwarded, entry_loads) = HITS.take();
    [
        ("loop-load-forwarded", forwarded),
        ("loop-entry-load", entry_loads),
    ]
    .into_iter()
    .filter(|&(_, count)| count != 0)
}

struct LoopBlock {
    block: Block,
    preds: Vec<usize>,
}

struct Region {
    // Topological order after cutting natural backedges.
    blocks: Vec<LoopBlock>,
    latches: Vec<usize>,
    inner_backedges: Vec<(Block, Block)>,
    entries: Vec<Entry>,
}

struct Entry {
    block: Block,
    term: Inst,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Definition {
    Carried,
    Stored(Value),
    Join(usize),
}

#[derive(Clone, Copy)]
struct Read {
    inst: Inst,
    result: Value,
    addr: Value,
    ty: Type,
    flags: MemoryFlags,
}

impl Region {
    fn find(f: &Function, analysis: &Analysis, header: Block, preds: &[Block]) -> Option<Self> {
        let mut region = Self {
            blocks: vec![LoopBlock {
                block: header,
                preds: vec![],
            }],
            latches: Vec::new(),
            inner_backedges: Vec::new(),
            entries: Vec::new(),
        };
        let mut visiting = Vec::new();
        let mut inst_count = f.block_insts(header).len();
        for &pred in preds {
            if analysis.dom.dominates(header, pred) {
                let index =
                    region.visit(f, analysis, header, pred, &mut visiting, &mut inst_count)?;
                region.latches.push(index);
            } else {
                let term = branch(f, pred)?;
                if !analysis.dom.is_reachable(pred)
                    || f.inst_data(term).branch_dests().len() > super::MAX_PREDS
                {
                    return None;
                }
                region.entries.push(Entry { block: pred, term });
            }
        }
        let mut next = 0;
        while let Some(&(source, _)) = region.inner_backedges.get(next) {
            region.visit(f, analysis, header, source, &mut visiting, &mut inst_count)?;
            next += 1;
        }
        (!region.entries.is_empty() && inst_count <= MAX_INSTS).then_some(region)
    }

    fn visit(
        &mut self,
        f: &Function,
        analysis: &Analysis,
        header: Block,
        block: Block,
        visiting: &mut Vec<Block>,
        inst_count: &mut usize,
    ) -> Option<usize> {
        if let Some(index) = self.index(block) {
            return Some(index);
        }
        // A cycle that remains after cutting natural backedges is irreducible.
        if self.blocks.len() + visiting.len() == MAX_BLOCKS
            || visiting.contains(&block)
            || !analysis.dom.dominates(header, block)
        {
            return None;
        }
        *inst_count += f.block_insts(block).len();
        if *inst_count > MAX_INSTS || analysis.cfg.preds(block).len() > super::MAX_PREDS {
            return None;
        }
        visiting.push(block);
        let mut preds = Vec::new();
        for &pred in analysis.cfg.preds(block) {
            if analysis.dom.dominates(block, pred) {
                self.inner_backedges.push((pred, block));
            } else {
                preds.push(self.visit(f, analysis, header, pred, visiting, inst_count)?);
            }
        }
        visiting.pop();
        let index = self.blocks.len();
        self.blocks.push(LoopBlock { block, preds });
        Some(index)
    }

    fn index(&self, block: Block) -> Option<usize> {
        self.blocks.iter().position(|part| part.block == block)
    }

    // Exit states are symbolic until the whole proof succeeds. Distinct known
    // values can meet at a join without requiring a read on either arm.
    fn exits(
        &self,
        f: &Function,
        aliases: &AliasInfo,
        read: Read,
    ) -> Option<[Definition; MAX_BLOCKS]> {
        let mut entries = [Definition::Carried; MAX_BLOCKS];
        let mut exits = entries;
        let key = aliases.address(f, read.addr);
        let mut stored = false;
        for (index, part) in self.blocks.iter().enumerate() {
            let mut state = match part.preds.split_first() {
                None => Definition::Carried,
                Some((&first, rest)) if rest.iter().all(|&p| exits[p] == exits[first]) => {
                    exits[first]
                }
                Some(_) => Definition::Join(index),
            };
            entries[index] = state;
            for &inst in f.block_insts(part.block) {
                if inst == read.inst && state != Definition::Carried {
                    return None;
                }
                if let InstData::Store { addr, value, .. } = *f.inst_data(inst) {
                    let ty = f.value_type(value);
                    if ty == read.ty && aliases.address(f, addr) == key {
                        state = Definition::Stored(f.resolve(value));
                        stored = true;
                    } else if aliases.may_alias(
                        f,
                        addr,
                        footprint(ty),
                        read.addr,
                        footprint(read.ty),
                    ) {
                        return None;
                    }
                }
            }
            exits[index] = state;
        }
        // A nested iteration must preserve the value it starts with. This
        // proves the same incoming state on its first and all later visits.
        if !stored
            || self.inner_backedges.iter().any(|&(source, target)| {
                self.index(source)
                    .zip(self.index(target))
                    .is_none_or(|(source, target)| exits[source] != entries[target])
            })
        {
            return None;
        }
        Some(exits)
    }

    // With backedges cut, a reverse walk proves the original read runs before
    // any observable operation on all paths from the header. An exit from
    // this region, or a return to the header, can bypass a non-header read.
    fn must_read(&self, f: &Function, analysis: &Analysis, read: Read) -> bool {
        let mut guaranteed = [false; MAX_BLOCKS];
        let read_block = f.inst_block(read.inst);
        for (index, part) in self.blocks.iter().enumerate().rev() {
            let insts = f.block_insts(part.block);
            let prefix = if part.block == read_block {
                let index = insts
                    .iter()
                    .position(|&inst| inst == read.inst)
                    .expect("the read is still in its original block");
                &insts[..index]
            } else {
                let succs = analysis.cfg.succs(part.block);
                if succs.is_empty()
                    || !succs.iter().all(|&succ| {
                        self.index(succ)
                            .is_some_and(|next| next > index && guaranteed[next])
                    })
                    || branch(f, part.block).is_none()
                {
                    continue;
                }
                &insts[..insts.len() - 1]
            };
            guaranteed[index] = prefix.iter().all(|&i| match f.inst_data(i) {
                InstData::Load { flags, .. } => {
                    !flags.volatile && (flags.notrap || flags.trap_ub && read.flags.trap_ub)
                }
                data => !data.is_pinned() && !data.may_trap(),
            });
        }
        guaranteed[0]
    }
}

fn branch(f: &Function, block: Block) -> Option<Inst> {
    let &term = f.block_insts(block).last()?;
    matches!(
        f.inst_data(term),
        InstData::Jump { .. } | InstData::Brif { .. } | InstData::Switch { .. }
    )
    .then_some(term)
}

pub(super) fn forward(
    f: &mut Function,
    analysis: &Analysis,
    header: Block,
    exits: &[Option<(usize, Facts)>],
    aliases: &AliasInfo,
    state: &mut (usize, Facts),
    mut reused: Option<&mut Vec<Value>>,
) -> bool {
    let preds = analysis.cfg.preds(header);
    if !(2..=super::MAX_PREDS).contains(&preds.len())
        || Some(header) == f.entry_block()
        || !preds
            .iter()
            .any(|&p| exits[p.index()].is_none() && analysis.dom.dominates(header, p))
    {
        return false;
    }
    let Some(mut region) = Region::find(f, analysis, header, preds) else {
        return false;
    };

    let mut stores = Vec::new();
    for part in &region.blocks {
        for &inst in f.block_insts(part.block) {
            let data = f.inst_data(inst);
            if f.inst_loc(inst).is_some() || data.branch_dests().len() > super::MAX_PREDS {
                return false;
            }
            match *data {
                InstData::Store { addr, value, flags } if !flags.volatile => {
                    let key = (aliases.address(f, addr), f.value_type(value));
                    if !stores.contains(&key) {
                        if stores.len() == MAX_FIELDS {
                            return false;
                        }
                        stores.push(key);
                    }
                }
                _ if invalidates_reads(data) => return false,
                _ => {}
            }
        }
    }
    if stores.is_empty() {
        // All backedges preserve the entry facts. Merge the external
        // predecessors with the usual alignment and chain-depth checks.
        let entries: Vec<_> = region.entries.iter().map(|entry| entry.block).collect();
        *state = super::incoming(f, header, &entries, exits);
        return false;
    }

    let (depth, facts) = state;
    let mut reads = Vec::new();
    for part in &region.blocks {
        for &inst in f.block_insts(part.block) {
            let InstData::Load { ty, addr, flags } = *f.inst_data(inst) else {
                continue;
            };
            let addr = f.resolve(addr);
            let def = match f.value_def(addr) {
                ValueDef::Param(block, _) => block,
                ValueDef::Result(inst, _) => f.inst_block(inst),
                ValueDef::Alias(_) => continue,
            };
            if !flags.volatile
                && def != header
                && analysis.dom.dominates(def, header)
                && stores.contains(&(aliases.address(f, addr), ty))
                && let Some(result) = load_result(f, inst)
            {
                if reads.len() == MAX_FIELDS {
                    return false;
                }
                reads.push(Read {
                    inst,
                    result,
                    addr,
                    ty,
                    flags,
                });
            }
        }
    }

    let mut changed = false;
    for read in reads {
        let key = (aliases.address(f, read.addr), read.ty);
        if facts.contains_key(&key) {
            continue;
        }
        let Some(loop_exits) = region.exits(f, aliases, read) else {
            continue;
        };
        let initial: Vec<_> = region
            .entries
            .iter()
            .map(|entry| {
                let (depth, facts) = exits[entry.block.index()].as_ref()?;
                let fact = facts.get(&key)?;
                (*depth < super::MAX_EDGES
                    && (fact.read_align >= Some(read.flags.align) || read.flags.notrap))
                    .then_some(*fact)
            })
            .collect();
        if initial.iter().any(Option::is_none)
            && (!region.must_read(f, analysis, read)
                || region
                    .entries
                    .iter()
                    .zip(&initial)
                    .any(|(entry, fact)| fact.is_none() && !entry.can_load(f, header)))
        {
            continue;
        }
        let read_align = initial
            .iter()
            .map(|fact| fact.map_or(Some(read.flags.align), |fact| fact.read_align))
            .min()
            .flatten();

        let mut entry_loads = 0;
        let carried = f.append_block_param(header, read.ty);
        for (entry, value) in region.entries.iter_mut().zip(initial) {
            let value = match value {
                Some(fact) => fact.value,
                None => {
                    entry_loads += 1;
                    entry.load(f, header, read)
                }
            };
            append_arg(f, entry.term, header, value);
        }
        let mut joins = [None; MAX_BLOCKS];
        for &latch in &region.latches {
            let value = materialize(
                f,
                &region,
                &loop_exits,
                &mut joins,
                carried,
                loop_exits[latch],
            );
            let term = *f
                .block_insts(region.blocks[latch].block)
                .last()
                .expect("each loop latch ends in a branch to the header");
            append_arg(f, term, header, value);
        }

        f.replace_all_uses(read.result, carried);
        f.remove_inst(read.inst);
        if let Some(reused) = &mut reused {
            let (forwarded, prior_loads) = HITS.get();
            HITS.set((forwarded + 1, prior_loads + entry_loads));
            reused.push(read.result);
        }
        facts.insert(
            key,
            Fact {
                value: carried,
                addr: read.addr,
                read_align,
            },
        );
        changed = true;
    }
    if changed {
        // A local loop store starts a fresh availability chain.
        *depth = 1;
    }
    changed
}

impl Entry {
    fn can_load(&self, f: &Function, header: Block) -> bool {
        let dests = f.inst_data(self.term).branch_dests();
        dests.iter().all(|dest| dest.block == header)
            || dests.iter().filter(|dest| dest.block == header).count() == 1
    }

    fn load(&mut self, f: &mut Function, header: Block, read: Read) -> Value {
        let dests = f.inst_data(self.term).branch_dests();
        if dests.iter().any(|dest| dest.block != header) {
            // Load only on the entering arm, leaving the bypass untouched.
            let index = dests
                .iter()
                .position(|dest| dest.block == header)
                .expect("the guarded entry has an arm entering the loop");
            let jump = dests[index].clone();
            let split = f.create_block();
            f.inst_data_mut(self.term).branch_dests_mut()[index] = BlockCall {
                cold: false,
                block: split,
                args: vec![],
            };
            self.term = f.append_inst(split, InstData::Jump { dest: jump });
        }
        let load = f.insert_inst(
            InsertPoint::Before(self.term),
            InstData::Load {
                ty: read.ty,
                addr: read.addr,
                flags: read.flags,
            },
        );
        f.first_result(load)
    }
}

fn append_arg(f: &mut Function, term: Inst, block: Block, value: Value) {
    for dest in f.inst_data_mut(term).branch_dests_mut() {
        if dest.block == block {
            dest.args.push(value);
        }
    }
}

fn materialize(
    f: &mut Function,
    region: &Region,
    exits: &[Definition],
    joins: &mut [Option<Value>; MAX_BLOCKS],
    carried: Value,
    def: Definition,
) -> Value {
    match def {
        Definition::Carried => carried,
        Definition::Stored(value) => value,
        Definition::Join(index) => {
            if let Some(param) = joins[index] {
                return param;
            }
            let part = &region.blocks[index];
            let param = f.append_block_param(part.block, f.value_type(carried));
            for &pred in &part.preds {
                let value = materialize(f, region, exits, joins, carried, exits[pred]);
                let block = region.blocks[pred].block;
                let term = *f
                    .block_insts(block)
                    .last()
                    .expect("join predecessor ends in a branch");
                append_arg(f, term, part.block, value);
            }
            for &(source, target) in &region.inner_backedges {
                if target == part.block {
                    let term = *f
                        .block_insts(source)
                        .last()
                        .expect("inner latch ends in a branch");
                    append_arg(f, term, target, param);
                }
            }
            joins[index] = Some(param);
            param
        }
    }
}
