//! Promote definitely initialized, exact, disjoint fields of nonescaping fixed
//! slots, including integer fields covered by wider byte-splat initialization.
//! An access of an unsupported type keeps only the bytes it covers in memory.
//! No uninitialized SSA values are invented: a dataflow walk
//! proves every load initialized on every path, including zero-trip loops.
//! All frame observers and nonlocal continuations are excluded. A field that
//! is live into an invoke destination reaches it without a block parameter,
//! or stays in memory when the invokes of a shared landing pad carry
//! different values.
//! A lifetime marker of a slot is not an escape. A start uninitializes every
//! field of its slot, so a load after a start needs a store after that
//! start. An end changes nothing: a load after it is undefined. Once no
//! access to a slot is left, `dce` removes its markers.
mod selected;
use crate::DataLayout;
use crate::ir_match::{int_const, splat_byte, word_or_pointer};
use crate::stack_address::{self, access_end, max_width};
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{
    ConvertOp, EntityRef, Function, InsertPoint, Inst, InstData, StackSlot, Type, Value,
};

type Field = (StackSlot, usize, Type);

const BLOCK_LIMIT: usize = 256;
const INST_LIMIT: usize = 8192;

pub fn run(f: &mut Function, layout: Option<DataLayout>) -> bool {
    let changed = promote_private(f, layout, false, false, None);
    crate::stack_cache::promote(f) || changed
}

/// Prune dead incoming values before admitting larger release functions.
pub fn run_large(f: &mut Function, layout: Option<DataLayout>) -> bool {
    let changed = selected::promote(f) || promote_private(f, layout, true, false, None);
    crate::stack_cache::promote(f) || changed
}

/// [`run_large`], then number the expressions that the promoted loads made
/// equivalent. Full runs this after its last value numbering pass.
pub(crate) fn run_large_with_gvn(f: &mut Function, layout: Option<DataLayout>) -> bool {
    if f.stack_slots().next().is_none() {
        return run_large(f, layout);
    }
    let loads: Vec<_> = f
        .layout_insts()
        .filter(|&(_, i)| matches!(f.inst_data(i), InstData::Load { .. }))
        .map(|(_, i)| f.first_result(i))
        .filter(|&v| f.resolve(v) == v)
        .collect();
    let changed = run_large(f, layout);
    if changed {
        let promoted: Vec<_> = loads.into_iter().filter(|&v| f.resolve(v) != v).collect();
        if !promoted.is_empty() {
            crate::gvn::run_late(f, &promoted);
        }
    }
    changed
}

pub(crate) fn run_aarch64_size(f: &mut Function, layout: Option<DataLayout>) -> bool {
    // A fixed stack home can be smaller than keeping a value live through
    // many calls, where promotion can add spills or callee-save traffic.
    let changed = promote_private(f, layout, true, false, Some(4));
    crate::stack_cache::promote(f) || changed
}

pub(crate) fn run_with_empty_barriers(f: &mut Function, layout: Option<DataLayout>) -> bool {
    let changed = promote_private(f, layout, true, true, None);
    crate::stack_cache::promote(f) || changed
}

/// Promote a C debug home initialized by two adjacent values in the entry
/// block. The frontend supplies each initializer's last instruction. Require
/// every read to match a piece exactly, even at tiers without stack promotion.
/// On success the caller replaces the fixed home with the returned observation.
pub fn promote_debug_pairs(
    f: &mut Function,
    mut pending: FxHashMap<StackSlot, Inst>,
) -> FxHashMap<StackSlot, [Value; 2]> {
    let mut pairs = FxHashMap::default();
    if pending.is_empty() || f.attrs.preserve_memory_faults {
        return pairs;
    }
    let insts: Vec<_> = f.layout_insts().map(|(_, i)| i).collect();
    if insts
        .iter()
        .any(|&i| stack_address::observes_frame(f, i, false))
    {
        return pairs;
    }
    let addresses = stack_address::discover(f, insts.iter().copied(), None);
    let mut first = FxHashMap::default();
    let mut accesses = Vec::new();
    for i in insts {
        stack_address::for_each_use::<false>(
            f,
            i,
            &addresses,
            |_| true,
            |slot, offset, ty| {
                let Some(&last) = pending.get(&slot) else {
                    return;
                };
                let block = f.inst_block(i);
                match (f.inst_data(i), ty) {
                    (InstData::Store { value, .. }, Some(ty))
                        if Some(block) == f.entry_block()
                            && !pairs.contains_key(&slot)
                            && max_width(ty) <= 8
                            && access_end(f, slot, offset, max_width(ty)).is_some() =>
                    {
                        accesses.push((block, i, slot, None));
                        if i != last {
                            // Disregard zero-fill stores preceding the actual fields.
                            first.insert(slot, (offset, max_width(ty), *value, i));
                            return;
                        }
                        if let Some(&(0, width, a, previous)) = first.get(&slot)
                        && offset == width
                        && offset + max_width(ty) == f.stack_slot(slot).size as usize
                        // An older definition could predate the declaration.
                        && let keel_ir::ValueDef::Result(def, _) = f.value_def(*value)
                        && f.inst_block(def) == block && f.inst_index(def) > f.inst_index(previous)
                        {
                            pairs.insert(slot, [a, *value]);
                            return;
                        }
                    }
                    (InstData::Load { .. }, Some(ty)) => {
                        if let Some(&[a, b]) = pairs.get(&slot)
                            && (offset == 0 || offset == max_width(f.value_type(a)))
                            && let v = if offset == 0 { a } else { b }
                            && f.value_type(v) == ty
                            && f.resolve(f.first_result(i)) == f.first_result(i)
                        {
                            accesses.push((block, i, slot, Some(v)));
                            return;
                        }
                    }
                    _ => {}
                }
                pending.remove(&slot);
                pairs.remove(&slot);
            },
        );
    }
    if !pairs.is_empty() {
        let mut dead = Vec::new();
        for group in accesses.chunk_by(|a, b| a.0 == b.0) {
            dead.clear();
            for &(_, i, slot, replacement) in group {
                if pairs.contains_key(&slot) {
                    if let Some(v) = replacement {
                        f.replace_all_uses(f.first_result(i), v);
                    }
                    dead.push(i);
                }
            }
            f.remove_insts(group[0].0, &dead);
        }
        f.debug_vars.retain(|v| !pairs.contains_key(&v.slot));
    }
    pairs
}

fn promote_private(
    f: &mut Function,
    layout: Option<DataLayout>,
    large: bool,
    allow_empty_barriers: bool,
    call_crossing_limit: Option<usize>,
) -> bool {
    if stack_address::only_debug_homes(f) {
        return false;
    }
    let block_limit = if large { 8192 } else { BLOCK_LIMIT };
    let inst_limit = if large { 262144 } else { INST_LIMIT };
    let blocks: Vec<_> = f.blocks().take(block_limit + 1).collect();
    if blocks.is_empty() || blocks.len() > block_limit || f.layout_insts().count() > inst_limit {
        return false;
    }
    let insts: Vec<_> = f.layout_insts().map(|(_, i)| i).collect();
    if insts
        .iter()
        .any(|&i| stack_address::observes_frame_besides_unwinding(f, i, allow_empty_barriers))
    {
        return false;
    }
    let addresses = stack_address::discover(f, insts.iter().copied(), None);
    if addresses.is_empty() {
        return false;
    }
    // Each invoke's block with its normal destination and its landing pad.
    // This pass adds no argument to an invoke's own edges, so a field does
    // not reach a destination as a block parameter: see `forwarded` below.
    let invokes: Vec<_> = blocks
        .iter()
        .filter_map(|&b| match f.inst_data(*f.block_insts(b).last()?) {
            InstData::Invoke { dests, .. } => Some((b, dests[0].block, dests[1].block)),
            _ => None,
        })
        .collect();
    // The block a split normal edge of an invoke block passes through. The
    // analyses below predate these blocks and keep seeing the invoke's own
    // edge, which is the same path.
    let mut normal_edges: FxHashMap<keel_ir::Block, keel_ir::Block> = FxHashMap::default();
    let mut escaped: FxHashSet<_> = f.debug_vars.iter().map(|v| v.slot).collect();
    let mut accesses: FxHashMap<_, Field> = FxHashMap::default();
    let mut fields = Vec::new();
    let mut seen_fields = FxHashSet::default();
    // Each marker's slot, and whether it is a start.
    let mut markers: FxHashMap<_, (StackSlot, bool)> = FxHashMap::default();
    // Keep each slot's accesses and lifetime markers in layout order. A
    // field only needs to scan its own slot, and earlier promotions can
    // remove accesses but do not introduce any new ones.
    let mut by_slot: FxHashMap<StackSlot, Vec<(Inst, Option<Field>)>> = FxHashMap::default();
    for &i in &insts {
        let d = f.inst_data(i);
        if let Some(slot) = f.lifetime_marker_slot(i) {
            let start = matches!(
                d,
                InstData::Intrinsic {
                    id: keel_ir::Intrinsic::LifetimeStart,
                    ..
                }
            );
            markers.insert(i, (slot, start));
            by_slot.entry(slot).or_default().push((i, None));
            continue;
        }
        let mut access = None;
        // An aliased load result cannot be assigned a new SSA value.
        stack_address::for_each_use::<false>(
            f,
            i,
            &addresses,
            |_| true,
            |slot, offset, ty| {
                if let Some(ty) = ty
                    && (!matches!(d, InstData::Load { .. })
                        || f.resolve(f.first_result(i)) == f.first_result(i))
                    && access_end(f, slot, offset, max_width(ty)).is_some()
                {
                    access = Some((slot, offset, ty));
                } else {
                    escaped.insert(slot);
                }
            },
        );
        if let Some(field) = access {
            accesses.insert(i, field);
            let scalar = word_or_pointer(field.2) || matches!(field.2, Type::F32 | Type::F64);
            if scalar && seen_fields.insert(field) {
                fields.push(field);
            }
            by_slot.entry(field.0).or_default().push((i, Some(field)));
        }
    }
    let mut changed = layout == Some(DataLayout::NATIVE64)
        && unify_pointer_words(f, &escaped, &mut accesses, &mut by_slot, &mut fields);
    if fields.is_empty() || !large && fields.len() > 64 {
        return changed;
    }
    // A repeated byte has the same representation at every offset on either
    // endianness. Do not reinterpret arbitrary integer bits or pointer values.
    // Keep these stores in memory when they initialize a narrower field: their
    // other bytes may still be read by an unpromoted field (including padding).
    let splats: FxHashMap<_, _> = accesses
        .keys()
        .filter_map(|&i| {
            let InstData::Store { value, .. } = *f.inst_data(i) else {
                return None;
            };
            splat_byte(f, value).map(|byte| (i, byte))
        })
        .collect();
    let mut eligible: Vec<_> = fields
        .iter()
        .copied()
        .filter(|&(slot, offset, ty)| {
            if escaped.contains(&slot) {
                return false;
            }
            let peers = &by_slot[&slot];
            !peers.iter().any(|&(i, other)| {
                let Some((_, o, t)) = other else { return false };
                (o, t) != (offset, ty)
                    && offset < o + max_width(t)
                    && o < offset + max_width(ty)
                    && !(ty.is_int()
                        && splats.contains_key(&i)
                        && o <= offset
                        && offset + max_width(ty) <= o + max_width(t))
            })
        })
        .collect();
    if eligible.is_empty() {
        return changed;
    }
    let analysis = crate::analysis::get(f);
    let (cfg, rpo) = (&analysis.cfg, analysis.dom.rpo());
    let entry = rpo[0];
    // Avoid fabricating edge values for unreachable predecessors. Cleanup can
    // remove those blocks before this pass. Entry backedges need an entry phi.
    if rpo.len() != blocks.len() || !cfg.preds(entry).is_empty() {
        return changed;
    }
    if large && (blocks.len() > BLOCK_LIMIT || insts.len() > INST_LIMIT || fields.len() > 64) {
        let mut traffic = FxHashMap::<Field, usize>::default();
        for field in accesses.values() {
            *traffic.entry(*field).or_default() += 1;
        }
        eligible.sort_by_key(|field| std::cmp::Reverse(traffic[field]));
        // Cap the number of field-by-CFG analyses, after excluding escaped
        // and overlapping fields. Traffic ties retain instruction order.
        eligible.truncate(32);
    }
    let call_blocks = call_crossing_limit.map(|limit| {
        let blocks: Vec<_> = blocks
            .iter()
            .filter_map(|&block| {
                let count = f
                    .block_insts(block)
                    .iter()
                    .filter(|&&inst| f.inst_data(inst).call_args().is_some())
                    .count();
                (count != 0).then_some((block, count))
            })
            .collect();
        (limit, blocks)
    });
    let mut retained_initializers = FxHashSet::default();
    // The blocks that the walk for one shared landing pad has reached.
    let (mut seen, mut stamp) = (Vec::new(), 0u32);
    'field: for field in eligible {
        let covers = |i: &_| {
            let &(s, o, t) = accesses.get(i)?;
            (field.2.is_int()
                && s == field.0
                && o <= field.1
                && field.1 + max_width(field.2) <= o + max_width(t))
            .then(|| splats.get(i).copied())
            .flatten()
        };
        let marker = |i: &_| !markers.is_empty() && markers.get(i).is_some_and(|m| m.0 == field.0);
        let start = |i: keel_ir::Inst| markers.get(&i).is_some_and(|m| m.1);
        let mut relevant_insts = vec![Vec::new(); f.num_blocks()];
        // None forwards the incoming value. A store defines it and a lifetime
        // start clears it. Slot accesses are already in block order.
        let mut exits = vec![None; f.num_blocks()];
        // Function entry acts like a lifetime start before its first access.
        exits[entry.index()] = Some(false);
        let mut live = vec![false; f.num_blocks()];
        let mut work = Vec::new();
        let mut has_load = false;
        for &(i, other) in &by_slot[&field.0] {
            if f.is_removed(i) || (other.is_some() && other != Some(field) && covers(&i).is_none())
            {
                continue;
            }
            let b = f.inst_block(i);
            let k = b.index();
            relevant_insts[k].push(i);
            match f.inst_data(i) {
                InstData::Store { .. } => exits[k] = Some(true),
                InstData::Load { .. } => {
                    has_load = true;
                    match exits[k] {
                        Some(false) => continue 'field,
                        None if !live[k] => {
                            live[k] = true;
                            work.push(b);
                        }
                        _ => {}
                    }
                }
                _ if start(i) => exits[k] = Some(false),
                _ => {}
            }
        }
        if !has_load {
            // Load reuse can take the last read of a field away. No other
            // field reads these bytes: it would overlap this one.
            for &(i, other) in &by_slot[&field.0] {
                if other == Some(field) && !f.is_removed(i) {
                    f.remove_inst(i);
                    changed = true;
                }
            }
            continue;
        }
        if large || !invokes.is_empty() {
            // A read is initialized if every backward path reaches a store
            // before entry or a lifetime start, including the zero-trip path.
            // With invokes the small policy walks this way too: it would
            // pass the field into every landing pad, needed there or not.
            while let Some(b) = work.pop() {
                for &p in cfg.preds(b) {
                    match exits[p.index()] {
                        Some(false) => continue 'field,
                        None if !live[p.index()] => {
                            live[p.index()] = true;
                            work.push(p);
                        }
                        _ => {}
                    }
                }
            }
        } else {
            // The small policy passes every initialized value, even if unused.
            // Flood uninitialized paths from entry and lifetime starts until
            // a store defines the field. Each block is cleared at most once.
            let mut initialized = vec![true; f.num_blocks()];
            initialized[entry.index()] = false;
            work.clear();
            for &b in &blocks {
                if exits[b.index()] == Some(false) {
                    work.push(b);
                }
            }
            while let Some(b) = work.pop() {
                for &s in cfg.succs(b) {
                    if std::mem::replace(&mut initialized[s.index()], false)
                        && exits[s.index()].is_none()
                    {
                        work.push(s);
                    }
                }
            }
            if blocks
                .iter()
                .any(|b| live[b.index()] && !initialized[b.index()])
            {
                continue;
            }
            live = initialized;
        }
        if let Some((limit, call_blocks)) = &call_blocks {
            let mut crossings = 0;
            for &(block, count) in call_blocks {
                let mut alive = cfg.succs(block).iter().any(|succ| live[succ.index()]);
                let accesses = &relevant_insts[block.index()];
                if accesses.is_empty() {
                    crossings += if alive { count } else { 0 };
                } else {
                    let mut accesses = accesses.iter().rev().peekable();
                    for &inst in f.block_insts(block).iter().rev() {
                        if accesses.peek() == Some(&&inst) {
                            accesses.next();
                            match f.inst_data(inst) {
                                InstData::Load { .. } => alive = true,
                                InstData::Store { .. } => alive = false,
                                _ if start(inst) => alive = false,
                                _ => {}
                            }
                        } else if alive && f.inst_data(inst).call_args().is_some() {
                            crossings += 1;
                        }
                    }
                }
                if crossings > *limit {
                    continue 'field;
                }
            }
        }
        // An invoke destination that needs the field takes it from the
        // invoke's block when that is its only predecessor: the callee
        // cannot write a private slot, so the field is unchanged on both
        // edges. A normal destination with other predecessors gets the
        // field as a parameter through a block that splits the edge. A
        // landing pad gets no parameter here. One that several invokes share
        // reads the value its immediate dominator leaves, which is the
        // value at every invoke when no path from that block to an invoke
        // writes the field or starts its slot's lifetime. Otherwise the
        // invokes carry different values and the field stays in memory.
        let mut forwarded = vec![None; f.num_blocks()];
        let mut split = Vec::new();
        for &(b, normal, pad) in &invokes {
            if live[pad.index()] && forwarded[pad.index()].is_none() {
                let source = if cfg.preds(pad) == [b] {
                    b
                } else {
                    let source = analysis.dom.idom(pad).expect("a reachable landing pad");
                    // Walk back from the invokes. The source dominates them,
                    // so every path ends there.
                    seen.resize(f.num_blocks(), 0);
                    stamp += 1;
                    seen[source.index()] = stamp;
                    work.push(pad);
                    while let Some(block) = work.pop() {
                        for &p in cfg.preds(block) {
                            if std::mem::replace(&mut seen[p.index()], stamp) != stamp {
                                if exits[p.index()].is_some() {
                                    continue 'field;
                                }
                                work.push(p);
                            }
                        }
                    }
                    source
                };
                forwarded[pad.index()] = Some(source);
            }
            if live[normal.index()] {
                if cfg.preds(normal) == [b] {
                    forwarded[normal.index()] = Some(b);
                } else if !normal_edges.contains_key(&b) {
                    split.push((b, normal));
                }
            }
        }
        for (b, normal) in split {
            let term = *f.block_insts(b).last().expect("block has a terminator");
            let edge = f.create_block();
            // The arguments the invoke already passes move to the jump with
            // the edge. A result among them is defined in the new block,
            // which only the invoke enters.
            let dest = &mut f.inst_data_mut(term).branch_dests_mut()[0];
            dest.block = edge;
            let args = std::mem::take(&mut dest.args);
            let jump = f.append_inst(
                edge,
                InstData::Jump {
                    dest: keel_ir::BlockCall {
                        cold: false,
                        block: normal,
                        args,
                    },
                },
            );
            f.set_inst_loc(jump, f.inst_loc(term));
            let count = f.num_blocks();
            if let Some(counts) = &mut f.profile
                && counts.blocks.len() + 1 == count
                && counts.edges.len() + 1 == count
            {
                let taken = counts.edges[b.index()].first().copied().unwrap_or(0);
                counts.blocks.push(taken);
                counts.edges.push(vec![taken]);
            }
            normal_edges.insert(b, edge);
        }
        // Allocate parameters before splitting initializers so value IDs stay
        // stable. Reuse each incoming slot for the value passed to successors.
        let mut carried = vec![None; f.num_blocks()];
        for &b in &blocks {
            if live[b.index()] && forwarded[b.index()].is_none() {
                carried[b.index()] = Some(f.append_block_param(b, field.2));
            }
        }
        // A forwarded destination needs its source's final value, and
        // reverse postorder visits a predecessor or dominator first.
        let order: &[_] = if invokes.is_empty() { &blocks } else { rpo };
        for &b in order {
            let mut value = match forwarded[b.index()] {
                Some(pred) => carried[pred.index()],
                None => carried[b.index()],
            };
            for &i in &relevant_insts[b.index()] {
                if marker(&i) {
                    // A load before the next store was rejected above.
                    if start(i) {
                        value = None;
                    }
                    continue;
                }
                if accesses.get(&i) != Some(&field) {
                    let byte = covers(&i).unwrap();
                    retained_initializers.insert(i);
                    let loc = f.inst_loc(i);
                    let init = f
                        .ins(InsertPoint::Before(i))
                        .loc(loc)
                        .build(InstData::iconst(field.2, repeated_byte(byte, field.2)));
                    value = Some(f.first_result(init));
                    continue;
                }
                match *f.inst_data(i) {
                    InstData::Store { value: v, .. } => value = Some(f.resolve(v)),
                    InstData::Load { .. } => f.replace_all_uses(f.first_result(i), value.unwrap()),
                    _ => unreachable!(),
                }
                f.remove_inst(i);
            }
            carried[b.index()] = value;
        }
        for &b in &blocks {
            if !cfg.succs(b).iter().any(|dest| live[dest.index()]) {
                continue;
            }
            let mut term = *f.block_insts(b).last().expect("block has a terminator");
            if let InstData::Invoke { dests, .. } = f.inst_data(term) {
                // The landing pad and an unshared normal destination were
                // forwarded. A shared one takes the field on its split edge.
                let Some(&edge) = normal_edges.get(&b) else {
                    continue;
                };
                debug_assert_eq!(dests[0].block, edge);
                term = *f.block_insts(edge).last().expect("an edge block jumps");
            }
            // Include every syntactic edge, even duplicate brif/switch edges.
            for dest in f.inst_data_mut(term).branch_dests_mut() {
                if live[dest.block.index()] {
                    dest.args
                        .push(carried[b.index()].expect("initialized field on incoming edge"));
                }
            }
        }
        changed = true;
    }
    // Once all overlapping reads have moved to SSA, the covering initializer
    // is dead too. Otherwise keep its complete original byte footprint.
    for i in retained_initializers {
        let &(slot, offset, ty) = &accesses[&i];
        let still_read = by_slot[&slot].iter().any(|&(other, field)| {
            let Some((_, o, t)) = field else { return false };
            o < offset + max_width(ty)
                && offset < o + max_width(t)
                && !f.is_removed(other)
                && matches!(f.inst_data(other), InstData::Load { .. })
        });
        if !still_read {
            f.remove_inst(i);
        }
    }
    changed
}

/// Gives a private word that is read or written both as `ptr` and as `i64` one
/// type. An enum whose empty case is a null pointer is tested as an integer and
/// read as a pointer. Memory holds untyped bytes, so `ptrtoint` and `inttoptr`
/// describe exactly what the other accesses do.
///
/// The word is an integer if no pointer is stored in it. A conversion in front
/// of a store keeps two forms of a value alive that is used elsewhere too, while
/// one behind a load sits beside the use.
fn unify_pointer_words(
    f: &mut Function,
    escaped: &FxHashSet<StackSlot>,
    accesses: &mut FxHashMap<Inst, Field>,
    by_slot: &mut FxHashMap<StackSlot, Vec<(Inst, Option<Field>)>>,
    fields: &mut Vec<Field>,
) -> bool {
    let words: FxHashSet<_> = fields
        .iter()
        .filter(|&&(slot, _, ty)| ty == Type::I64 && !escaped.contains(&slot))
        .map(|&(slot, offset, _)| (slot, offset))
        .collect();
    let mixed: Vec<Field> = fields
        .iter()
        .filter(|&&(slot, offset, ty)| ty == Type::Ptr && words.contains(&(slot, offset)))
        .filter_map(|&(slot, offset, _)| {
            let (mut pointers, mut integers) = (false, false);
            for &(inst, access) in &by_slot[&slot] {
                let Some((_, o, ty)) = access else { continue };
                if o >= offset + 8 || o + max_width(ty) <= offset {
                    continue;
                }
                // Another access that overlaps the word keeps it in memory.
                if o != offset || !matches!(ty, Type::I64 | Type::Ptr) {
                    return None;
                }
                if let InstData::Store { value, .. } = *f.inst_data(inst) {
                    pointers |= ty == Type::Ptr;
                    integers |= ty == Type::I64 && int_const(f, value).is_none();
                }
            }
            let ty = if integers && !pointers {
                Type::I64
            } else {
                Type::Ptr
            };
            Some((slot, offset, ty))
        })
        .collect();
    for &field in &mixed {
        let (slot, offset, ty) = field;
        let (other, convert, restore) = match ty {
            Type::Ptr => (Type::I64, ConvertOp::IntToPtr, ConvertOp::PtrToInt),
            _ => (Type::Ptr, ConvertOp::PtrToInt, ConvertOp::IntToPtr),
        };
        for (inst, access) in by_slot.get_mut(&slot).expect("a slot with accesses") {
            if *access != Some((slot, offset, other)) {
                continue;
            }
            let i = *inst;
            let at = InsertPoint::Before(i);
            let loc = f.inst_loc(i);
            match *f.inst_data(i) {
                InstData::Load { flags, addr, .. } => {
                    let load = f.insert_inst(at, InstData::Load { ty, flags, addr });
                    f.set_inst_loc(load, loc);
                    let arg = f.first_result(load);
                    let value = f.ins(at).loc(loc).convert(restore, other, arg);
                    f.replace_all_uses(f.first_result(i), value);
                    f.remove_inst(i);
                    accesses.remove(&i);
                    *inst = load;
                }
                InstData::Store { value, .. } => {
                    let converted = f.ins(at).loc(loc).convert(convert, ty, value);
                    let InstData::Store { value, .. } = f.inst_data_mut(i) else {
                        unreachable!()
                    };
                    *value = converted;
                }
                _ => unreachable!("a field access is a load or a store"),
            }
            accesses.insert(*inst, field);
            *access = Some(field);
        }
    }
    let types: FxHashMap<_, _> = mixed
        .iter()
        .map(|&(slot, offset, ty)| ((slot, offset), ty))
        .collect();
    fields.retain(|&(slot, offset, ty)| types.get(&(slot, offset)).is_none_or(|&kept| kept == ty));
    !mixed.is_empty()
}

fn repeated_byte(byte: u8, ty: Type) -> i64 {
    ((u64::MAX / 255 * u64::from(byte)) >> (64 - max_width(ty) * 8)) as i64
}
