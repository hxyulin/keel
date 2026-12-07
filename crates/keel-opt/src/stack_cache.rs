//! Promote fixed stack fields to SSA after an entry-block effect boundary.
//! `stack-promote` runs this after private-slot promotion.
//!
//! Unlike private-slot promotion, this admits a slot whose address an
//! entry-block call captured. The suffix must contain no other writers or
//! memory barriers, and every suffix load must read an exact field or a pointer
//! derived from an entry parameter, which predates the slot. With no observer
//! left, suffix stores are removed. Initial reads are confined to valid,
//! in-bounds fixed slots; Keel's uninitialized memory is stable, so this does
//! not invent values or speculate faults. A slot with lifetime markers is never
//! promoted, because the cut can come before its start. Its markers are not
//! barriers for other slots.
use crate::ir_match::word_or_pointer;
use crate::stack_address::{self, access_end, max_width};
use keel_ir::dominators::{ControlFlowGraph, DominatorTree};
use keel_ir::fxhash::FxHashMap;
use keel_ir::loops::LoopInfo;
use keel_ir::{
    BinaryOp, EntityRef, Function, InsertPoint, InstData as D, MemoryFlags, StackSlot, Type, Value,
};

type Field = (StackSlot, usize, Type);

/// Remove suffix stores only when all possible observers are excluded.
pub fn promote(f: &mut Function) -> bool {
    if f.num_stack_slots() == 0 {
        return false;
    }
    let blocks: Vec<_> = f.blocks().take(65).collect();
    let instructions: Vec<_> = f.layout_insts().take(2049).collect();
    if blocks.len() < 2
        || blocks.len() > 64
        || instructions.len() > 2048
        || !f.debug_vars.is_empty()
        || blocks.iter().any(|&b| f.block_params(b).len() > 16)
    {
        return false;
    }
    let mut has_markers = false;
    if instructions.iter().any(|&(_, i)| {
        let data = f.inst_data(i);
        has_markers |= data.is_lifetime_marker();
        stack_address::observes_frame(f, i, false)
            || matches!(
                data,
                D::Intrinsic {
                    id: keel_ir::Intrinsic::StackAlloc | keel_ir::Intrinsic::Debugtrap,
                    ..
                }
            )
    }) {
        return false;
    }
    let entry = f.entry_block().unwrap();
    // Bound address discovery rather than chasing arbitrary pointer chains.
    let addresses = stack_address::discover(f, instructions.iter().map(|&(_, i)| i), Some(8));
    if addresses.is_empty() {
        return false;
    }
    let field = |addr: Value, ty: Type| -> Option<Field> {
        if !word_or_pointer(ty) {
            return None;
        }
        let &(slot, offset) = addresses.get(&f.resolve(addr))?;
        access_end(f, slot, offset, max_width(ty)).map(|_| (slot, offset, ty))
    };
    let barrier = |i| match *f.inst_data(i) {
        D::Store { addr, value, flags } if !flags.volatile => {
            field(addr, f.value_type(f.resolve(value))).is_none()
        }
        ref d if has_markers && d.is_lifetime_marker() => false,
        ref d => d.memory_effects().may_write(),
    };
    let mut marked = keel_ir::fxhash::FxHashSet::default();
    for &(_, i) in instructions.iter().filter(|_| has_markers) {
        marked.extend(f.lifetime_marker_slot(i));
    }
    // The entry has no predecessors: no execution can return across this cut.
    let entry_insts = f.block_insts(entry);
    let cut = entry_insts
        .iter()
        .rposition(|&i| barrier(i))
        .map_or(0, |p| p + 1);
    let Some(&anchor) = entry_insts.get(cut) else {
        return false;
    };
    let mut captured = keel_ir::fxhash::FxHashSet::default();
    for &i in &entry_insts[..cut] {
        if matches!(f.inst_data(i), D::Call { .. } | D::CallIndirect { .. }) {
            f.inst_data(i).for_each_operand(|v| {
                if let Some(&(slot, _)) = addresses.get(&f.resolve(v)) {
                    captured.insert(slot);
                }
            });
        }
    }
    if captured.is_empty() {
        return false;
    }
    if instructions.iter().any(|&(b, i)| b != entry && barrier(i)) {
        return false;
    }
    let suffix: Vec<_> = entry_insts[cut..]
        .iter()
        .copied()
        .map(|i| (entry, i))
        .chain(instructions.iter().copied().filter(|&(b, _)| b != entry))
        .collect();
    // Entry parameters predate this activation's fixed slots. Only ptradd
    // preserves that disjoint provenance; a loaded, returned, cast or phi
    // pointer may instead point at an object captured by the initializer.
    let mut external = keel_ir::fxhash::FxHashSet::default();
    external.extend(
        f.block_params(entry)
            .iter()
            .copied()
            .filter(|&v| f.value_type(v) == Type::Ptr),
    );
    for _ in 0..8 {
        let before = external.len();
        for &(_, i) in &instructions {
            if let D::Binary {
                op: BinaryOp::Ptradd,
                args,
            } = *f.inst_data(i)
                && external.contains(&f.resolve(args[0]))
            {
                external.insert(f.resolve(f.first_result(i)));
            }
        }
        if before == external.len() {
            break;
        }
    }
    let mut accesses = FxHashMap::default();
    let mut fields = Vec::new();
    for &(_, i) in &suffix {
        let d = f.inst_data(i);
        if has_markers && d.is_lifetime_marker() {
            continue;
        }
        let access = match *d {
            D::Load { addr, ty, flags } if !flags.volatile => {
                let key = field(addr, ty);
                if key.is_none() && !external.contains(&f.resolve(addr)) {
                    return false;
                }
                key
            }
            D::Store { addr, value, flags } if !flags.volatile => {
                let Some(key) = field(addr, f.value_type(f.resolve(value))) else {
                    return false;
                };
                Some(key)
            }
            _ if d.memory_effects() != keel_ir::MemoryEffects::None => return false,
            _ => None,
        };
        // No address observations after the boundary, even in a pure
        // comparison, return, pointer store, or unsupported derivation.
        let mut observer = false;
        stack_address::for_each_use::<true>(
            f,
            i,
            &addresses,
            |_| true,
            |_, _, ty| {
                observer |= ty.is_none();
            },
        );
        if observer {
            return false;
        }
        if let Some(key) = access {
            accesses.insert(i, key);
            if !fields.contains(&key) {
                fields.push(key);
            }
        }
    }
    if fields.is_empty() || fields.len() > 32 {
        return false;
    }
    let cfg = ControlFlowGraph::compute(f);
    if !cfg.preds(entry).is_empty() || cfg.reverse_postorder(f).len() != blocks.len() {
        return false;
    }
    let dom = DominatorTree::compute(f, &cfg);
    let loops = LoopInfo::compute(f, &cfg, &dom);
    let selected: Vec<_> = fields
        .iter()
        .copied()
        .filter(|&(s, o, t)| {
            captured.contains(&s)
                && !marked.contains(&s)
                && !fields.iter().any(|&(other, offset, ty)| {
                    other == s
                        && (offset, ty) != (o, t)
                        && o < offset + max_width(ty)
                        && offset < o + max_width(t)
                })
                && !suffix.iter().any(|&(_, i)| {
                    accesses.get(&i) == Some(&(s, o, t))
                        && matches!(f.inst_data(i), D::Load { .. })
                        && f.resolve(f.first_result(i)) != f.first_result(i)
                })
                && suffix.iter().any(|&(b, i)| {
                    loops.depth(b) > 0
                        && accesses.get(&i) == Some(&(s, o, t))
                        && matches!(f.inst_data(i), D::Load { .. })
                })
        })
        .take(8)
        .collect();
    if selected.is_empty() {
        return false;
    }
    // Read every field before rewriting any: `anchor` may be one of the accesses.
    let mut initial = Vec::with_capacity(selected.len());
    for &(slot, offset, ty) in &selected {
        let addr_inst = f.insert_inst(InsertPoint::Before(anchor), D::StackAddr { slot });
        let mut addr = f.first_result(addr_inst);
        if offset != 0 {
            let off = f.insert_inst(
                InsertPoint::Before(anchor),
                D::iconst(Type::I64, offset as i64),
            );
            let add = f.insert_inst(
                InsertPoint::Before(anchor),
                D::Binary {
                    op: BinaryOp::Ptradd,
                    args: [addr, f.first_result(off)],
                },
            );
            addr = f.first_result(add);
        }
        let init = f.insert_inst(
            InsertPoint::Before(anchor),
            D::Load {
                ty,
                addr,
                flags: MemoryFlags {
                    notrap: true,
                    ..MemoryFlags::default()
                },
            },
        );
        initial.push(f.first_result(init));
    }
    for (key, initial) in selected.into_iter().zip(initial) {
        let ty = key.2;
        let mut incoming = vec![None; f.num_blocks()];
        let mut outgoing = vec![None; f.num_blocks()];
        for &b in &blocks {
            incoming[b.index()] = Some(if b == entry {
                initial
            } else {
                f.append_block_param(b, ty)
            });
        }
        for &b in &blocks {
            let mut value = incoming[b.index()].unwrap();
            for &(owner, i) in &suffix {
                if owner != b || accesses.get(&i) != Some(&key) {
                    continue;
                }
                match *f.inst_data(i) {
                    D::Load { .. } => {
                        f.replace_all_uses(f.first_result(i), f.resolve(value));
                        f.remove_inst(i);
                    }
                    D::Store { value: v, .. } => {
                        value = f.resolve(v);
                        f.remove_inst(i);
                    }
                    _ => unreachable!(),
                }
            }
            outgoing[b.index()] = Some(value);
        }
        for &b in &blocks {
            let term = *f.block_insts(b).last().unwrap();
            for dest in f.inst_data_mut(term).branch_dests_mut() {
                dest.args.push(outgoing[b.index()].unwrap());
            }
        }
    }
    true
}
