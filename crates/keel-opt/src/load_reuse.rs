//! Bounded availability of successful ordinary loads, without load motion.
//!
//! A reachable non-entry block inherits completed predecessor states, retaining
//! only identical values present on every incoming path. An unvisited
//! predecessor cannot supply facts. A single-block loop can carry one exact
//! stored value when an existing successful read supplies its entry. Other
//! backedges supply nothing. Each inherited value dominates its
//! replacement and was already successfully loaded on this execution. Siblings
//! receive separate snapshots. Block arguments are deliberately not translated.
//!
//! At most eight edges and 128 facts are carried, with no fixed point or path
//! exploration. Writes use the shared circular-footprint alias analysis; all
//! observable/lifetime barriers discard the state, including debugger edits.
//! Exact stores also publish their value, but do not establish readability.
//! Store-to-load forwarding requires a prior successful read of that exact
//! field, or an explicit notrap promise on the later load. Stores stay pinned.
use crate::memory_alias::AliasInfo;
use crate::memory_forward::{Fact, Facts, ScanMode, load_result, scan_block};
use keel_ir::dominators::ControlFlowGraph;
use keel_ir::{Block, EntityRef, Function, InstData, Value};

pub(crate) static LOAD_REUSE: crate::BuiltinPass = crate::BuiltinPass::new(
    "load-reuse",
    "reuse successful reads and exact stored values across bounded CFG chains",
    |func, _| run_with_gvn(func),
);

/// Reuse loads, then number the expressions that reuse made equivalent.
pub(crate) fn run_with_gvn(func: &mut Function) -> bool {
    let mut reused = Vec::new();
    let changed = reuse(func, Some(&mut reused), true);
    if !reused.is_empty() {
        crate::gvn::run_late(func, &reused);
    }
    changed
}

const MAX_EDGES: usize = 8;
const MAX_PREDS: usize = 8;

/// Merge only completed predecessor states. Missing exits, including unvisited
/// backedges, and excessive chain depth discard the incoming facts.
pub(crate) fn merge_predecessor_facts<M: Clone>(
    preds: &[Block],
    exits: &[Option<(usize, M)>],
    join: impl Fn(&mut M, &M),
) -> Option<(usize, M)> {
    let (&first, others) = preds.split_first()?;
    let mut depth = 0;
    for pred in preds {
        let (pred_depth, _) = exits[pred.index()].as_ref()?;
        if *pred_depth >= MAX_EDGES {
            return None;
        }
        depth = depth.max(*pred_depth);
    }
    let mut facts = exits[first.index()].as_ref()?.1.clone();
    for pred in others {
        join(&mut facts, &exits[pred.index()].as_ref()?.1);
    }
    Some((depth + 1, facts))
}

fn incoming(
    func: &Function,
    cfg: &ControlFlowGraph,
    block: Block,
    exits: &[Option<(usize, Facts)>],
) -> (usize, Facts) {
    let preds = cfg.preds(block);
    if Some(block) == func.entry_block() || preds.len() > MAX_PREDS {
        return (0, Facts::default());
    }
    merge_predecessor_facts(preds, exits, |facts, other| {
        facts.retain(|key, fact| {
            if let Some(other) = other.get(key)
                && func.resolve(fact.value) == func.resolve(other.value)
            {
                fact.readable &= other.readable;
                true
            } else {
                false
            }
        });
    })
    .unwrap_or_default()
}

/// A one-block loop can reuse the value written by its preceding iteration.
/// Retain every store and all other reads, including reads aliasing this field.
/// The entry value must already be available: no read is added or speculated.
fn loop_incoming(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    block: keel_ir::Block,
    exits: &[Option<(usize, Facts)>],
    aliases: &AliasInfo,
) -> Option<(usize, Facts)> {
    let preds = cfg.preds(block);
    if preds.len() != 2 || !preds.contains(&block) {
        return None;
    }
    let pre = *preds.iter().find(|&&b| b != block)?;
    let (depth, facts) = exits[pre.index()].as_ref()?;
    if *depth >= MAX_EDGES {
        return None;
    }
    let &back = func.block_insts(block).last()?;
    let InstData::Brif { dests, .. } = func.inst_data(back) else {
        return None;
    };
    if dests.iter().filter(|d| d.block == block).count() != 1 {
        return None;
    }
    let &entry = func.block_insts(pre).last()?;
    if func
        .inst_data(entry)
        .branch_dests()
        .iter()
        .filter(|d| d.block == block)
        .count()
        != 1
    {
        return None;
    }
    let mut store = None;
    for &i in func.block_insts(block) {
        if func.inst_loc(i).is_some() {
            return None;
        }
        match *func.inst_data(i) {
            InstData::Store { value, addr, flags } if !flags.volatile => {
                if store.replace((i, value, addr)).is_some() {
                    return None;
                }
            }
            InstData::Load { flags, .. } if flags.volatile => return None,
            ref data if data.memory_effects().may_write() => return None,
            _ => {}
        }
    }
    let (store, value, addr) = store?;
    let ty = func.value_type(value);
    let key = (aliases.address(func, addr), ty);
    let fact = *facts.get(&key)?;
    if !fact.readable {
        return None;
    }
    // Require an ordinary read before the only write. Local forwarding deals
    // with reads after it; the backedge carries exactly that stored value.
    let mut read = false;
    for &i in func.block_insts(block) {
        if i == store {
            break;
        }
        if let InstData::Load {
            ty: load_ty,
            addr,
            flags,
        } = *func.inst_data(i)
            && !flags.volatile
            && (aliases.address(func, addr), load_ty) == key
            && load_result(func, i).is_some()
        {
            read = true;
        }
    }
    if !read {
        return None;
    }
    let carried = func.append_block_param(block, ty);
    for dest in func.inst_data_mut(entry).branch_dests_mut() {
        if dest.block == block {
            dest.args.push(fact.value);
        }
    }
    for dest in func.inst_data_mut(back).branch_dests_mut() {
        if dest.block == block {
            dest.args.push(value);
        }
    }
    let mut available = Facts::default();
    available.insert(
        key,
        Fact {
            value: carried,
            ..fact
        },
    );
    // The carried value is defined by this block's new parameter, and its
    // outgoing value by the local store. Start a fresh chain here rather than
    // expiring those local definitions at the entry predecessor's depth.
    Some((1, available))
}

pub(crate) fn run(func: &mut Function) -> bool {
    reuse(func, None, true)
}

/// Local cleanup after cloning scalar iterations. Keep the same read proofs,
/// without adding cross-block recurrences before the late reuse pass.
pub(crate) fn run_local(func: &mut Function) -> bool {
    reuse(func, None, false)
}

fn reuse(func: &mut Function, reused: Option<&mut Vec<Value>>, across_blocks: bool) -> bool {
    // A debugger may edit source variable homes between source locations.
    // Avoid inferring availability anywhere in functions with such homes.
    if !func.debug_vars.is_empty() {
        return false;
    }
    let analysis = crate::analysis::get(func);
    let cfg = &analysis.cfg;
    let aliases = AliasInfo::compute(func);
    let mut exits: Vec<Option<(usize, Facts)>> = if across_blocks {
        vec![None; func.num_blocks()]
    } else {
        Vec::new()
    };
    // Every reachable successor consumes its predecessor state once. A
    // backedge to an already visited block has no future consumer, and an
    // unreachable predecessor never publishes a state.
    let mut remaining: Vec<usize> = if across_blocks {
        let mut counts = vec![0; func.num_blocks()];
        for block in func.blocks() {
            counts[block.index()] = cfg.succs(block).len();
        }
        counts
    } else {
        Vec::new()
    };
    let mut changed = false;
    let mut local_facts = Facts::default();
    let mut mode = ScanMode::RequireReadable(reused);
    for &block in analysis.dom.rpo() {
        let (depth, mut facts) = if !across_blocks {
            (0, std::mem::take(&mut local_facts))
        } else if let Some(state) = loop_incoming(func, cfg, block, &exits, &aliases) {
            changed = true;
            state
        } else {
            incoming(func, cfg, block, &exits)
        };
        if across_blocks {
            for &pred in cfg.preds(block) {
                remaining[pred.index()] -= 1;
                if remaining[pred.index()] == 0 {
                    exits[pred.index()] = None;
                }
            }
        }
        changed |= scan_block(func, block, &aliases, &mut facts, &mut mode);
        if across_blocks {
            if remaining[block.index()] != 0 {
                exits[block.index()] = Some((depth, facts));
            }
        } else {
            facts.clear();
            local_facts = facts;
        }
    }
    changed
}
