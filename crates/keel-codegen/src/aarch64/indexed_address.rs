//! Fold indexed addresses and shared constant offsets into ordinary AArch64
//! memory accesses.
//! Every use of a covered definition must be accounted for before allocation.
use crate::cover::Cover;
use crate::select::{IndexedAddress, Selection};
use keel_ir::dominators::ControlFlowGraph;
use keel_ir::fxhash::{FxHashMap as HashMap, FxHashSet as HashSet};
use keel_ir::{
    BinaryOp, Block, ConvertOp, EntityRef, Function, Inst, InstData, Type, Value, ValueDef,
};

#[derive(Clone, Copy)]
struct Access {
    inst: Inst,
    scale: u8,
}

struct Address {
    value: Value,
    /// The original consumer of the index, initially the pointer addition.
    /// Several addresses can share this instruction after folding a shift.
    index_user: Inst,
    recipe: IndexedAddress,
    accesses: Vec<Access>,
}

#[derive(Clone, Copy)]
enum IndexFold {
    Shift(u8),
    Extend(ConvertOp),
}

pub(crate) fn select(func: &Function, plan: &mut Selection, raw_uses: &[u8]) {
    let indexed = plan.enabled(Cover::IndexedAddress);
    let shared_offset = plan.enabled(Cover::OffsetAddress) && !func.attrs.optnone;
    let mut accesses = HashMap::<Value, Vec<Access>>::default();
    let mut offsets = HashMap::<Value, Vec<Access>>::default();
    for (_, inst) in func.layout_insts() {
        let (addr, ty) = match *func.inst_data(inst) {
            InstData::Load { addr, ty, .. } => (addr, ty),
            InstData::Store { addr, value, .. } => (addr, func.value_type(func.resolve(value))),
            _ => continue,
        };
        let Some(size @ (1 | 2 | 4 | 8 | 16)) = memory_size(ty) else {
            continue;
        };
        let addr = func.resolve(addr);
        let Some(address) = definition(func, addr) else {
            continue;
        };
        let InstData::Binary {
            op: BinaryOp::Ptradd,
            args: [_, offset],
        } = *func.inst_data(address)
        else {
            continue;
        };
        if func.value_type(func.resolve(offset)) != Type::I64 {
            continue;
        }
        let access = Access {
            inst,
            scale: size.ilog2() as u8,
        };
        match crate::fold::iconst(func, offset) {
            None if indexed => accesses.entry(addr).or_default().push(access),
            // Tree selection folds an address with one use. One with several
            // folds when each use is an access of its block that can encode
            // the offset: an unscaled signed one, or an unsigned multiple of
            // the access size. A use that is left out here fails the count
            // below.
            Some(offset)
                if shared_offset
                    && raw_uses[addr.index()] > 1
                    && func.inst_block(address) == func.inst_block(inst)
                    && same_source(func, address, inst)
                    && ((-256..256).contains(&offset)
                        || offset >= 0
                            && offset % i64::from(size) == 0
                            && offset / i64::from(size) < 4096) =>
            {
                offsets.entry(addr).or_default().push(access);
            }
            _ => {}
        }
    }
    if accesses.is_empty() && offsets.is_empty() {
        return;
    }

    // The shared selector's use counts saturate. Here even a fourth use can
    // distinguish an address used only by memory from one that escapes.
    let mut uses = vec![0usize; func.num_values()];
    let mut calls = Calls::default();
    for (block, inst) in func.layout_insts() {
        let data = func.inst_data(inst);
        if !data.is_lifetime_marker() {
            data.for_each_operand(|value| uses[func.resolve(value).index()] += 1);
        }
        // A symbol address can invoke the TLS getter. This selector has no
        // symbol table, so treat it as a barrier alongside explicit calls.
        if super::is_call(func, data)
            || matches!(
                data,
                InstData::SymbolAddr { .. } | InstData::InlineAsm { .. }
            )
        {
            calls
                .in_block
                .entry(block)
                .or_default()
                .push(func.inst_index(inst));
        }
    }

    for (value, accesses) in offsets {
        let Some(inst) = definition(func, value) else {
            continue;
        };
        let InstData::Binary {
            args: [base, offset],
            ..
        } = *func.inst_data(inst)
        else {
            continue;
        };
        if uses[value.index()] != accesses.len() || !plan.is_free(inst) {
            continue;
        }
        let base = func.resolve(base);
        let offset = crate::fold::iconst(func, offset).expect("constant offset");
        for Access { inst, .. } in accesses {
            let mut operands = plan.operands(func, inst);
            let at = operands.iter().position(|&v| v == value);
            operands[at.expect("memory address")] = base;
            plan.set_operands(inst, operands);
        }
        plan.addresses.insert(value, (base, offset));
        plan.claim(Cover::OffsetAddress, inst);
        plan.cover(inst);
    }

    let mut addresses = Vec::new();
    for (value, accesses) in accesses {
        let Some(inst) = definition(func, value) else {
            continue;
        };
        let InstData::Binary {
            args: [base, offset],
            ..
        } = *func.inst_data(inst)
        else {
            continue;
        };
        if uses[value.index()] != accesses.len()
            || !plan.is_free(inst)
            || !accesses.iter().all(|access| {
                same_source(func, inst, access.inst) && !calls.between(func, inst, access.inst)
            })
        {
            continue;
        }
        addresses.push(Address {
            value,
            index_user: inst,
            recipe: IndexedAddress {
                base: func.resolve(base),
                index: func.resolve(offset),
                shift: 0,
                displacement: 0,
                extend: None,
            },
            accesses,
        });
        plan.claim(Cover::IndexedAddress, inst);
        plan.cover(inst);
    }

    // A shared shift or extension can disappear when every consumer has
    // itself been folded. Rebuild the groups after shifts expose their inputs.
    for shifts in [true, false] {
        let mut groups = HashMap::<Value, Vec<usize>>::default();
        for (i, address) in addresses.iter().enumerate() {
            groups.entry(address.recipe.index).or_default().push(i);
        }
        for (value, group) in groups {
            let Some(inst) = definition(func, value).filter(|&inst| plan.is_free(inst)) else {
                continue;
            };
            let (arg, fold) = match *func.inst_data(inst) {
                InstData::Binary {
                    op: BinaryOp::Shl,
                    args: [arg, count],
                } if shifts => {
                    let Some(count) = crate::fold::iconst(func, count) else {
                        continue;
                    };
                    (arg, IndexFold::Shift((count & 63) as u8))
                }
                InstData::Convert {
                    op: op @ (ConvertOp::Sext | ConvertOp::Uext),
                    ty: Type::I64,
                    arg,
                } if !shifts && func.value_type(func.resolve(arg)) == Type::I32 => {
                    (arg, IndexFold::Extend(op))
                }
                _ => continue,
            };
            let consumers: HashSet<_> = group.iter().map(|&i| addresses[i].index_user).collect();
            if consumers.len() != uses[value.index()]
                || !group.iter().all(|&i| {
                    addresses[i].accesses.iter().all(|access| {
                        // The access keeps one register live in place of
                        // another, so a call in between costs nothing more.
                        !matches!(fold, IndexFold::Shift(amount) if amount != 0 && amount != access.scale)
                            && same_source(func, inst, access.inst)
                    })
                })
            {
                continue;
            }
            for i in group {
                let address = &mut addresses[i];
                address.index_user = inst;
                address.recipe.index = func.resolve(arg);
                match fold {
                    IndexFold::Shift(amount) => address.recipe.shift = amount,
                    IndexFold::Extend(op) => address.recipe.extend = Some(op == ConvertOp::Sext),
                }
            }
            plan.cover(inst);
        }
    }

    for address in addresses {
        let recipe = address.recipe;
        for Access { inst, .. } in address.accesses {
            let mut operands = plan.operands(func, inst);
            let at = operands
                .iter()
                .position(|&value| value == address.value)
                .expect("the memory access uses its address");
            operands.splice(at..=at, [recipe.base, recipe.index]);
            plan.set_operands(inst, operands);
        }
        plan.indexed_addresses.insert(address.value, recipe);
    }
}

fn definition(func: &Function, value: Value) -> Option<Inst> {
    match func.value_def(value) {
        ValueDef::Result(inst, 0) if !func.is_removed(inst) => Some(inst),
        _ => None,
    }
}

fn memory_size(ty: Type) -> Option<u32> {
    match ty {
        Type::Ptr => Some(8),
        Type::Vector(_) => ty.bytes(),
        _ => ty.bytes().filter(|&size| size <= 8),
    }
}

fn same_source(func: &Function, producer: Inst, access: Inst) -> bool {
    match (func.inst_loc(producer), func.inst_loc(access)) {
        (Some(_), None) => false,
        (Some(a), Some(b)) => a.file == b.file && a.line == b.line,
        _ => true,
    }
}

#[derive(Default)]
struct Calls {
    in_block: HashMap<Block, Vec<usize>>,
    cfg: Option<ControlFlowGraph>,
    clear_path: Option<(Block, Block)>,
}

impl Calls {
    /// Folding would keep two address leaves live across a call instead of one.
    fn between(&mut self, func: &Function, producer: Inst, access: Inst) -> bool {
        if self.in_block.is_empty() {
            return false;
        }
        let from = func.inst_block(producer);
        let to = func.inst_block(access);
        let start = func.inst_index(producer) + 1;
        let end = func.inst_index(access);
        let has_call = |block, start, end| {
            self.in_block.get(&block).is_some_and(|calls| {
                calls
                    .get(calls.partition_point(|&at| at < start))
                    .is_some_and(|&at| at < end)
            })
        };
        if from == to {
            return has_call(from, start, end);
        }
        if has_call(from, start, usize::MAX) || has_call(to, 0, end) {
            return true;
        }
        // Accesses arrive in layout order. Only the endpoint checks above
        // depend on the instruction positions within a repeated block pair.
        if self.clear_path == Some((from, to)) {
            return false;
        }

        // Walk backwards to the dominating definition. A backedge can
        // revisit the access block and make its suffix part of the live range.
        let cfg = self
            .cfg
            .get_or_insert_with(|| ControlFlowGraph::compute(func));
        let mut pending = cfg.preds(to).to_vec();
        let mut seen = HashSet::default();
        while let Some(block) = pending.pop() {
            if block != from && seen.insert(block) {
                if self.in_block.contains_key(&block) {
                    return true;
                }
                pending.extend_from_slice(cfg.preds(block));
            }
        }
        self.clear_path = Some((from, to));
        false
    }
}
