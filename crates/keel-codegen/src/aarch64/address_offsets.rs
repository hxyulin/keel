//! Fold constant address offsets into the loads and stores that use them.
//!
//! An access can name a base register and a constant, so an address computed
//! as a constant from another pointer needs no register of its own when only
//! accesses read it. This also holds for a chain of such steps, and for
//! accesses in other blocks: the base takes the place of the address, so one
//! value stays live where one was live before. An address that something else
//! also reads stays in a register, and its accesses use that register.
use keel_ir::fxhash::FxHashMap;
use keel_ir::{BinaryOp, EntityRef, Function, Inst, InstData, Type, Value, ValueDef};

use super::indexed_address::{memory_size, same_source};
use crate::cover::Cover;
use crate::select::Selection;

struct Access {
    inst: Inst,
    address: Value,
}

/// `base` plus a constant, computed by `inst`.
struct Step {
    inst: Inst,
    base: Value,
    offset: i64,
}

impl Step {
    /// The step that computes `value`, which must be resolved.
    fn of(func: &Function, value: Value) -> Option<Self> {
        let ValueDef::Result(inst, 0) = func.value_def(value) else {
            return None;
        };
        let InstData::Binary {
            op: BinaryOp::Ptradd,
            args: [base, offset],
        } = *func.inst_data(inst)
        else {
            return None;
        };
        if func.is_removed(inst) || func.value_type(func.resolve(offset)) != Type::I64 {
            return None;
        }
        Some(Self {
            inst,
            base: func.resolve(base),
            offset: crate::fold::iconst(func, offset)?,
        })
    }
}

/// Values that need a register, indexed by value.
struct Kept(Vec<bool>);

impl Kept {
    fn contains(&self, value: Value) -> bool {
        self.0[value.index()]
    }

    /// Keeps `value` alone. The base that its computation reads is not kept
    /// until [`Self::keep_bases`].
    fn mark(&mut self, value: Value) {
        self.0[value.index()] = true;
    }

    /// Keeps `value`, and the base that its computation then reads.
    fn insert(&mut self, func: &Function, mut value: Value) {
        while !std::mem::replace(&mut self.0[value.index()], true) {
            match Step::of(func, value) {
                Some(step) => value = step.base,
                None => break,
            }
        }
    }

    /// Keeps the base of every kept step. Each marked step comes up once, so
    /// a walk up from another one can end at it.
    fn keep_bases(&mut self, func: &Function, steps: &[(Value, Step)]) {
        for (value, step) in steps.iter().rev() {
            if self.contains(*value) {
                self.insert(func, step.base);
            }
        }
    }
}

/// Whether every access size in `sizes`, a sum of powers of two, encodes
/// `offset`: as an unscaled signed one, or as an unsigned multiple of the size.
fn encodable(offset: i64, sizes: u8) -> bool {
    // A multiple of the largest size is one of each. The smallest size has
    // the shortest reach.
    (-256..256).contains(&offset)
        || sizes == 0
        || offset >= 0
            && offset % (1 << sizes.ilog2()) == 0
            && offset >> sizes.trailing_zeros() < 4096
}

pub(crate) fn select(func: &Function, plan: &mut Selection) {
    if !plan.enabled(Cover::OffsetAddress) || func.attrs.optnone {
        return;
    }
    let mut accesses = Vec::new();
    for (_, inst) in func.layout_insts() {
        let (InstData::Load { addr, .. } | InstData::Store { addr, .. }) = *func.inst_data(inst)
        else {
            continue;
        };
        let address = func.resolve(addr);
        if let Some(step) = Step::of(func, address)
            && access_size(func, inst).is_some()
            && plan.is_free(inst)
            && same_source(func, step.inst, inst)
        {
            accesses.push(Access { inst, address });
        }
    }
    if accesses.is_empty() {
        return;
    }

    // The sizes of the accesses at each address.
    let mut sizes = vec![0u8; func.num_values()];
    for access in &accesses {
        sizes[access.address.index()] |= access_size(func, access.inst).unwrap_or(0);
    }
    let mut kept = Kept(vec![false; func.num_values()]);
    let mut steps = Vec::new();
    let mut folding = accesses.iter().map(|access| access.inst).peekable();
    for (_, inst) in func.layout_insts() {
        let data = func.inst_data(inst);
        if folding.next_if_eq(&inst).is_some() {
            if let InstData::Store { value, .. } = *data {
                kept.mark(func.resolve(value));
            }
            continue;
        }
        if let InstData::Binary {
            op: BinaryOp::Ptradd,
            ..
        } = data
        {
            let value = func.first_result(inst);
            if func.resolve(value) == value
                && plan.is_free(inst)
                && let Some(step) = Step::of(func, value)
            {
                if let Some(base) = Step::of(func, step.base)
                    && !same_source(func, base.inst, inst)
                {
                    kept.mark(step.base);
                }
                steps.push((value, step));
                continue;
            }
        }
        data.for_each_operand(|value| kept.mark(func.resolve(value)));
    }
    // Each case of an interpreter reads the same few pointers. Reading them
    // more often, in place of a sum, changes which of the loop's values the
    // allocator spills, and that costs more than the sums. There only the
    // accesses beside a step fold it.
    if crate::dispatch_tail::has_large_dense_switch(func) {
        for (_, step) in &steps {
            kept.mark(step.base);
        }
        for access in &accesses {
            if let Some(step) = Step::of(func, access.address)
                && func.inst_block(step.inst) != func.inst_block(access.inst)
            {
                kept.mark(access.address);
            }
        }
    }
    kept.keep_bases(func, &steps);

    // Each address as a constant from a value that stays in a register.
    let mut places = FxHashMap::<Value, (Value, i64)>::default();
    for &(value, Step { base, offset, .. }) in &steps {
        if kept.contains(value) {
            continue;
        }
        let sizes = sizes[value.index()];
        let place = match places.get(&base) {
            Some(&(root, outer)) if !kept.contains(base) => {
                outer.checked_add(offset).map(|total| (root, total))
            }
            _ => None,
        };
        let place = match place {
            Some((root, total)) if encodable(total, sizes) => (root, total),
            // Nearer bases reach further. This also keeps a base whose own
            // step comes later in the layout.
            _ if encodable(offset, sizes) => {
                kept.insert(func, base);
                (base, offset)
            }
            _ => {
                kept.insert(func, value);
                continue;
            }
        };
        places.insert(value, place);
    }

    for Access { inst, address } in accesses {
        if kept.contains(address) {
            continue;
        }
        let (base, offset) = places[&address];
        let mut operands = plan.operands(func, inst);
        let at = operands.iter().position(|&v| v == address);
        operands[at.expect("memory address")] = base;
        plan.set_operands(inst, operands);
        plan.addresses.insert(address, (base, offset));
    }
    for (value, step) in steps {
        if !kept.contains(value) {
            plan.claim(Cover::OffsetAddress, step.inst);
            plan.cover(step.inst);
        }
    }
}

fn access_size(func: &Function, inst: Inst) -> Option<u8> {
    let ty = match *func.inst_data(inst) {
        InstData::Load { ty, .. } => ty,
        InstData::Store { value, .. } => func.value_type(func.resolve(value)),
        _ => return None,
    };
    match memory_size(ty)? {
        size @ (1 | 2 | 4 | 8 | 16) => Some(size as u8),
        _ => None,
    }
}
