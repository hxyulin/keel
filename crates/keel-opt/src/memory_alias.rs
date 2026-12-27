//! Function-local address facts, never IR/ABI metadata. Recompute after edits.
//!
//! Equal SSA base and index pairs share an opaque root. Literal i64 offsets
//! accumulate with checked signed addition. Addresses still wrap modulo 2^64
//! on both supported targets.
//! Disjointness compares circular byte footprints, not ordered signed intervals:
//! either footprint crossing address zero must still be checked for overlap.
//! No null, alignment, notrap, or global-pointer inequality facts are inferred.
//! Restrict is used only for an access pair involving a write, as required by
//! callers: read-only restricted pointers may alias. Both roots must retain
//! their definition-only entry contracts and have only recognized address uses.
//! Inlined/cloned parameters have no such entry contract; never synthesize one.
use crate::ir_match::int_const;
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{BinaryOp, Function, InstData, StackSlot, Type, Value, ValueDef};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Address {
    root: Value,
    offset: i64,
}

pub(crate) struct AliasInfo {
    pub(crate) has_nonvolatile_load: bool,
    addresses: FxHashMap<Value, Address>,
    restricted: FxHashSet<Value>,
}

impl AliasInfo {
    pub(crate) fn compute(func: &Function) -> Self {
        let mut info = Self {
            has_nonvolatile_load: false,
            addresses: FxHashMap::default(),
            restricted: FxHashSet::default(),
        };
        if let Some(entry) = func.entry_block() {
            for &index in &func.restrict_params {
                if let Some(&v) = func.block_params(entry).get(index as usize) {
                    info.restricted.insert(func.resolve(v));
                }
            }
        }
        // Code motion gives each block its own copy of a slot's address. The
        // first one stands for all of them, only as an identity.
        let mut slots = FxHashMap::default();
        for (_, inst) in func.layout_insts() {
            if let InstData::StackAddr { slot } = *func.inst_data(inst) {
                let value = func.first_result(inst);
                let root = *slots.entry(slot).or_insert(value);
                if root != value {
                    info.addresses.insert(value, Address { root, offset: 0 });
                }
            }
        }
        let mut path = Vec::new();
        let mut indexed = FxHashMap::default();
        // Walk back through definitions since layout need not follow use order.
        for (_, inst) in func.layout_insts() {
            match func.inst_data(inst) {
                InstData::Binary {
                    op: BinaryOp::Ptradd,
                    ..
                } => {
                    info.record(func, func.first_result(inst), &mut path, &mut indexed);
                }
                InstData::Load { flags, .. } if !flags.volatile => info.has_nonvolatile_load = true,
                _ => {}
            }
        }
        // Only restricted roots can lose their contract below.
        if info.restricted.is_empty() {
            return info;
        }
        for (_, inst) in func.layout_insts() {
            let data = func.inst_data(inst);
            data.for_each_operand(|v| {
                let v = func.resolve(v);
                let address = info.address(func, v);
                if !info.restricted.contains(&address.root) {
                    return;
                }
                let allowed = match data {
                    InstData::Load { addr, flags, .. } => {
                        !flags.volatile && func.resolve(*addr) == v
                    }
                    InstData::Store { addr, value, flags } => {
                        !flags.volatile && func.resolve(*addr) == v && func.resolve(*value) != v
                    }
                    InstData::Binary {
                        op: BinaryOp::Ptradd,
                        args,
                    } => {
                        func.resolve(args[0]) == v
                            && constant_offset(func, args[1]).is_some()
                            && info.address(func, func.first_result(inst)).root == address.root
                    }
                    _ => false,
                };
                if !allowed {
                    info.restricted.remove(&address.root);
                }
            });
        }
        info
    }

    fn record(
        &mut self,
        func: &Function,
        value: Value,
        path: &mut Vec<(Value, i64)>,
        indexed: &mut FxHashMap<[Value; 2], Value>,
    ) {
        let mut v = func.resolve(value);
        path.clear();
        // Every value visited so far is on `path`; short paths are searched
        // directly, and only a long chain pays for a set.
        let mut seen = FxHashSet::default();
        // Values outside the map are their own roots at offset zero.
        let mut base = loop {
            if let Some(&known) = self.addresses.get(&v) {
                break known;
            }
            let revisit = if path.len() < 16 {
                path.iter().any(|&(p, _)| p == v)
            } else {
                if seen.is_empty() {
                    seen.extend(path.iter().map(|&(p, _)| p));
                }
                !seen.insert(v)
            };
            if revisit {
                for &(v, _) in path.iter() {
                    self.addresses.insert(v, Address { root: v, offset: 0 });
                }
                return;
            }
            let next = match func.value_def(v) {
                ValueDef::Result(i, _) => match *func.inst_data(i) {
                    InstData::Binary {
                        op: BinaryOp::Ptradd,
                        args,
                    } => {
                        if let Some(n) = constant_offset(func, args[1]) {
                            Some((func.resolve(args[0]), n))
                        } else {
                            // Use the first result only as an identity, never as
                            // an operand. It need not dominate the other adds.
                            let root = *indexed.entry(args.map(|v| func.resolve(v))).or_insert(v);
                            let addr = Address { root, offset: 0 };
                            self.addresses.insert(v, addr);
                            break addr;
                        }
                    }
                    _ => None,
                },
                _ => None,
            };
            match next {
                Some((base, n)) => {
                    path.push((v, n));
                    v = base;
                }
                None => break Address { root: v, offset: 0 },
            }
        };
        for &(v, n) in path.iter().rev() {
            base = base
                .offset
                .checked_add(n)
                .map(|offset| Address {
                    root: base.root,
                    offset,
                })
                .unwrap_or(Address { root: v, offset: 0 });
            self.addresses.insert(v, base);
        }
    }

    pub(crate) fn address(&self, func: &Function, value: Value) -> Address {
        let value = func.resolve(value);
        self.addresses.get(&value).copied().unwrap_or(Address {
            root: value,
            offset: 0,
        })
    }

    /// Whether lifetime marker `marker` leaves the `bytes` at `addr` alone. An
    /// end leaves everything: an access after it is undefined. A start writes
    /// its whole slot, so it leaves an access alone when the access lies
    /// inside another fixed slot, or does not overlap its own.
    pub(crate) fn marker_keeps(
        &self,
        func: &Function,
        marker: keel_ir::Inst,
        addr: Value,
        bytes: u64,
    ) -> bool {
        if matches!(
            func.inst_data(marker),
            InstData::Intrinsic {
                id: keel_ir::Intrinsic::LifetimeEnd,
                ..
            }
        ) {
            return true;
        }
        let Some(slot) = func.lifetime_marker_slot(marker) else {
            return false;
        };
        if slot_containing(func, self.address(func, addr), bytes).is_some_and(|other| other != slot)
        {
            return true;
        }
        let InstData::Intrinsic { args, .. } = func.inst_data(marker) else {
            return false;
        };
        let size = u64::from(func.stack_slot(slot).size);
        !self.may_alias(func, args[0], size, addr, bytes)
    }

    /// Query two nonzero byte footprints, with at least one modifying access.
    /// Unknown bases alias; distinct roots require *both* eligible contracts,
    /// or accesses that lie inside two stack slots.
    /// Callers handle zero-sized operations and all call/lifetime/observable
    /// barriers separately. Footprints are modulo the supported 64-bit pointer
    /// width; widths and distances never use unchecked signed endpoint math.
    pub(crate) fn may_alias(
        &self,
        func: &Function,
        a: Value,
        a_bytes: u64,
        b: Value,
        b_bytes: u64,
    ) -> bool {
        if a_bytes == 0 || b_bytes == 0 {
            return true;
        }
        let a = self.address(func, a);
        let b = self.address(func, b);
        if a.root == b.root {
            let distance = (b.offset as u64).wrapping_sub(a.offset as u64);
            return distance < a_bytes || distance.wrapping_neg() < b_bytes;
        }
        if self.restricted.contains(&a.root) && self.restricted.contains(&b.root) {
            return false;
        }
        // Forwarding a pointer load can make two previously distinct roots
        // resolve to the same slot after the address table was built.
        match (
            slot_containing(func, a, a_bytes),
            slot_containing(func, b, b_bytes),
        ) {
            (Some(left), Some(right)) => left == right,
            _ => true,
        }
    }
}

/// The most bytes that an access of type `ty` covers. No target has pointers
/// of more than 64 bits.
pub(crate) fn footprint(ty: Type) -> u64 {
    u64::from(ty.bytes().unwrap_or(8))
}

/// The stack slot that holds all `bytes` at `address`.
fn slot_containing(func: &Function, address: Address, bytes: u64) -> Option<StackSlot> {
    let ValueDef::Result(def, 0) = func.value_def(func.resolve(address.root)) else {
        return None;
    };
    let InstData::StackAddr { slot } = *func.inst_data(def) else {
        return None;
    };
    let end = u64::try_from(address.offset).ok()?.checked_add(bytes)?;
    (end <= u64::from(func.stack_slot(slot).size)).then_some(slot)
}

fn constant_offset(func: &Function, v: Value) -> Option<i64> {
    int_const(func, v).filter(|_| func.value_type(func.resolve(v)) == Type::I64)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn circular_footprints_and_checked_paths() {
        let m = keel_ir::parse("func @f(ptr) {\nblock0(v0: ptr):\n v1 = iconst.i64 -4\n v2 = ptradd v0, v1\n v3 = iconst.i64 4\n v4 = ptradd v0, v3\n v5 = iconst.i64 9223372036854775807\n v6 = ptradd v0, v5\n v7 = ptradd v6, v3\n return\n}").unwrap();
        let f = &m.functions[0];
        let values: Vec<_> = f
            .layout_insts()
            .filter_map(|(_, i)| f.inst_results(i).first().copied())
            .collect();
        let root = f.block_params(f.entry_block().unwrap())[0];
        let a = AliasInfo::compute(f);
        assert!(a.may_alias(f, root, 8, values[1], 8)); // [-4,4) wraps
        assert!(!a.may_alias(f, root, 4, values[3], 4));
        assert!(a.may_alias(f, root, 8, values[6], 8)); // checked accumulation failed
        assert!(a.may_alias(f, root, 0, values[3], 4));
    }
}
