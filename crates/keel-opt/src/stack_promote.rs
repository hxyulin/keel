//! Promote definitely initialized, exact, disjoint fields of nonescaping fixed
//! slots, including integer fields covered by wider byte-splat initialization.
//! No uninitialized SSA values are invented: a forward must analysis
//! proves every load initialized on every path, including zero-trip loops.
//! All frame observers and exception/nonlocal continuations are excluded.
//! A lifetime marker of a slot is not an escape. A start uninitializes every
//! field of its slot, so a load after a start needs a store after that
//! start. An end changes nothing: a load after it is undefined. Once no
//! access to a slot is left, `dce` removes its markers.
use crate::ir_match::int_const;
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{BinaryOp, EntityRef, Function, InsertPoint, Inst, InstData, StackSlot, Type, Value};

type Field = (StackSlot, usize, Type);

const BLOCK_LIMIT: usize = 256;
const INST_LIMIT: usize = 8192;

pub fn run(f: &mut Function) -> bool {
    let changed = promote_private(f, false, false, None);
    crate::stack_cache::promote(f) || changed
}

/// Prune dead incoming values before admitting larger release functions.
pub fn run_large(f: &mut Function) -> bool {
    let changed = promote_private(f, true, false, None);
    crate::stack_cache::promote(f) || changed
}

pub(crate) fn run_aarch64_size(f: &mut Function) -> bool {
    // A fixed stack home can be smaller than keeping a value live through
    // many calls, where promotion can add spills or callee-save traffic.
    let changed = promote_private(f, true, false, Some(4));
    crate::stack_cache::promote(f) || changed
}

pub(crate) fn run_with_empty_barriers(f: &mut Function) -> bool {
    let changed = promote_private(f, true, true, None);
    crate::stack_cache::promote(f) || changed
}

fn promote_private(
    f: &mut Function,
    large: bool,
    allow_empty_barriers: bool,
    call_crossing_limit: Option<usize>,
) -> bool {
    if f.stack_slots().next().is_none() {
        return false;
    }
    let block_limit = if large { 8192 } else { BLOCK_LIMIT };
    let inst_limit = if large { 262144 } else { INST_LIMIT };
    let blocks: Vec<_> = f.blocks().take(block_limit + 1).collect();
    if blocks.is_empty() || blocks.len() > block_limit {
        return false;
    }
    let insts: Vec<_> = f
        .layout_insts()
        .take(inst_limit + 1)
        .map(|(_, i)| i)
        .collect();
    if insts.len() > inst_limit {
        return false;
    }
    if insts.iter().any(|&i| match f.inst_data(i) {
        InstData::Invoke { .. } | InstData::LandingPad { .. } => true,
        InstData::InlineAsm { asm, .. } => !(allow_empty_barriers && asm.is_empty_memory_barrier()),
        InstData::Call { func, .. } => f.callee(*func).sig.returns_twice,
        InstData::CallIndirect { sig, .. } => f.signature(*sig).returns_twice,
        InstData::Intrinsic { id, .. } => matches!(
            id,
            keel_ir::Intrinsic::FrameAddress
                | keel_ir::Intrinsic::StackSave
                | keel_ir::Intrinsic::StackRestore
        ),
        _ => false,
    }) {
        return false;
    }
    let analysis = crate::analysis::get(f);
    let (cfg, rpo) = (&analysis.cfg, analysis.dom.rpo());
    let entry = rpo[0];
    // Avoid fabricating edge values for unreachable predecessors. Cleanup can
    // remove those blocks before this pass. Entry backedges need an entry phi.
    if rpo.len() != blocks.len() || !cfg.preds(entry).is_empty() {
        return false;
    }
    let sizes: FxHashMap<_, _> = f.stack_slots().map(|(s, d)| (s, d.size as usize)).collect();
    let mut addresses = FxHashMap::default();
    for &i in &insts {
        if let InstData::StackAddr { slot } = *f.inst_data(i) {
            let v = f.first_result(i);
            if f.resolve(v) == v {
                addresses.insert(v, (slot, 0usize));
            }
        }
    }
    crate::stack_address::propagate(f, insts.iter().copied(), &sizes, &mut addresses, None);
    let mut escaped: FxHashSet<_> = f.debug_vars.iter().map(|v| v.slot).collect();
    // The ABI instruction writes this home without a StackAddr SSA operand.
    escaped.extend(f.layout_insts().filter_map(|(_, i)| match f.inst_data(i) {
        InstData::AggregateVaArg { home, .. } => Some(*home),
        _ => None,
    }));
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
        d.for_each_operand(|v| {
            let v = f.resolve(v);
            let Some(&(slot, offset)) = addresses.get(&v) else {
                return;
            };
            let ty = match d {
                InstData::Load { addr, flags, ty }
                    if !flags.volatile
                        && f.resolve(*addr) == v
                        && f.resolve(f.first_result(i)) == f.first_result(i) =>
                {
                    Some(*ty)
                }
                InstData::Store { addr, value, flags }
                    if !flags.volatile && f.resolve(*addr) == v && f.resolve(*value) != v =>
                {
                    Some(f.value_type(*value))
                }
                InstData::Binary {
                    op: BinaryOp::Ptradd,
                    args,
                } if f.resolve(args[0]) == v && addresses.contains_key(&f.first_result(i)) => {
                    return;
                }
                _ => None,
            };
            // Scalar integer and pointer fields only; exact type is part of
            // the key. Atomic, intrinsic, call, return and address comparisons
            // escape the entire object. No libc/nocapture assumptions.
            if let Some(ty @ (Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr)) = ty
                && offset
                    .checked_add(width(ty))
                    .is_some_and(|end| end <= sizes[&slot])
            {
                access = Some((slot, offset, ty));
            } else {
                escaped.insert(slot);
            }
        });
        if let Some(field) = access {
            accesses.insert(i, field);
            if seen_fields.insert(field) {
                fields.push(field);
            }
            by_slot.entry(field.0).or_default().push((i, Some(field)));
        }
    }
    if !large && fields.len() > 64 {
        return false;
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
                    && offset < o + width(t)
                    && o < offset + width(ty)
                    && !(ty.is_int()
                        && splats.contains_key(&i)
                        && o <= offset
                        && offset + width(ty) <= o + width(t))
            })
        })
        .collect();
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
    let mut changed = false;
    let mut retained_initializers = FxHashSet::default();
    'field: for field in eligible {
        let covers = |i: &_| {
            let &(s, o, t) = accesses.get(i)?;
            (field.2.is_int()
                && s == field.0
                && o <= field.1
                && field.1 + width(field.2) <= o + width(t))
            .then(|| splats.get(i).copied())
            .flatten()
        };
        let marker = |i: &_| !markers.is_empty() && markers.get(i).is_some_and(|m| m.0 == field.0);
        let start = |i: keel_ir::Inst| markers.get(&i).is_some_and(|m| m.1);
        let mut relevant_insts = vec![Vec::new(); f.num_blocks()];
        // Whether the field is initialized where each block ends, when the
        // block itself decides it: by a store, or by a marker that clears it.
        let mut exits = vec![None; f.num_blocks()];
        let mut has_load = false;
        for &(i, other) in &by_slot[&field.0] {
            if f.is_removed(i) || (other.is_some() && other != Some(field) && covers(&i).is_none())
            {
                continue;
            }
            let block = f.inst_block(i).index();
            relevant_insts[block].push(i);
            match f.inst_data(i) {
                InstData::Store { .. } => exits[block] = Some(true),
                InstData::Load { .. } => has_load = true,
                _ if start(i) => exits[block] = Some(false),
                _ => {}
            }
        }
        if !has_load {
            continue;
        }
        // Greatest fixed point: false at entry, true elsewhere initially.
        // Starting false everywhere would lose initialized loop recurrences.
        let mut initialized = vec![true; f.num_blocks()];
        initialized[entry.index()] = false;
        loop {
            let mut progress = false;
            for &b in &rpo[1..] {
                let value = cfg
                    .preds(b)
                    .iter()
                    .all(|p| exits[p.index()].unwrap_or(initialized[p.index()]));
                if initialized[b.index()] != value {
                    initialized[b.index()] = value;
                    progress = true;
                }
            }
            if !progress {
                break;
            }
        }
        let valid = blocks.iter().all(|&b| {
            let mut defined = initialized[b.index()];
            for &i in &relevant_insts[b.index()] {
                match f.inst_data(i) {
                    InstData::Store { .. } => defined = true,
                    InstData::Load { .. } if !defined => return false,
                    InstData::Load { .. } => {}
                    _ if start(i) => defined = false,
                    _ => {}
                }
            }
            true
        });
        if !valid {
            continue;
        }
        let mut live = vec![!large; f.num_blocks()];
        if large {
            // A store or lifetime start kills the incoming value. Propagate
            // a read-before-kill back only through blocks that do not kill it;
            // unused fields need no block arguments, even across cycles.
            let mut killed = vec![false; f.num_blocks()];
            let mut work = Vec::new();
            for &b in &blocks {
                for &i in &relevant_insts[b.index()] {
                    match f.inst_data(i) {
                        InstData::Load { .. } if !killed[b.index()] => live[b.index()] = true,
                        InstData::Store { .. } => killed[b.index()] = true,
                        _ if start(i) => killed[b.index()] = true,
                        _ => {}
                    }
                }
                if live[b.index()] {
                    work.push(b);
                }
            }
            while let Some(b) = work.pop() {
                for &pred in cfg.preds(b) {
                    if !killed[pred.index()] && !live[pred.index()] {
                        live[pred.index()] = true;
                        work.push(pred);
                    }
                }
            }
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
        let mut incoming = vec![None; f.num_blocks()];
        for &b in &blocks {
            if initialized[b.index()] && live[b.index()] {
                incoming[b.index()] = Some(f.append_block_param(b, field.2));
            }
        }
        let mut outgoing = vec![None; f.num_blocks()];
        for &b in &blocks {
            let mut value = incoming[b.index()];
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
            outgoing[b.index()] = value;
        }
        for &b in &blocks {
            let term = *f.block_insts(b).last().unwrap();
            // Include every syntactic edge, even duplicate brif/switch edges.
            for dest in f.inst_data_mut(term).branch_dests_mut() {
                if incoming[dest.block.index()].is_some() {
                    dest.args.push(outgoing[b.index()].unwrap());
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
            o < offset + width(ty)
                && offset < o + width(t)
                && !f.is_removed(other)
                && matches!(f.inst_data(other), InstData::Load { .. })
        });
        if !still_read {
            f.remove_inst(i);
        }
    }
    changed
}
fn width(ty: Type) -> usize {
    ty.bytes().unwrap_or(8) as usize
}

fn repeated_byte(byte: u8, ty: Type) -> i64 {
    ((u64::MAX / 255 * u64::from(byte)) >> (64 - width(ty) * 8)) as i64
}

fn splat_byte(f: &Function, value: Value) -> Option<u8> {
    let ty = f.value_type(value);
    if !matches!(ty, Type::I8 | Type::I16 | Type::I32 | Type::I64) {
        return None;
    }
    let imm = int_const(f, value)?;
    let byte = imm as u8;
    let mask = u64::MAX >> (64 - width(ty) * 8);
    ((imm as u64 & mask) == repeated_byte(byte, ty) as u64).then_some(byte)
}
