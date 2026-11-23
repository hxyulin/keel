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
use crate::memory_alias::{Address, AliasInfo};
use keel_ir::dominators::ControlFlowGraph;
use keel_ir::fxhash::FxHashMap;
use keel_ir::{EntityRef, Function, InstData, Type, Value, ValueDef};

pub struct LoadReuse;
impl crate::Pass for LoadReuse {
    fn name(&self) -> &'static str {
        "load-reuse"
    }
    fn description(&self) -> &'static str {
        "reuse successful reads and exact stored values across bounded CFG chains"
    }
    fn run(&self, func: &mut Function, _: &crate::OptimizationContext) -> bool {
        let mut reused = Vec::new();
        let changed = reuse(func, Some(&mut reused), true);
        if !reused.is_empty() {
            crate::gvn::run_late(func, &reused);
        }
        changed
    }
    fn deterministic(&self) -> bool {
        true
    }
    fn parallel_function_pass(&self) -> bool {
        true
    }
}

const MAX_EDGES: usize = 8;
const MAX_FACTS: usize = 128;
const MAX_PREDS: usize = 8;
#[derive(Clone, Copy)]
struct Fact {
    value: Value,
    addr: Value,
    readable: bool,
}
type Facts = FxHashMap<(Address, Type), Fact>;

fn incoming(
    func: &Function,
    cfg: &ControlFlowGraph,
    block: keel_ir::Block,
    exits: &[Option<(usize, Facts)>],
) -> (usize, Facts) {
    let preds = cfg.preds(block);
    if Some(block) == func.entry_block() || preds.is_empty() || preds.len() > MAX_PREDS {
        return (0, Facts::default());
    }
    let mut depth = 0;
    // Refuse the entire merge if any predecessor has not completed, including
    // loop backedges. Never run a fixed point or invent phi memory values.
    for pred in preds {
        let Some((pred_depth, _)) = &exits[pred.index()] else {
            return (0, Facts::default());
        };
        depth = depth.max(*pred_depth);
    }
    if depth >= MAX_EDGES {
        return (0, Facts::default());
    }
    let mut facts = exits[preds[0].index()].as_ref().unwrap().1.clone();
    for pred in &preds[1..] {
        let other = &exits[pred.index()].as_ref().unwrap().1;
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
    }
    (depth + 1, facts)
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
            && matches!(func.value_def(func.first_result(i)), ValueDef::Result(owner, 0) if owner == i)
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

fn reuse(func: &mut Function, mut reused: Option<&mut Vec<Value>>, across_blocks: bool) -> bool {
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
        // Only the visited load is removed; the next one moves into its place.
        let mut i = 0;
        while let Some(&inst) = func.block_insts(block).get(i) {
            i += 1;
            match *func.inst_data(inst) {
                InstData::Load { ty, addr, flags } if !flags.volatile => {
                    let key = (aliases.address(func, addr), ty);
                    let result = func.first_result(inst);
                    // Replacements leave the observable read in layout. Its
                    // redirected old result is neither a memory fact nor a
                    // result that this pass may redirect again.
                    if !matches!(func.value_def(result), ValueDef::Result(owner, 0) if owner == inst)
                    {
                        continue;
                    }
                    if let Some(fact) = facts.get(&key)
                        && (fact.readable || flags.notrap)
                    {
                        if let Some(reused) = reused.as_deref_mut() {
                            reused.push(result);
                        }
                        func.replace_all_uses(result, func.resolve(fact.value));
                        func.remove_inst(inst);
                        i -= 1;
                        changed = true;
                    } else {
                        // Clearing at the cap is deterministic and keeps both
                        // snapshot copying and each store's alias scan bounded.
                        if facts.len() == MAX_FACTS {
                            facts.clear();
                        }
                        facts.insert(
                            key,
                            Fact {
                                value: result,
                                addr,
                                readable: true,
                            },
                        );
                    }
                }
                InstData::Store { value, addr, flags } if !flags.volatile => {
                    let value = func.resolve(value);
                    let ty = func.value_type(value);
                    let key = (aliases.address(func, addr), ty);
                    let readable = facts.get(&key).is_some_and(|fact| fact.readable);
                    facts.retain(
                        |&(_, other_ty), fact| match (ty.bytes(), other_ty.bytes()) {
                            (Some(bytes), Some(other_bytes)) => !aliases.may_alias(
                                func,
                                addr,
                                u64::from(bytes),
                                fact.addr,
                                u64::from(other_bytes),
                            ),
                            _ => false,
                        },
                    );
                    if facts.len() == MAX_FACTS {
                        facts.clear();
                    }
                    facts.insert(
                        key,
                        Fact {
                            value,
                            addr,
                            readable,
                        },
                    );
                }
                // A marker writes indeterminate bytes to its slot alone.
                InstData::Intrinsic { .. } if func.lifetime_marker_slot(inst).is_some() => {
                    facts.retain(|&(_, ty), fact| {
                        aliases.marker_keeps(func, inst, fact.addr, ty.bytes())
                    });
                }
                ref data if data.memory_effects().may_write() => facts.clear(),
                _ => {}
            }
        }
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
