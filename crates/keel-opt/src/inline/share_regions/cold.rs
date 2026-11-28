//! Capture SSA inputs and fixed stack objects of a terminal region.
use std::borrow::Cow;

use keel_ir::dominators::{ControlFlowGraph, DominatorTree};
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{
    AbiParam, Block, ConvertOp, Function, InsertPoint, Inst, InstData, StackSlot, Type, Value,
    ValueDef,
};

const MAX_ENTRIES: usize = 2;
const MAX_INPUTS: usize = 20;
const MIN_COLD_INSTRUCTIONS: usize = 256;
const LARGE_SCRATCH_BYTES: u32 = 256;

/// A cold edge can enter a shared region when unhinted and favored edges
/// cannot also reach it. Keep the region closed over its successors.
pub(super) fn find(f: &Function, hints: &[(Inst, Block)]) -> Option<Region> {
    let (f, dead) = reachable_only(f)?;
    let f = f.as_ref();
    let cfg = ControlFlowGraph::compute(f);
    let dom = DominatorTree::compute(f, &cfg);
    let entry = f.entry_block()?;
    let total: usize = dom.rpo().iter().map(|&b| f.block_insts(b).len()).sum();
    let hinted: FxHashMap<_, _> = hints.iter().copied().collect();
    let edges: Vec<_> = f
        .layout_insts()
        .filter_map(|(_, i)| {
            let &block = hinted.get(&i)?;
            let InstData::Brif { dests, .. } = f.inst_data(i) else {
                return None;
            };
            (dests[0].block != dests[1].block && dests.iter().any(|d| d.block == block))
                .then_some((i, block))
        })
        .collect();
    let cold: FxHashMap<_, _> = edges.iter().copied().collect();
    let mut hot = FxHashSet::default();
    let mut work = vec![entry];
    while let Some(block) = work.pop() {
        if hot.insert(block) {
            let term = f.block_insts(block).last();
            let unlikely = term.and_then(|i| cold.get(i));
            work.extend(cfg.succs(block).iter().filter(|b| Some(*b) != unlikely));
        }
    }
    let mut seen = FxHashSet::default();
    let mut best = None;
    let mut best_size = MIN_COLD_INSTRUCTIONS;
    for (_, target) in edges {
        if hot.contains(&target) || !dom.is_reachable(target) || !seen.insert(target) {
            continue;
        }
        let mut blocks = successors(&cfg, target);
        include_preparations(f, &cfg, &hot, &mut blocks);
        let size: usize = blocks.iter().map(|&b| f.block_insts(b).len()).sum();
        if blocks.iter().any(|b| hot.contains(b)) {
            continue;
        }
        if size <= best_size || size * 4 > total * 3 {
            continue;
        }
        if let Some(region) = Region::new(f, &cfg, &dom, blocks) {
            best = Some(region);
            best_size = size;
        }
    }
    let mut region = best
        .or_else(|| scratch_suffix(f, &cfg, &dom, total))
        .or_else(|| reentering_suffix(f, &cfg, &dom, &hot))?;
    region.dead = dead;
    Some(region)
}

/// Keep the first dispatch inline at standalone sites, even when those
/// callers do not need a separate copy of the rest of a large parser.
pub(super) fn large_standalone_suffix(f: &Function) -> Option<Region> {
    let (f, dead) = reachable_only(f)?;
    let f = f.as_ref();
    let cfg = ControlFlowGraph::compute(f);
    let dom = DominatorTree::compute(f, &cfg);
    let entry = f.entry_block()?;
    let total: usize = dom.rpo().iter().map(|&b| f.block_insts(b).len()).sum();
    if total < 1024 || cfg.succs(entry).len() != 2 {
        return None;
    }
    let mut best = None;
    let mut best_size = total - 128;
    for &target in cfg.succs(entry) {
        let region = successors(&cfg, target);
        let size: usize = region.iter().map(|&block| f.block_insts(block).len()).sum();
        if size > best_size
            && let Some(outline) = Region::new(f, &cfg, &dom, region)
            && outline.entries.as_slice() == [target]
        {
            best = Some(outline);
            best_size = size;
        }
    }
    let mut best = best?;
    best.dead = dead;
    Some(best)
}

/// Keep the output byte written by the prelude inline and share the
/// repeated writer that consumes the remaining input.
pub(super) fn output_suffix(f: &Function) -> Option<Region> {
    let (f, dead) = reachable_only(f)?;
    let f = f.as_ref();
    let entry = f.entry_block()?;
    let &output = f.block_params(entry).first()?;
    let (&jump, prefix) = f.block_insts(entry).split_last()?;
    let InstData::Jump { dest } = f.inst_data(jump) else {
        return None;
    };
    if f.value_type(output) != Type::Ptr
        || prefix.len() > super::MAX_GUARD
        || !prefix.iter().any(|&i| {
            matches!(*f.inst_data(i), InstData::Store { addr, value, .. }
                if f.resolve(addr) == output && f.value_type(f.resolve(value)) == Type::I8
                    && crate::ir_match::int_const(f, value).is_some())
        })
    {
        return None;
    }
    let cfg = ControlFlowGraph::compute(f);
    let dom = DominatorTree::compute(f, &cfg);
    let blocks = successors(&cfg, dest.block);
    if blocks.len() < 16 || blocks.len() + 1 != dom.rpo().len() {
        return None;
    }
    let mut region = Region::new(f, &cfg, &dom, blocks)?;
    if region.entries.as_slice() != [dest.block] || region.values.len() + region.slots.len() > 12 {
        return None;
    }
    region.dead = dead;
    Some(region)
}

/// Keep the short path for small unsigned inputs inline. Size estimates
/// include the first level of mandatory calls in each branch.
pub(super) fn wide_encoding_path(
    f: &Function,
    functions: &FxHashMap<&str, &Function>,
) -> Option<Region> {
    let entry = f.entry_block()?;
    let &first = f.block_params(entry).first()?;
    let [limit, cmp, branch] = *f.block_insts(entry) else {
        return None;
    };
    let InstData::Iconst { imm, .. } = *f.inst_data(limit) else {
        return None;
    };
    if imm < 64 || !matches!(f.value_type(first), Type::I32 | Type::I64) {
        return None;
    }
    let InstData::Icmp {
        cond: keel_ir::IntCC::Ult,
        args,
    } = *f.inst_data(cmp)
    else {
        return None;
    };
    let InstData::Brif { cond, dests } = f.inst_data(branch) else {
        return None;
    };
    if args.map(|v| f.resolve(v)) != [first, f.first_result(limit)]
        || f.resolve(*cond) != f.first_result(cmp)
    {
        return None;
    }
    let short = dests[0].block;
    let wide = dests[1].block;
    let (f, dead) = reachable_only(f)?;
    let f = f.as_ref();
    let cfg = ControlFlowGraph::compute(f);
    let dom = DominatorTree::compute(f, &cfg);
    let short_blocks = successors(&cfg, short);
    let wide_blocks = successors(&cfg, wide);
    if !wide_blocks.is_disjoint(&short_blocks) || wide_blocks.contains(&entry) {
        return None;
    }
    let cost = |region: &FxHashSet<Block>| {
        region
            .iter()
            .map(|&b| {
                f.block_insts(b)
                    .iter()
                    .map(|&i| {
                        if let InstData::Call { func, .. } = f.inst_data(i)
                            && let Some(callee) = functions.get(f.callee(*func).name.as_str())
                            && callee.attrs.alwaysinline
                        {
                            return callee.layout_insts().take(512).count();
                        }
                        1
                    })
                    .sum::<usize>()
            })
            .sum::<usize>()
    };
    let wide_cost = cost(&wide_blocks);
    if wide_cost < 96 || wide_cost < cost(&short_blocks) + 48 {
        return None;
    }
    let mut region = Region::new(f, &cfg, &dom, wide_blocks)?;
    if region.entries.as_slice() != [wide] || region.values.len() + region.slots.len() > 4 {
        return None;
    }
    region.dead = dead;
    Some(region)
}

fn reachable_only(f: &Function) -> Option<(Cow<'_, Function>, Vec<Block>)> {
    let seen: FxHashSet<_> = ControlFlowGraph::compute(f)
        .reverse_postorder(f)
        .into_iter()
        .collect();
    let dead: Vec<_> = f.blocks().filter(|b| !seen.contains(b)).collect();
    // Keep disconnected calls in the mandatory inliner's diagnostic scope.
    if dead.iter().any(|&b| {
        f.block_insts(b)
            .iter()
            .any(|&i| f.inst_data(i).call_args().is_some())
    }) {
        return None;
    }
    if dead.is_empty() {
        Some((Cow::Borrowed(f), dead))
    } else {
        let mut cleaned = f.clone();
        cleaned.remove_blocks(&dead);
        Some((Cow::Owned(cleaned), dead))
    }
}

/// An escape handler can return to the fast scanner. Share the escaped path
/// even when that requires keeping a second copy of the scanner in the helper.
fn reentering_suffix(
    f: &Function,
    cfg: &ControlFlowGraph,
    dom: &DominatorTree,
    hot: &FxHashSet<Block>,
) -> Option<Region> {
    let entry = f.entry_block()?;
    let mut best = None;
    let mut best_size = MIN_COLD_INSTRUCTIONS;
    for join in dom
        .rpo()
        .iter()
        .copied()
        .filter(|&block| !hot.contains(&block) && cfg.preds(block).len() >= 4)
    {
        let suffix = successors(cfg, join);
        if suffix.contains(&entry) {
            continue;
        }
        let wrapper = reachable_before(cfg, entry, Some(join));
        let size = |(size, duplicated), &block| {
            let count = f.block_insts(block).len();
            if block != join && wrapper.contains(&block) {
                (size, duplicated + count)
            } else {
                (size + count, duplicated)
            }
        };
        let (size, duplicated) = suffix.iter().fold((0, 0), size);
        if size <= best_size || duplicated == 0 || duplicated * 4 > size * 3 {
            continue;
        }
        if let Some(region) = Region::with_wrapper(f, cfg, dom, suffix, Some((join, wrapper))) {
            best = Some(region);
            best_size = size;
        }
    }
    best
}

fn include_preparations(
    f: &Function,
    cfg: &ControlFlowGraph,
    hot: &FxHashSet<Block>,
    region: &mut FxHashSet<Block>,
) {
    let mut work: Vec<_> = region.iter().copied().collect();
    while let Some(block) = work.pop() {
        for &pred in cfg.preds(block) {
            if !hot.contains(&pred)
                && matches!(
                    f.block_insts(pred).last().map(|&i| f.inst_data(i)),
                    Some(InstData::Jump { .. })
                )
                && region.insert(pred)
            {
                work.push(pred);
            }
        }
    }
}

/// A bounded terminal path that owns multiple large scratch objects is
/// expensive to duplicate. Keep the main body inlined ahead of that path.
fn scratch_suffix(
    f: &Function,
    cfg: &ControlFlowGraph,
    dom: &DominatorTree,
    total: usize,
) -> Option<Region> {
    let mut uses = FxHashMap::<StackSlot, Vec<Block>>::default();
    for (block, i) in f.layout_insts() {
        if let InstData::StackAddr { slot } = *f.inst_data(i)
            && f.stack_slot(slot).size >= LARGE_SCRATCH_BYTES
        {
            uses.entry(slot).or_default().push(block);
        }
    }
    if uses.len() < 2 {
        return None;
    }
    let mut best = None;
    let mut best_size = total / 8;
    for &block in dom.rpo() {
        // A convergence point with several incoming paths is often where
        // common inputs enter a fast conversion. Leave that join inlined.
        if f.block_params(block).is_empty() || cfg.preds(block).len() != 1 {
            continue;
        }
        let blocks = successors(cfg, block);
        let size: usize = blocks.iter().map(|&b| f.block_insts(b).len()).sum();
        if size <= best_size
            || size * 4 > total
            || !uses
                .values()
                .all(|uses| uses.iter().all(|b| blocks.contains(b)))
        {
            continue;
        }
        if let Some(region) = Region::new(f, cfg, dom, blocks)
            && region.entries.len() == 1
        {
            best = Some(region);
            best_size = size;
        }
    }
    best
}

pub(super) fn successors(cfg: &ControlFlowGraph, start: Block) -> FxHashSet<Block> {
    reachable_before(cfg, start, None)
}

fn reachable_before(cfg: &ControlFlowGraph, start: Block, stop: Option<Block>) -> FxHashSet<Block> {
    let mut work = vec![start];
    let mut visited = FxHashSet::default();
    while let Some(block) = work.pop() {
        if visited.insert(block) && Some(block) != stop {
            work.extend_from_slice(cfg.succs(block));
        }
    }
    visited
}

pub(super) struct Region {
    blocks: FxHashSet<Block>,
    wrapper: Option<FxHashSet<Block>>,
    dead: Vec<Block>,
    entries: Vec<Block>,
    /// Each entry supplies its block arguments and the SSA values its paths read.
    boundary: Vec<FxHashSet<Value>>,
    values: Vec<Value>,
    slots: Vec<StackSlot>,
}

impl Region {
    pub(super) fn new(
        f: &Function,
        cfg: &ControlFlowGraph,
        dom: &DominatorTree,
        blocks: FxHashSet<Block>,
    ) -> Option<Self> {
        Self::with_wrapper(f, cfg, dom, blocks, None)
    }

    fn with_wrapper(
        f: &Function,
        cfg: &ControlFlowGraph,
        dom: &DominatorTree,
        blocks: FxHashSet<Block>,
        reentry: Option<(Block, FxHashSet<Block>)>,
    ) -> Option<Self> {
        if blocks.contains(&f.entry_block()?) {
            return None;
        }
        let entries: Vec<_> = if let Some((join, _)) = &reentry {
            vec![*join]
        } else {
            f.blocks()
                .filter(|b| blocks.contains(b) && cfg.preds(*b).iter().any(|p| !blocks.contains(p)))
                .take(MAX_ENTRIES + 1)
                .collect()
        };
        if entries.is_empty() || entries.len() > MAX_ENTRIES {
            return None;
        }
        if entries.iter().any(|&block| {
            f.block_params(block)
                .iter()
                .any(|&param| f.resolve(param) != param)
        }) {
            return None;
        }
        let define = |v| match f.value_def(v) {
            ValueDef::Param(block, _) => block,
            ValueDef::Result(inst, _) => f.inst_block(inst),
            ValueDef::Alias(_) => unreachable!("resolved value has a definition"),
        };
        let mut fixed = FxHashMap::<StackSlot, u8>::default();
        let mut shared_lifetimes = FxHashSet::default();
        let mut external = Vec::new();
        let mut seen = FxHashSet::default();
        let mut bypassed = FxHashMap::default();
        for (block, inst) in f.layout_insts() {
            let inside = blocks.contains(&block);
            let outside = reentry.as_ref().map_or(!inside, |(join, wrapper)| {
                block != *join && wrapper.contains(&block)
            });
            if let InstData::StackAddr { slot } = *f.inst_data(inst) {
                *fixed.entry(slot).or_default() |= u8::from(outside) | (2 * u8::from(inside));
            }
            if inside && let Some(slot) = f.lifetime_marker_slot(inst) {
                shared_lifetimes.insert(slot);
            }
            let mut invalid = false;
            f.inst_data(inst).for_each_operand(|value| {
                let value = f.resolve(value);
                let def = define(value);
                let defined_inside = blocks.contains(&def);
                if inside && !defined_inside && seen.insert(value) {
                    external.push(value);
                }
                if let Some((join, wrapper)) = &reentry {
                    // A definition inside the helper must also dominate its uses
                    // when entering the helper at the cut. Reject a definition
                    // on the original path into the cut that the helper may skip.
                    invalid |= inside
                        && defined_inside
                        && def != block
                        && dom.dominates(def, *join)
                        && bypassed
                            .entry(def)
                            .or_insert_with(|| reachable_before(cfg, *join, Some(def)))
                            .contains(&block);
                    invalid |=
                        outside && defined_inside && (def == *join || !wrapper.contains(&def));
                } else {
                    invalid |= !inside && defined_inside;
                }
            });
            if invalid {
                return None;
            }
        }

        // A marker in the helper must still name one of its own slots
        // even if the only stack_addr instruction appeared in the caller.
        if shared_lifetimes
            .iter()
            .any(|slot| fixed.get(slot).is_some_and(|usage| usage & 1 != 0))
        {
            return None;
        }
        let mut slots: Vec<_> = fixed
            .into_iter()
            .filter_map(|(slot, usage)| (usage == 3).then_some(slot))
            .collect();
        slots.sort_unstable();
        let reachable: Vec<_> = entries
            .iter()
            .map(|&entry| successors(cfg, entry))
            .collect();
        let mut boundary = vec![FxHashSet::default(); entries.len()];
        let mut values = Vec::new();
        for (&block, inputs) in entries.iter().zip(&mut boundary) {
            values.extend_from_slice(f.block_params(block));
            inputs.extend(f.block_params(block).iter().copied());
        }
        values.extend(external);
        if values.len() + slots.len() > MAX_INPUTS
            || values.iter().any(|&v| !scalar(f.value_type(v)))
        {
            return None;
        }
        for (block, inst) in f.layout_insts().filter(|(b, _)| blocks.contains(b)) {
            f.inst_data(inst).for_each_operand(|v| {
                let v = f.resolve(v);
                if seen.contains(&v) {
                    for (uses, reach) in boundary.iter_mut().zip(&reachable) {
                        if reach.contains(&block) {
                            uses.insert(v);
                        }
                    }
                }
            });
        }
        if boundary.iter().zip(&entries).any(|(values, &entry)| {
            !dom.is_reachable(entry)
                || values.iter().any(|&v| {
                    let def = define(v);
                    if def == entry {
                        !f.block_params(entry).contains(&v)
                    } else {
                        !dom.dominates(def, entry)
                    }
                })
        }) {
            return None;
        }
        Some(Self {
            blocks,
            wrapper: reentry.map(|(_, wrapper)| wrapper),
            dead: Vec::new(),
            entries,
            boundary,
            values,
            slots,
        })
    }

    pub(super) fn outline(&self, f: &mut Function, name: String) -> Function {
        f.remove_blocks(&self.dead);
        let entry = f.entry_block().expect("outlined function has an entry");
        let mut helper = f.clone();
        helper.name = name;
        super::mark_helper(&mut helper);
        helper.attrs.contract = Default::default();
        helper.restrict_params.clear();

        for inst in helper.block_insts(entry).to_vec() {
            helper.remove_inst(inst);
        }
        while !helper.block_params(entry).is_empty() {
            helper.remove_block_param(entry, 0);
        }
        let removed: Vec<_> = helper
            .blocks()
            .filter(|b| *b != entry && !self.blocks.contains(b))
            .collect();
        helper.remove_blocks(&removed);

        let selector =
            (self.entries.len() == 2).then(|| helper.append_block_param(entry, Type::I8));
        let mut incoming = FxHashMap::default();
        for &value in &self.values {
            let param = helper.append_block_param(entry, f.value_type(value));
            incoming.insert(value, param);
            if !self
                .entries
                .iter()
                .any(|&b| f.block_params(b).contains(&value))
            {
                helper.replace_all_uses(value, param);
            }
        }
        let slot_inputs: FxHashMap<_, _> = self
            .slots
            .iter()
            .map(|&slot| (slot, helper.append_block_param(entry, Type::Ptr)))
            .collect();
        let addresses: Vec<_> = helper
            .layout_insts()
            .filter_map(|(_, i)| match helper.inst_data(i) {
                InstData::StackAddr { slot } => Some((i, *slot_inputs.get(slot)?)),
                _ => None,
            })
            .collect();
        for (inst, param) in addresses {
            helper.replace_all_uses(helper.first_result(inst), param);
            helper.remove_inst(inst);
        }
        helper.sig.params = helper
            .block_params(entry)
            .iter()
            .map(|&param| AbiParam::new(helper.value_type(param)))
            .collect();
        let args = |b| {
            f.block_params(b)
                .iter()
                .map(|p| incoming[p])
                .collect::<Vec<_>>()
        };
        let first = self.entries[0];
        let ins = helper.ins(InsertPoint::End(entry));
        if let Some(selector) = selector {
            let second = self.entries[1];
            ins.brif(selector, second, &args(second), first, &args(first));
        } else {
            ins.jump(first, &args(first));
        }
        helper.compact_callees();

        let removed: Vec<_> = f
            .blocks()
            .filter(|b| {
                self.wrapper.as_ref().map_or_else(
                    || self.blocks.contains(b) && !self.entries.contains(b),
                    |wrapper| !wrapper.contains(b),
                )
            })
            .collect();
        f.remove_blocks(&removed);
        let callee = f.import_function(&helper.name, helper.sig.clone());
        f.set_callee_attrs(callee, helper.attrs.clone());
        for (index, &block) in self.entries.iter().enumerate() {
            for inst in f.block_insts(block).to_vec() {
                f.remove_inst(inst);
            }
            let mut arguments = Vec::new();
            if selector.is_some() {
                arguments.push(
                    f.ins(InsertPoint::End(block))
                        .iconst(Type::I8, index as i64),
                );
            }
            for &value in &self.values {
                let argument = if self.boundary[index].contains(&value) {
                    value
                } else {
                    zero(f, block, f.value_type(value))
                };
                arguments.push(argument);
            }
            for &slot in &self.slots {
                arguments.push(f.ins(InsertPoint::End(block)).stack_addr(slot));
            }
            let call = f.ins(InsertPoint::End(block)).call(callee, &arguments);
            let result = f.first_result(call);
            f.ins(InsertPoint::End(block)).return_(&[result]);
        }
        f.compact_callees();
        helper
    }
}

fn scalar(ty: Type) -> bool {
    matches!(
        ty,
        Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr | Type::F32 | Type::F64
    )
}

fn zero(f: &mut Function, block: Block, ty: Type) -> Value {
    let pos = InsertPoint::End(block);
    match ty {
        Type::Ptr => {
            let zero = f.ins(pos).iconst(Type::I64, 0);
            f.ins(pos).convert(ConvertOp::IntToPtr, Type::Ptr, zero)
        }
        Type::F32 | Type::F64 => {
            let inst = f.append_inst(block, InstData::Fconst { ty, bits: 0 });
            f.first_result(inst)
        }
        _ => f.ins(pos).iconst(ty, 0),
    }
}
