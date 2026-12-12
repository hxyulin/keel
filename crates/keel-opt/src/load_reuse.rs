//! Bounded availability of successful ordinary loads across control flow.
//!
//! A reachable non-entry block inherits completed predecessor states, retaining
//! only identical values present on every incoming path. An unvisited
//! predecessor cannot supply facts. The loop analysis can supply a header
//! argument when a bounded region preserves the exact address and type. Siblings
//! receive separate snapshots. Existing block arguments are not translated.
//!
//! At most eight edges and 128 facts are carried, with no fixed point or path
//! exploration. Writes use the shared circular-footprint alias analysis; all
//! observable/lifetime barriers discard the state, including debugger edits.
//! Exact stores also publish their value, but do not establish readability.
//! Store-to-load forwarding requires a prior successful read of that exact
//! field, or an explicit notrap promise on the later load. Stores stay pinned.
mod loops;

pub(crate) use loops::{clear_hits, take_hits};

use crate::memory_alias::AliasInfo;
use crate::memory_forward::{Facts, ScanMode, scan_block};
use crate::scratch::Scratch;
use keel_ir::dominators::ControlFlowGraph;
use keel_ir::{Block, EntityRef, Function, Inst, InstData, Value, ValueDef};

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
                fact.read_align = fact.read_align.min(other.read_align);
                true
            } else {
                false
            }
        });
    })
    .unwrap_or_default()
}

pub(crate) fn run(func: &mut Function) -> bool {
    reuse(func, None, true)
}

/// Local cleanup after cloning scalar iterations. Keep the same read proofs,
/// without adding cross-block recurrences before the late reuse pass.
pub(crate) fn run_local(func: &mut Function) -> bool {
    reuse(func, None, false)
}

/// Keep each home in memory. Within a single source stop, repeated reads
/// of the same stack slot can use its first load. A different file, line,
/// column or scope can reveal a debugger edit, as can a trap or backedge.
pub(crate) fn reuse_debug_homes(func: &mut Function) -> bool {
    if func.debug_vars.is_empty() || func.locs().is_empty() {
        return false;
    }
    let mut removed: Scratch<Inst> = Scratch::new();
    let mut blocks: Scratch<Block> = Scratch::new();
    blocks.extend(func.blocks());
    let mut changed = false;
    for &block in &blocks {
        let mut last = None;
        for index in 0..func.block_insts(block).len() {
            let inst = func.block_insts(block)[index];
            let data = func.inst_data(inst);
            if let Some((point, _, _)) = last
                && (func.inst_loc(inst) != Some(point)
                    || data.may_trap()
                    || data.memory_effects().may_write())
            {
                last = None;
            }
            if let InstData::Load { ty, addr, flags } = *data
                && flags.notrap
                && !flags.volatile
                && let Some(point) = func.inst_loc(inst).filter(|l| l.line != 0 && l.col != 0)
                && let ValueDef::Result(def, _) = func.value_def(func.resolve(addr))
                && let InstData::StackAddr { slot } = *func.inst_data(def)
                && let Some(result) = crate::memory_forward::load_result(func, inst)
            {
                if let Some((_, prev, value)) = last
                    && prev == (slot, ty)
                {
                    func.replace_all_uses(result, value);
                    removed.push(inst);
                } else {
                    last = Some((point, (slot, ty), result));
                }
            }
        }
        if !removed.is_empty() {
            func.remove_insts(block, &removed);
            removed.clear();
            changed = true;
        }
    }
    changed
}

fn reuse(func: &mut Function, reused: Option<&mut Vec<Value>>, across_blocks: bool) -> bool {
    if !func.debug_vars.is_empty() {
        // Reusing reads before CFG simplification can fold away a source
        // stop. Wait until debug-load-reuse at the end of the pipeline.
        return false;
    }
    let aliases = AliasInfo::compute(func);
    if !aliases.has_nonvolatile_load {
        return false;
    }
    let analysis = crate::analysis::get(func);
    let cfg = &analysis.cfg;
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
    let mut reused = reused;
    let mut local_facts = Facts::default();
    for &block in analysis.dom.rpo() {
        let (depth, mut facts) = if !across_blocks {
            (0, std::mem::take(&mut local_facts))
        } else {
            incoming(func, cfg, block, &exits)
        };
        let mut depth = depth;
        if across_blocks
            && loops::forward(
                func,
                &analysis,
                block,
                &exits,
                &aliases,
                &mut facts,
                reused.as_deref_mut(),
            )
        {
            depth = 1;
            changed = true;
        }
        if across_blocks {
            for &pred in cfg.preds(block) {
                remaining[pred.index()] -= 1;
                if remaining[pred.index()] == 0 {
                    exits[pred.index()] = None;
                }
            }
        }
        let mut mode = ScanMode::RequireReadable(reused.as_deref_mut());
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
