//! Copies an aggregate two words at a time when the copy cannot overlap.
//!
//! A front end copies an aggregate as load, store, load, store, one word
//! each. Loading the second word before the first store is valid only when
//! that store cannot change it, which the front end knew and the IR does not
//! say. This pass proves it again for places the function can tell apart,
//! and then loads before it stores, so that each side can be one pair.
//!
//! Four words go through two vector registers. Two words stay in general
//! registers: a pair of those is as small as one vector.
use std::borrow::Cow;

use keel_ir::{
    BinaryOp, EntityRef, Function, FunctionOptLevel, InsertPoint, Inst, InstData, MemoryFlags,
    Purpose, StackSlot, Type, Value, ValueDef, VectorType,
};

/// Memory that an address points into, and the byte offset from its start.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Place {
    root: Root,
    offset: i64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Root {
    /// A slot of this frame. No pointer the caller passed leads to it.
    Slot(StackSlot),
    /// A by-value parameter: the function's own copy, of this many bytes.
    Copy(Value, u64),
    /// Another pointer that the caller passed.
    Passed(Value),
}

impl Place {
    /// The place `addr` names, through constant offsets only.
    pub(super) fn of(func: &Function, addr: Value) -> Option<Self> {
        let mut value = func.resolve(addr);
        let mut offset = 0i64;
        loop {
            let root = match func.value_def(value) {
                ValueDef::Param(block, index) if Some(block) == func.entry_block() => {
                    match &func.sig.params.get(index as usize)?.purpose {
                        Purpose::ByVal(layout) => Root::Copy(value, layout.size()),
                        Purpose::Normal | Purpose::Sret(_) => Root::Passed(value),
                    }
                }
                ValueDef::Result(inst, 0) => match *func.inst_data(inst) {
                    InstData::StackAddr { slot } => Root::Slot(slot),
                    InstData::Binary {
                        op: BinaryOp::Ptradd,
                        args: [base, step],
                    } => {
                        offset = offset.checked_add(crate::fold::iconst(func, step)?)?;
                        value = func.resolve(base);
                        continue;
                    }
                    _ => return None,
                },
                _ => return None,
            };
            return Some(Self { root, offset });
        }
    }

    /// The place `bytes` further on, if its offset is one.
    fn after(self, bytes: i64) -> Option<Self> {
        Some(Self {
            offset: self.offset.checked_add(bytes)?,
            ..self
        })
    }

    /// Whether `bytes` at this place and `bytes` at `other` share no byte.
    /// An end that is no offset proves nothing: such an access wraps around
    /// the address space, and may reach any other one.
    pub(super) fn apart(self, func: &Function, other: Self, bytes: i64) -> bool {
        let (Some(end), Some(other_end)) = (self.after(bytes), other.after(bytes)) else {
            return false;
        };
        if self.root == other.root {
            return end.offset <= other.offset || other_end.offset <= self.offset;
        }
        // An access counts as a slot's or a copy's only inside it. Memory
        // of this call is no part of what a passed pointer names.
        let inside = |place: Self, end: Self| {
            let size = match place.root {
                Root::Slot(slot) => u64::from(func.stack_slot(slot).size),
                Root::Copy(_, size) => size,
                Root::Passed(_) => return None,
            };
            Some(place.offset >= 0 && end.offset as u64 <= size)
        };
        match (inside(self, end), inside(other, other_end)) {
            (Some(first), Some(second)) => first && second,
            (Some(inside), None) | (None, Some(inside)) => inside,
            (None, None) => false,
        }
    }
}

/// One word of a copy: a load and the store of its only use.
#[derive(Clone, Copy)]
struct Step {
    load: Inst,
    store: Inst,
    from: Value,
    to: Value,
    flags: [MemoryFlags; 2],
}

/// Whether a fault of the access may be reported in another order.
fn movable(flags: MemoryFlags) -> bool {
    !flags.volatile && (flags.notrap || flags.trap_ub)
}

/// The flags of one access that covers two accesses in a row.
fn both(first: MemoryFlags, second: MemoryFlags) -> MemoryFlags {
    MemoryFlags {
        notrap: first.notrap && second.notrap,
        trap_ub: first.trap_ub || second.trap_ub,
        ..first
    }
}

/// Address arithmetic between two steps, which reads and writes no memory.
fn address_part(func: &Function, inst: Inst) -> bool {
    matches!(
        func.inst_data(inst),
        InstData::Iconst { .. }
            | InstData::StackAddr { .. }
            | InstData::Binary {
                op: BinaryOp::Ptradd,
                ..
            }
    )
}

/// The step that starts at `list[at]`, and the index after its store.
fn step(func: &Function, uses: &[u8], list: &[Inst], at: usize) -> Option<(Step, usize)> {
    let load = *list.get(at)?;
    let InstData::Load {
        ty: Type::I64,
        addr: from,
        flags,
    } = *func.inst_data(load)
    else {
        return None;
    };
    let value = func.first_result(load);
    let mut next = at + 1;
    while list.get(next).is_some_and(|&i| address_part(func, i)) {
        next += 1;
    }
    let store = *list.get(next)?;
    let InstData::Store {
        value: stored,
        addr: to,
        flags: store_flags,
    } = *func.inst_data(store)
    else {
        return None;
    };
    (func.resolve(stored) == value
        && uses[value.index()] == 1
        && movable(flags)
        && movable(store_flags)
        && func.inst_loc(load).is_none()
        && func.inst_loc(store).is_none())
    .then_some((
        Step {
            load,
            store,
            from,
            to,
            flags: [flags, store_flags],
        },
        next + 1,
    ))
}

/// Regroups each run of word copies between places that are apart. The
/// loads of up to four words come first and their stores follow, so that
/// each side can be one paired access: of two vectors for four words, and of
/// two general registers for two.
pub(super) fn widen(func: Cow<'_, Function>, enabled: bool) -> Cow<'_, Function> {
    let skipped = |level| matches!(level, Some(FunctionOptLevel::None | FunctionOptLevel::Fast));
    if !enabled || keel_ir::FunctionPolicy::resolve(&func.attrs).map_or(true, |p| skipped(p.level))
    {
        return func;
    }
    let mut uses = None;
    let mut runs: Vec<Vec<Step>> = Vec::new();
    for block in func.blocks() {
        let list = func.block_insts(block);
        let mut at = 0;
        while at < list.len() {
            if !matches!(
                func.inst_data(list[at]),
                InstData::Load { ty: Type::I64, .. }
            ) {
                at += 1;
                continue;
            }
            let uses = uses.get_or_insert_with(|| crate::fold::use_counts(&func));
            let Some((first, mut next)) = step(&func, uses, list, at) else {
                at += 1;
                continue;
            };
            let places = (Place::of(&func, first.from)).zip(Place::of(&func, first.to));
            let Some((from, to)) = places else {
                at = next;
                continue;
            };
            let mut run = vec![first];
            loop {
                let mut start = next;
                while list.get(start).is_some_and(|&i| address_part(&func, i)) {
                    start += 1;
                }
                let bytes = 8 * run.len() as i64;
                let Some((more, after)) = step(&func, uses, list, start) else {
                    break;
                };
                let next_places = from.after(bytes).zip(to.after(bytes));
                if next_places.is_none()
                    || (Place::of(&func, more.from)).zip(Place::of(&func, more.to)) != next_places
                {
                    break;
                }
                run.push(more);
                next = after;
            }
            // Whole vectors only, and only if no store of the run changes a
            // word that a later load of the run reads.
            run.truncate(run.len() & !1);
            if !run.is_empty() && from.apart(&func, to, 8 * run.len() as i64) {
                runs.push(run);
            }
            at = next;
        }
    }
    if runs.is_empty() {
        return func;
    }
    let mut output = func.into_owned();
    // Operands of lifetime markers are not in `uses`, so their values stay.
    let mut uses = uses.unwrap_or_default();
    for (_, inst) in output.layout_insts() {
        let data = output.inst_data(inst);
        if data.is_lifetime_marker() {
            data.for_each_operand(|value| {
                uses[output.resolve(value).index()] = crate::fold::MAX_USES;
            });
        }
    }
    let ty = Type::Vector(VectorType::I8x16);
    for run in runs {
        for unit in run.chunks(4) {
            if let [first, second] = unit {
                pair_words(&mut output, &mut uses, first, second);
                continue;
            }
            let at = InsertPoint::Before(unit[unit.len() - 1].store);
            let loaded: Vec<Value> = unit
                .chunks(2)
                .map(|pair| {
                    let flags = both(pair[0].flags[0], pair[1].flags[0]);
                    let addr = pair[0].from;
                    let load = output.insert_inst(at, InstData::Load { ty, addr, flags });
                    output.first_result(load)
                })
                .collect();
            for (pair, value) in unit.chunks(2).zip(loaded) {
                let flags = both(pair[0].flags[1], pair[1].flags[1]);
                let addr = pair[0].to;
                output.insert_inst(at, InstData::Store { value, addr, flags });
            }
            for step in unit {
                output.remove_inst(step.store);
                output.remove_inst(step.load);
            }
            // The second word of each vector has no access of its own now.
            for pair in unit.chunks(2) {
                release(&mut output, &mut uses, pair[1].from);
                release(&mut output, &mut uses, pair[1].to);
            }
        }
    }
    Cow::Owned(output)
}

/// Regroups a copy of two words as two word loads, then their two stores.
/// Pairing makes each side one `ldp` or `stp` of x registers.
fn pair_words(func: &mut Function, uses: &mut [u8], first: &Step, second: &Step) {
    let at = InsertPoint::Before(second.store);
    let from = beside(func, uses, at, first.from, second.from);
    let to = beside(func, uses, at, first.to, second.to);
    let [low, high] = [
        (first.from, first.flags[0]),
        (from.unwrap_or(second.from), second.flags[0]),
    ]
    .map(|(addr, flags)| {
        let ty = Type::I64;
        let load = func.insert_inst(at, InstData::Load { ty, addr, flags });
        func.first_result(load)
    });
    for (value, addr, flags) in [
        (low, first.to, first.flags[1]),
        (high, to.unwrap_or(second.to), second.flags[1]),
    ] {
        func.insert_inst(at, InstData::Store { value, addr, flags });
    }
    for step in [first, second] {
        func.remove_inst(step.store);
        func.remove_inst(step.load);
    }
    for (new, old) in [(from, second.from), (to, second.to)] {
        if new.is_some() {
            release(func, uses, old);
        }
    }
}

/// A new address for the word after `first`, in place of `second`, where a
/// pair could not form with `second`. None where it can.
///
/// A pair needs both addresses as offsets from one base. An address with
/// another use stays in a register of its own, and so does the one that the
/// other is computed from.
fn beside(
    func: &mut Function,
    uses: &mut [u8],
    at: InsertPoint,
    first: Value,
    second: Value,
) -> Option<Value> {
    let parts = |value| match func.value_def(value) {
        ValueDef::Result(inst, 0) => match *func.inst_data(inst) {
            InstData::Binary {
                op: BinaryOp::Ptradd,
                args: [base, offset],
            } => Some((func.resolve(base), crate::fold::iconst(func, offset)?)),
            _ => None,
        },
        _ => None,
    };
    let (first, second) = (func.resolve(first), func.resolve(second));
    let shared = uses[second.index()] > 1;
    let (base, offset) = match (parts(second)?, parts(first)) {
        // Only the copy uses `first`: neither address needs a register.
        ((base, _), Some((root, offset)))
            if base == first
                && !shared
                && uses[first.index()] == 2
                && (-512..=504).contains(&offset) =>
        {
            (root, offset + 8)
        }
        (address, _) if shared => address,
        _ => return None,
    };
    let offset = func.insert_inst(at, InstData::iconst(Type::I64, offset));
    let args = [base, func.first_result(offset)];
    let op = BinaryOp::Ptradd;
    let address = func.insert_inst(at, InstData::Binary { op, args });
    let count = &mut uses[base.index()];
    *count = (*count + 1).min(crate::fold::MAX_USES);
    Some(func.first_result(address))
}

/// Takes one use from `value`, and removes the offset arithmetic that
/// computed it when that was its last use. Selection would otherwise emit
/// an address that nothing reads.
fn release(func: &mut Function, uses: &mut [u8], value: Value) {
    let value = func.resolve(value);
    let count = &mut uses[value.index()];
    if *count == crate::fold::MAX_USES {
        return;
    }
    *count -= 1;
    if *count != 0 {
        return;
    }
    let ValueDef::Result(inst, 0) = func.value_def(value) else {
        return;
    };
    match *func.inst_data(inst) {
        InstData::Iconst { .. } => func.remove_inst(inst),
        InstData::Binary {
            op: BinaryOp::Ptradd,
            args,
        } => {
            func.remove_inst(inst);
            args.into_iter().for_each(|arg| release(func, uses, arg));
        }
        _ => {}
    }
}

/// Whether the vector loads `first` and `second`, or the stores of two loaded
/// vectors, belong to a copy between places that are apart. Such a copy
/// never reads what it has just stored.
pub(super) fn apart_copy(func: &Function, first: Inst, second: Inst) -> bool {
    let list = func.block_insts(func.inst_block(first));
    let source = |store: Inst| {
        let InstData::Store { value, addr, .. } = *func.inst_data(store) else {
            return None;
        };
        let ValueDef::Result(load, 0) = func.value_def(func.resolve(value)) else {
            return None;
        };
        let InstData::Load { addr: from, .. } = *func.inst_data(load) else {
            return None;
        };
        Some((load, Place::of(func, from)?, Place::of(func, addr)?))
    };
    // The stores of two paired loads come next.
    let stores: Vec<Inst> = match func.inst_data(first) {
        InstData::Store { .. } => vec![first, second],
        _ => {
            let after = func.inst_index(second) + 1;
            let stores = list[after..]
                .iter()
                .copied()
                .filter(|&i| !address_part(func, i))
                .take(2);
            stores.collect()
        }
    };
    let copies: Vec<_> = stores.iter().filter_map(|&store| source(store)).collect();
    let loads = [first, second];
    copies.len() == 2
        && (matches!(func.inst_data(first), InstData::Store { .. })
            || copies.iter().map(|c| c.0).eq(loads))
        && copies
            .iter()
            .all(|&(_, from, _)| copies.iter().all(|&(_, _, to)| from.apart(func, to, 16)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn widened(source: &str) -> String {
        let mut module = keel_ir::parse(source).unwrap_or_else(|e| panic!("{e:?}"));
        keel_ir::verify_module(&module).unwrap();
        let output = widen(Cow::Borrowed(&module.functions[0]), true).into_owned();
        module.functions[0] = output;
        keel_ir::verify_module(&module).unwrap();
        module.functions[0].to_string()
    }

    /// Copies `words` from `from` to `to`, in values numbered from `base`.
    fn copy(from: &str, to: &str, words: std::ops::Range<i64>, flags: &str, base: usize) -> String {
        let mut body = String::new();
        for (index, word) in words.enumerate() {
            let v = base + 4 * index;
            body += &format!(
                " v{v} = iconst.i64 {}\n v{} = ptradd {from}, v{v}\n v{} = ptradd {to}, v{v}\n v{} = load.i64 {flags} v{}\n store {flags} v{}, v{}\n",
                8 * word,
                v + 1,
                v + 2,
                v + 3,
                v + 1,
                v + 3,
                v + 2
            );
        }
        body
    }

    fn count(text: &str, what: &str) -> usize {
        text.matches(what).count()
    }

    /// The loads (`l`) and stores (`s`) of the function, in order.
    fn order(text: &str) -> String {
        text.lines()
            .filter_map(|line| match line {
                _ if line.contains("load.") => Some('l'),
                _ if line.contains("store ") => Some('s'),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_copy_between_a_result_and_a_by_value_argument_takes_pairs() {
        let text = widened(&format!(
            "func @f(ptr sret [6 x i64], ptr byval [6 x i64]) cc(c) {{\nblock0(v0: ptr, v1: ptr):\n{} return\n}}",
            copy("v1", "v0", 0..6, "trap_ub", 10)
        ));
        // Four words as two vectors, then the last two as words.
        assert_eq!(count(&text, "load.i8x16"), 2, "{text}");
        assert_eq!(count(&text, "load.i64"), 2, "{text}");
        assert_eq!(order(&text), "llssllss", "{text}");
    }

    #[test]
    fn an_odd_word_and_accesses_past_the_copy_stay() {
        // Five words: two vectors and one word.
        let text = widened(&format!(
            "func @f(ptr sret [5 x i64], ptr byval [5 x i64]) cc(c) {{\nblock0(v0: ptr, v1: ptr):\n{} return\n}}",
            copy("v1", "v0", 0..5, "trap_ub", 10)
        ));
        assert_eq!(count(&text, "load.i8x16"), 2, "{text}");
        assert_eq!(count(&text, "load.i64"), 1, "{text}");
        // The last word is outside the caller's copy, so nothing says that
        // it is apart from the result.
        let text = widened(&format!(
            "func @f(ptr sret [6 x i64], ptr byval [5 x i64]) cc(c) {{\nblock0(v0: ptr, v1: ptr):\n{} return\n}}",
            copy("v1", "v0", 0..6, "trap_ub", 10)
        ));
        assert_eq!(count(&text, "load.i8x16"), 0, "{text}");
    }

    #[test]
    fn pointers_that_may_overlap_keep_their_order() {
        for (signature, flags) in [
            // Two pointers from the caller.
            ("ptr, ptr", "trap_ub"),
            // A result is the caller's memory, as is any other pointer.
            ("ptr sret [6 x i64], ptr", "trap_ub"),
            // A fault must stay where it was, and so must a volatile access.
            ("ptr sret [6 x i64], ptr byval [6 x i64]", ""),
            ("ptr sret [6 x i64], ptr byval [6 x i64]", "volatile"),
        ] {
            let text = widened(&format!(
                "func @f({signature}) cc(c) {{\nblock0(v0: ptr, v1: ptr):\n{} return\n}}",
                copy("v1", "v0", 0..6, flags, 10)
            ));
            assert_eq!(order(&text), "lslslslslsls", "{signature} {flags}\n{text}");
        }
    }

    #[test]
    fn one_object_is_copied_only_onto_other_words() {
        let slot = |from: i64, to: i64| {
            let mut body = String::new();
            for index in 0..2 {
                let v = 10 + 6 * index;
                body += &format!(
                    " v{v} = iconst.i64 {}\n v{} = ptradd v1, v{v}\n v{} = iconst.i64 {}\n v{} = ptradd v1, v{}\n v{} = load.i64 notrap v{}\n store notrap v{}, v{}\n",
                    from + 8 * index,
                    v + 1,
                    v + 2,
                    to + 8 * index,
                    v + 3,
                    v + 2,
                    v + 4,
                    v + 1,
                    v + 4,
                    v + 3
                );
            }
            order(&widened(&format!(
                "func @f(ptr) cc(c) {{\n ss0 = stack_slot 48, align 8\nblock0(v0: ptr):\n v1 = stack_addr ss0\n{body} store notrap v1, v0\n return\n}}"
            )))
        };
        // Moving the words up by one makes the first store write the second
        // word before its load.
        assert_eq!(slot(0, 8), "lslss");
        assert_eq!(slot(0, 16), "llsss");
        assert_eq!(slot(32, 0), "llsss");
    }

    #[test]
    fn a_word_that_is_read_again_keeps_its_load() {
        // The second word is also stored past the copy, so its load has two
        // uses and no regrouped load can replace it.
        let text = widened(&format!(
            "func @f(ptr sret [3 x i64], ptr byval [2 x i64]) cc(c) {{\nblock0(v0: ptr, v1: ptr):\n{} v30 = iconst.i64 16\n v31 = ptradd v0, v30\n store trap_ub v17, v31\n return\n}}",
            copy("v1", "v0", 0..2, "trap_ub", 10)
        ));
        assert_eq!(order(&text), "lslss", "{text}");
    }

    #[test]
    fn a_copy_that_ends_past_the_largest_offset_keeps_its_order() {
        // Two words from `from` to `to`, both offsets from one pointer.
        let copied = |from: i64, to: i64| {
            let mut body = String::new();
            for index in 0..2 {
                let v = 10 + 6 * index;
                body += &format!(
                    " v{v} = iconst.i64 {}\n v{} = ptradd v0, v{v}\n v{} = iconst.i64 {}\n v{} = ptradd v0, v{}\n v{} = load.i64 trap_ub v{}\n store trap_ub v{}, v{}\n",
                    from + 8 * index,
                    v + 1,
                    v + 2,
                    to + 8 * index,
                    v + 3,
                    v + 2,
                    v + 4,
                    v + 1,
                    v + 4,
                    v + 3
                );
            }
            let text = widened(&format!(
                "func @f(ptr) cc(c) {{\nblock0(v0: ptr):\n{body} return\n}}"
            ));
            order(&text)
        };
        // The second range ends at the largest offset.
        assert_eq!(copied(i64::MAX - 32, i64::MAX - 16), "llss");
        // One byte further, the end of a range is no offset: the sum that
        // would compare it with the other range wraps.
        assert_eq!(copied(i64::MAX - 31, i64::MAX - 15), "lsls");
        assert_eq!(copied(i64::MAX - 15, i64::MAX - 31), "lsls");
        // These words overlap by four bytes, so the second load must see
        // the first store.
        assert_eq!(copied(i64::MAX - 15, i64::MAX - 11), "lsls");
    }

    #[test]
    fn the_second_word_is_addressed_from_the_base_of_the_first() {
        // An array element of two words: the second word's address is an
        // offset from the first one's, which is an offset from the slot.
        let element = |offset: i64, extra: &str| {
            widened(&format!(
                "func @f(ptr) cc(c) {{
 ss0 = stack_slot 1024, align 8
block0(v0: ptr):
 v1 = stack_addr ss0
 v2 = iconst.i64 {offset}
 v3 = ptradd v1, v2
 v4 = iconst.i64 8
 v5 = load.i64 trap_ub v0
 store trap_ub v5, v3
 v6 = ptradd v0, v4
 v7 = ptradd v3, v4
 v8 = load.i64 trap_ub v6
 store trap_ub v8, v7
{extra} return
}}"
            ))
        };
        let text = element(16, "");
        assert_eq!(order(&text), "llss", "{text}");
        // 16 and 24 from the slot, and 8 from the argument.
        assert_eq!(count(&text, "ptradd"), 3, "{text}");
        assert!(text.contains("iconst.i64 24"), "{text}");
        // A pair cannot reach the first offset, so it stays in a register
        // and the second word is addressed from it.
        let text = element(512, "");
        assert_eq!(order(&text), "llss", "{text}");
        assert!(!text.contains("iconst.i64 520"), "{text}");
        // The second address has another use. The copy takes its own, which
        // folds into the store.
        let text = element(16, " store trap_ub v7, v0\n");
        assert_eq!(order(&text), "llsss", "{text}");
        assert_eq!(count(&text, "ptradd"), 4, "{text}");
    }

    #[test]
    fn a_slot_is_apart_from_every_passed_pointer() {
        let text = widened(&format!(
            "func @f(ptr, ptr) cc(c) {{\n ss0 = stack_slot 32, align 8\nblock0(v0: ptr, v1: ptr):\n v2 = stack_addr ss0\n{}{} return\n}}",
            copy("v0", "v2", 0..4, "trap_ub", 10),
            copy("v2", "v1", 0..4, "trap_ub", 40),
        ));
        assert_eq!(count(&text, "load.i8x16"), 4, "{text}");
        // Only the first word of each vector keeps its address.
        assert_eq!(count(&text, "ptradd"), 8, "{text}");
        assert_eq!(count(&text, "iconst"), 4, "{text}");
    }
}
