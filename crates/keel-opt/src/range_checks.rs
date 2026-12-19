//! Merge two tests of one value against constants into one test.
//!
//! The values that pass a comparison with a constant form one interval on the
//! circle of the type's bit patterns. When both tests must pass and their
//! intervals meet in one interval, `x - low <= size` decides both. This covers
//! `c >= 'A' && c <= 'Z'`, its negation and the like.
//!
//! When either test is enough and their intervals differ in one bit, as the
//! two cases of a letter do, one test ignores that bit.
//!
//! The tests are successive branches that share an exit, or comparisons that
//! `and` or `or` joins. Between two branches that merge there may be others
//! with the same exit, as in `letter || digit || underscore`.
use crate::ir_match::int_bits;
use crate::scratch::Scratch;
use keel_ir::{
    BinaryOp, Block, BlockCall, ConvertOp, EntityRef, Function, InsertPoint, Inst, InstData, IntCC,
    Type, Value, ValueDef,
};

/// Branches that one test is compared with, and comparisons in one join.
const CHAIN: usize = 8;

/// `len` consecutive bit patterns from `start`, wrapping at the type's width.
/// Never empty and never the whole circle.
#[derive(Clone, Copy)]
struct Interval {
    start: u128,
    len: u128,
}

pub(crate) fn run(f: &mut Function) -> bool {
    let mut changed = fold_guarded_casts(f);
    changed |= merge_joins(f);
    let mut edges = Scratch::filled(f.num_blocks(), 0u32);
    for block in f.blocks() {
        if let Some(&term) = f.block_insts(block).last() {
            for dest in f.inst_data(term).branch_dests() {
                edges[dest.block.index()] += 1;
            }
        }
    }
    let mut blocks: Scratch<Block> = Scratch::new();
    blocks.extend(f.blocks());
    // Later tests first, so that an earlier one meets them already merged.
    for &head in blocks.iter().rev() {
        while let Some(second) = merge(f, head, &edges) {
            // The edge from `second` to the shared exit is gone.
            edges[second.exit.index()] -= 1;
            edges[second.block.index()] = 0;
            f.remove_block(second.block);
            changed = true;
        }
    }
    if changed {
        crate::dce::run(f);
    }
    changed
}

/// A unique incoming guard such as `index < uext(last_byte) + 1` can
/// prove that narrowing the index and extending it again loses no bits.
/// Keep this late so early loop transforms still see the iterator's guard.
pub(crate) fn fold_guarded_casts(f: &mut Function) -> bool {
    if !remove_lossless_casts(f) {
        return false;
    }
    // Folding the panic test can also simplify a select that supplies the
    // narrowed array index. Check that newly exposed round trip once.
    if crate::branch_facts::run(f) {
        remove_lossless_casts(f);
    }
    crate::dce::run(f);
    true
}

fn remove_lossless_casts(f: &mut Function) -> bool {
    let mut folds = Vec::new();
    for (block, inst) in f.layout_insts() {
        let InstData::Convert {
            op: ConvertOp::Uext,
            ty,
            arg,
        } = *f.inst_data(inst)
        else {
            continue;
        };
        let Some(original) = converted(f, f.resolve(arg), &[ConvertOp::Trunc]) else {
            continue;
        };
        if f.value_type(original) == ty
            && f.resolve(f.first_result(inst)) == f.first_result(inst)
            && let Some(limit) = size(f.value_type(arg))
            && let Some((_, high)) = crate::branch_facts::unsigned_at(f, block, original)
            && u128::from(high) < limit
        {
            folds.push((inst, original));
        }
    }
    if folds.is_empty() {
        return false;
    }
    for (inst, original) in folds {
        f.replace_all_uses(f.first_result(inst), original);
        f.remove_inst(inst);
    }
    true
}

/// Merge comparisons of one value that a tree of `and` or of `or` joins.
fn merge_joins(f: &mut Function) -> bool {
    // Two tests meet in a join whose sides are each a test or a smaller join.
    let is_side = |op: BinaryOp, v: Value| {
        let v = f.resolve(v);
        f.value_type(v) == Type::I8
            && match f.value_def(v) {
                ValueDef::Result(i, 0) => match *f.inst_data(i) {
                    InstData::Icmp { args, .. } => int_bits(f, args[1]).is_some(),
                    InstData::Binary { op: same, .. } => same == op,
                    _ => false,
                },
                _ => false,
            }
    };
    let is_join = |&(_, i): &(Block, Inst)| {
        matches!(
            *f.inst_data(i),
            InstData::Binary { op: op @ (BinaryOp::And | BinaryOp::Or), args }
                if args.iter().all(|&v| is_side(op, v))
        )
    };
    let mut joins: Scratch<Inst> = Scratch::new();
    joins.extend(f.layout_insts().filter(is_join).map(|(_, i)| i));
    if joins.is_empty() {
        return false;
    }
    let mut uses = Scratch::filled(f.num_values(), 0u32);
    for (_, i) in f.layout_insts() {
        f.inst_data(i).for_each_operand(|v| {
            uses[f.resolve(v).index()] += 1;
        });
    }
    let mut changed = false;
    // The root of a tree comes after its parts in most layouts.
    for &root in joins.iter().rev() {
        changed |= merge_join(f, root, &mut uses);
    }
    changed
}

/// `uses` counts the operands that read each value. The result of a join that
/// was taken apart has none, and neither has one that nothing reads.
fn merge_join(f: &mut Function, root: Inst, uses: &mut [u32]) -> bool {
    let InstData::Binary { op, args } = *f.inst_data(root) else {
        return false;
    };
    let result = f.first_result(root);
    // A value that an earlier merge made has no count.
    let count = |uses: &[u32], value: Value| uses.get(value.index()).copied();
    if f.resolve(result) != result || count(uses, result) == Some(0) {
        return false;
    }
    // Comparisons, and other values that the tree joins.
    let (mut tests, mut rest, mut inner) = (Vec::new(), Vec::new(), Vec::new());
    let mut pending = vec![args[1], args[0]];
    while let Some(value) = pending.pop() {
        if tests.len() + rest.len() + pending.len() >= CHAIN {
            return false;
        }
        let value = f.resolve(value);
        let own = count(uses, value) == Some(1);
        match f.value_def(value) {
            ValueDef::Result(i, 0) if own => match *f.inst_data(i) {
                InstData::Binary { op: same, args } if same == op => {
                    inner.push(value);
                    pending.extend([args[1], args[0]]);
                }
                InstData::Icmp { .. } => match test(f, value) {
                    Some(test) => tests.push((value, test)),
                    None => rest.push(value),
                },
                _ => rest.push(value),
            },
            _ => rest.push(value),
        }
    }
    let mut changed = false;
    let mut at = 0;
    while at < tests.len() {
        let found = (at + 1..tests.len()).find_map(|other| {
            let [a, b] = [&tests[at].1, &tests[other].1];
            let merged = match op {
                BinaryOp::Or => either(f, a, b),
                _ => both(f, [(a, 0), (b, 0)]),
            };
            merged.map(|merged| (other, merged))
        });
        let Some((other, merged)) = found else {
            at += 1;
            continue;
        };
        changed = true;
        tests.remove(other);
        let value = merged.emit(f, root);
        match test(f, value) {
            // The result may merge again.
            Some(test) => tests[at] = (value, test),
            None => {
                tests.remove(at);
                rest.push(value);
            }
        }
    }
    if !changed {
        return false;
    }
    for value in inner {
        uses[value.index()] = 0;
    }
    let mut values = tests.iter().map(|&(value, _)| value).chain(rest);
    let mut joined = values.next().expect("a merged test");
    for value in values {
        joined = f.ins(InsertPoint::Before(root)).binary(op, joined, value);
    }
    f.replace_all_uses(result, joined);
    f.remove_inst(root);
    true
}

struct Merged {
    block: Block,
    exit: Block,
}

/// Merge `head`'s branch with a later branch that tests the same value and
/// shares an exit with it. Every branch between them must have that exit too.
/// A value then takes the exit whichever of the tests sends it there first.
fn merge(f: &mut Function, head: Block, edges: &[u32]) -> Option<Merged> {
    let &term = f.block_insts(head).last()?;
    let InstData::Brif { cond, dests } = f.inst_data(term) else {
        return None;
    };
    let (first, dests) = (test(f, *cond)?, dests.clone());
    for taken in 0..2 {
        let exit = &dests[1 - taken];
        // The last branch of the chain and its edge that stays in the chain.
        let (mut from, mut edge) = (term, taken);
        for _ in 0..CHAIN {
            let next = &f.inst_data(from).branch_dests()[edge];
            let block = next.block;
            if edges[block.index()] != 1
                || block == head
                || !next.args.is_empty()
                || Some(block) == f.entry_block()
            {
                break;
            }
            let Some((&last, body)) = f.block_insts(block).split_last() else {
                break;
            };
            if !body.iter().all(|&i| movable(f, i)) {
                break;
            }
            let InstData::Brif { cond, dests: inner } = f.inst_data(last) else {
                break;
            };
            let Some(out) = (0..2).find(|&i| same_call(f, &inner[i], exit)) else {
                break;
            };
            if inner[1 - out].block == block || exit.block == block {
                break;
            }
            let found =
                test(f, *cond).and_then(|second| both(f, [(&first, taken), (&second, 1 - out)]));
            let Some(mut merged) = found else {
                (from, edge) = (last, 1 - out);
                continue;
            };
            if from != term {
                // The later test may compute its sum after `term`.
                merged.sums[1] = None;
            }
            let through = inner[1 - out].clone();
            let exit = exit.clone();
            let exit_block = exit.block;
            let body = body.to_vec();
            for i in body {
                f.move_inst(i, InsertPoint::Before(from));
            }
            let stay = if from == term {
                through
            } else {
                f.replace_branch_dest(from, edge, through);
                dests[taken].clone()
            };
            let (cond, inverted) = merged.emit_branch(f, term);
            let mut dests = Box::new([stay, exit]);
            if inverted {
                dests.swap(0, 1);
            }
            f.replace_inst(term, InstData::Brif { cond, dests });
            return Some(Merged {
                block,
                exit: exit_block,
            });
        }
    }
    None
}

/// One comparison that decides two tests.
struct Union {
    value: Value,
    /// A bit of `value` that the comparison ignores.
    ignored: Option<u128>,
    /// What the rest of `value` is compared with.
    set: Interval,
    /// The tests hold when the comparison does not.
    inverted: bool,
    /// Sums that the tests compute, with the constant that each adds.
    sums: [Option<(Value, u128)>; 2],
}

/// The comparison that holds when both tests do. A test counts as held when a
/// branch on it takes the given edge.
fn both(f: &Function, [(first, taken), (second, then)]: [(&Test, usize); 2]) -> Option<Union> {
    // C promotes a byte to `int` before it tests it. Two such tests can
    // share only the byte.
    let (value, a, b, sums) = if first.value == second.value {
        (first.value, first.set, second.set, [first.sum, second.sum])
    } else {
        let (value, a) = narrow(f, first.value, first.set)?;
        let (other, b) = narrow(f, second.value, second.set)?;
        if other != value {
            return None;
        }
        (value, a, b, [None; 2])
    };
    let circle = size(f.value_type(value))?;
    let pass = |set: Interval, edge| if edge == 0 { set } else { inverse(set, circle) };
    let (a, b) = (pass(a, taken), pass(b, then));
    let (ignored, set) = match intersect(a, b, circle) {
        Some(both) => (None, both),
        None => {
            let (bit, failing) = one_bit_apart(inverse(a, circle), inverse(b, circle))?;
            (Some(bit), failing)
        }
    };
    Some(Union {
        value,
        ignored,
        set,
        inverted: ignored.is_some(),
        sums,
    })
}

/// The comparison that holds when at least one of the tests does.
fn either(f: &Function, first: &Test, second: &Test) -> Option<Union> {
    let union = both(f, [(first, 1), (second, 1)])?;
    Some(Union {
        inverted: !union.inverted,
        ..union
    })
}

impl Union {
    /// Emit the comparison before `at`.
    fn emit(mut self, f: &mut Function, at: Inst) -> Value {
        if self.inverted {
            let circle = size(f.value_type(self.value)).expect("a tested type");
            self.set = inverse(self.set, circle);
            self.inverted = false;
        }
        self.emit_branch(f, at).0
    }

    /// Emit the comparison before `at` and return whether it is inverted.
    fn emit_branch(mut self, f: &mut Function, at: Inst) -> (Value, bool) {
        let ty = f.value_type(self.value);
        let circle = size(ty).expect("a tested type");
        if let Some(bit) = self.ignored {
            let mask = !(bit as i64);
            let mask = f.ins(InsertPoint::Before(at)).iconst(ty, mask);
            self.value = f
                .ins(InsertPoint::Before(at))
                .binary(BinaryOp::And, self.value, mask);
        } else if bound(self.set, circle).is_none()
            && let Some((sum, _)) = self
                .sums
                .into_iter()
                .flatten()
                .find(|&(_, offset)| (self.set.start + offset).is_multiple_of(circle))
        {
            // The test needs a subtraction, and the range starts where a
            // tested sum is zero. That sum can have other uses, as the digit
            // of `c - '0'` has: compare it rather than subtract again.
            (self.value, self.set.start) = (sum, 0);
        }
        (contains(f, at, self.value, self.set), self.inverted)
    }
}

fn movable(f: &Function, i: Inst) -> bool {
    matches!(
        f.inst_data(i),
        InstData::Iconst { .. }
            | InstData::Icmp { .. }
            | InstData::Binary {
                op: BinaryOp::Iadd | BinaryOp::Isub,
                ..
            }
            | InstData::Convert {
                op: ConvertOp::Trunc | ConvertOp::Uext | ConvertOp::Sext,
                ..
            }
    ) && f.resolve(f.first_result(i)) == f.first_result(i)
}

/// `value` as a base plus a constant modulo `circle`, when it adds a constant
/// to the base or subtracts one from it.
fn sum(f: &Function, value: Value, circle: u128) -> Option<(Value, u128)> {
    let ValueDef::Result(i, 0) = f.value_def(value) else {
        return None;
    };
    let InstData::Binary {
        op,
        args: [base, k],
    } = *f.inst_data(i)
    else {
        return None;
    };
    let k = int_bits(f, k)? % circle;
    match op {
        BinaryOp::Iadd => Some((f.resolve(base), k)),
        BinaryOp::Isub => Some((f.resolve(base), (circle - k) % circle)),
        _ => None,
    }
}

/// The operand of the conversion that defines `value`, when it is one of `ops`.
fn converted(f: &Function, value: Value, ops: &[ConvertOp]) -> Option<Value> {
    let ValueDef::Result(i, 0) = f.value_def(value) else {
        return None;
    };
    match *f.inst_data(i) {
        InstData::Convert { op, arg, .. } if ops.contains(&op) => Some(f.resolve(arg)),
        _ => None,
    }
}

/// The test of a zero extension as a test of the narrow value that it
/// extends: `set` holds the extension when `value` is in the result. The
/// narrow value may be the low bits of a wide sum, as in `(u8)(c - 'a')`
/// after the promotion of `c`.
fn narrow(f: &Function, value: Value, set: Interval) -> Option<(Value, Interval)> {
    let small = converted(f, value, &[ConvertOp::Uext])?;
    let (circle, patterns) = (size(f.value_type(value))?, size(f.value_type(small))?);
    let low = Interval {
        start: 0,
        len: patterns,
    };
    let set = intersect(low, set, circle).filter(|set| set.len < patterns)?;
    let Some(wide) = converted(f, small, &[ConvertOp::Trunc]) else {
        return Some((small, set));
    };
    let (base, offset) = sum(f, wide, size(f.value_type(wide))?)?;
    let base = converted(f, base, &[ConvertOp::Uext, ConvertOp::Sext])?;
    let start = (set.start + patterns - offset % patterns) % patterns;
    (f.value_type(base) == f.value_type(small)).then_some((base, Interval { start, ..set }))
}

/// The number of bit patterns of an integer type of at most 64 bits.
fn size(ty: Type) -> Option<u128> {
    matches!(ty, Type::I8 | Type::I16 | Type::I32 | Type::I64)
        .then(|| 1 << (8 * ty.bytes().unwrap()))
}

/// A comparison of a value with a constant.
#[derive(Clone, Copy)]
struct Test {
    /// The compared value, without the constant that it adds or subtracts.
    value: Value,
    /// The values for which the comparison holds.
    set: Interval,
    /// The compared value and what it adds to `value`, when it is such a sum.
    sum: Option<(Value, u128)>,
}

/// The test that decides whether `cond` is zero.
fn test(f: &Function, cond: Value) -> Option<Test> {
    let cond = f.resolve(cond);
    let (value, set, sum) = if let ValueDef::Result(i, 0) = f.value_def(cond)
        && let InstData::Icmp { cond: cc, args } = *f.inst_data(i)
    {
        let k = int_bits(f, args[1])?;
        let circle = size(f.value_type(args[0]))?;
        let set = interval(cc, k, circle)?;
        let value = f.resolve(args[0]);
        // A range test may subtract the range's start first.
        if let Some((base, offset)) = sum(f, value, circle) {
            let start = (set.start + circle - offset) % circle;
            (base, Interval { start, ..set }, Some((value, offset)))
        } else {
            (value, set, None)
        }
    } else {
        // The branch tests the value itself for zero.
        let set = interval(IntCC::Ne, 0, size(f.value_type(cond))?)?;
        (cond, set, None)
    };
    Some(Test { value, set, sum })
}

/// Recover the bounds of the original value after merging two tests
/// into an offset comparison. A wrapping set has no single unsigned range.
pub(crate) fn offset_bounds(
    f: &Function,
    cond: Value,
    taken: bool,
    value: Value,
) -> Option<(u64, u64)> {
    let test = test(f, cond)?;
    if test.sum.is_none() || test.value != f.resolve(value) {
        return None;
    }
    let circle = size(f.value_type(test.value))?;
    let set = if taken {
        test.set
    } else {
        inverse(test.set, circle)
    };
    let end = set.start + set.len - 1;
    (end < circle).then_some((set.start as u64, end as u64))
}

/// The values `x` for which `x cc k` holds.
fn interval(cc: IntCC, k: u128, circle: u128) -> Option<Interval> {
    let sign = circle / 2;
    let (start, len) = match cc {
        IntCC::Eq => (k, 1),
        IntCC::Ult => (0, k),
        IntCC::Ule => (0, k + 1),
        IntCC::Slt => (sign, k ^ sign),
        IntCC::Sle => (sign, (k ^ sign) + 1),
        IntCC::Ne | IntCC::Ugt | IntCC::Uge | IntCC::Sgt | IntCC::Sge => {
            return interval(cc.inverted(), k, circle).map(|set| inverse(set, circle));
        }
    };
    (len != 0 && len != circle).then_some(Interval { start, len })
}

fn inverse(set: Interval, circle: u128) -> Interval {
    Interval {
        start: (set.start + set.len) % circle,
        len: circle - set.len,
    }
}

fn intersect(a: Interval, b: Interval, circle: u128) -> Option<Interval> {
    // Measure from the start of `a`. Only `b` can wrap then.
    let start = (b.start + circle - a.start) % circle;
    let end = start + b.len;
    let upper = a.len.min(end).saturating_sub(start);
    let lower = a.len.min(end.saturating_sub(circle));
    let (start, len) = match (lower, upper) {
        (0, 0) => return None,
        (0, len) => (start, len),
        (len, 0) => (0, len),
        _ => return None,
    };
    Some(Interval {
        start: (a.start + start) % circle,
        len,
    })
}

/// The bit in which the values of `a` and `b` differ, and the interval without
/// it.
fn one_bit_apart(a: Interval, b: Interval) -> Option<(u128, Interval)> {
    let bit = a.start ^ b.start;
    let start = a.start & !bit;
    // No value may carry into the bit.
    (a.len == b.len && bit.is_power_of_two() && start % (2 * bit) + a.len <= bit)
        .then_some((bit, Interval { start, len: a.len }))
}

/// The comparison with one constant that holds for the values of `set` and
/// for no others, if there is one.
fn bound(set: Interval, circle: u128) -> Option<(IntCC, u128)> {
    let last = (set.start + set.len - 1) % circle;
    Some(if set.len == 1 {
        (IntCC::Eq, last)
    } else if set.len == circle - 1 {
        (IntCC::Ne, (last + 1) % circle)
    } else if set.start == 0 {
        (IntCC::Ule, last)
    } else if last == circle - 1 {
        (IntCC::Uge, set.start)
    } else if set.start == circle / 2 {
        (IntCC::Sle, last)
    } else if last == circle / 2 - 1 {
        (IntCC::Sge, set.start)
    } else {
        return None;
    })
}

/// Test whether `value` is in `set` with at most one addition.
fn contains(f: &mut Function, at: Inst, value: Value, set: Interval) -> Value {
    let ty = f.value_type(value);
    let circle = size(ty).expect("a tested type");
    let (value, cc, bound) = match bound(set, circle) {
        Some((cc, bound)) => (value, cc, bound),
        None => {
            let offset = (circle - set.start) as i64;
            let offset = f.ins(InsertPoint::Before(at)).iconst(ty, offset);
            let moved = f
                .ins(InsertPoint::Before(at))
                .binary(BinaryOp::Iadd, value, offset);
            (moved, IntCC::Ule, set.len - 1)
        }
    };
    let bound = f.ins(InsertPoint::Before(at)).iconst(ty, bound as i64);
    f.ins(InsertPoint::Before(at)).icmp(cc, value, bound)
}

/// Whether two edges reach one block with equal arguments. Code motion leaves
/// each block its own copy of a constant argument.
fn same_call(f: &Function, a: &BlockCall, b: &BlockCall) -> bool {
    a.block == b.block
        && a.args.iter().zip(&b.args).all(|(&a, &b)| {
            f.resolve(a) == f.resolve(b)
                || f.value_type(a) == f.value_type(b)
                    && int_bits(f, a).is_some_and(|bits| int_bits(f, b) == Some(bits))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_ir_interp::{Interpreter, Outcome, Val};

    const LIMITS: [i8; 8] = [-128, -127, -1, 0, 1, 65, 126, 127];

    #[test]
    fn merged_tests_agree_at_every_boundary() {
        use IntCC::*;
        let conditions = [Eq, Ne, Slt, Sle, Sgt, Sge, Ult, Ule, Ugt, Uge];
        let mut merged = 0;
        for (a, b) in conditions
            .into_iter()
            .flat_map(|a| conditions.map(|b| (a, b)))
        {
            for (j, k) in LIMITS
                .into_iter()
                .flat_map(|j| [-128, 0, 65, 127].map(|k| (j, k)))
            {
                // The second edge order also covers `x a j || x b k`.
                for (first, second) in [
                    ("block1, block3(v9)", "block2, block3(v8)"),
                    ("block3(v9), block1", "block3(v8), block2"),
                    ("block1, block3(v9)", "block3(v8), block2"),
                ] {
                    let source = format!(
                        "func @run(i8) -> i32 {{
                        block0(v0: i8):
                            v1 = iconst.i8 {j}
                            v2 = icmp.{a} v0, v1
                            v9 = iconst.i32 7
                            brif v2, {first}
                        block1:
                            v3 = iconst.i8 {k}
                            v4 = icmp.{b} v0, v3
                            v8 = iconst.i32 7
                            brif v4, {second}
                        block2:
                            v5 = iconst.i32 5
                            return v5
                        block3(v6: i32):
                            return v6
                        }}"
                    );
                    let before = keel_ir::parse(&source).unwrap();
                    let mut after = before.clone();
                    if !run(&mut after.functions[0]) {
                        continue;
                    }
                    merged += 1;
                    keel_ir::verify_module(&after).unwrap();
                    for x in LIMITS.into_iter().chain([2, 64, 66]) {
                        let [old, new] = [&before, &after]
                            .map(|m| Interpreter::new(m).call("run", &[Val::I8(x as _)]));
                        assert!(matches!(old, Outcome::Return(_)));
                        assert_eq!(old, new, "{x} in {source}");
                    }
                }
            }
        }
        assert!(merged > 4000, "{merged}");
    }

    #[test]
    fn ranges_that_differ_in_one_bit_share_a_test() {
        // The two starts, their common length, and whether one test is enough.
        for (a, b, len, merges) in [
            (b'a', b'A', 26, true),
            (b'A', b'a', 26, true),
            (b'A', b'a', 31, true),
            // Adjacent ranges are one interval.
            (b'A', b'a', 32, true),
            // Some values carry into the bit.
            (b'Z', b'z', 10, false),
            (b'!', b'$', 1, false),
            (b'(', b'*', 1, true),
            (0x00, 0x80, 127, true),
            (0xf0, 0x70, 15, true),
            (b'A', b'q', 10, false),
        ] {
            // `x + -start` and `x - start`, the second being what
            // `x.wrapping_sub(start) < len` is in the IR.
            for ((first, second), subtract) in [
                ("block3(v9), block1", "block3(v8), block2"),
                ("block3(v9), block1", "block2, block3(v8)"),
            ]
            .into_iter()
            .flat_map(|edges| [(edges, false), (edges, true)])
            {
                let inverted = second.starts_with("block2");
                let (op, start) = if subtract {
                    ("isub", [a as i8, b as i8])
                } else {
                    ("iadd", [a.wrapping_neg() as i8, b.wrapping_neg() as i8])
                };
                let source = format!(
                    "func @run(i8) -> i32 {{
                    block0(v0: i8):
                        v1 = iconst.i8 {}
                        v2 = {op} v0, v1
                        v3 = iconst.i8 {len}
                        v4 = icmp.ult v2, v3
                        v9 = iconst.i32 7
                        brif v4, {first}
                    block1:
                        v5 = iconst.i8 {}
                        v6 = {op} v0, v5
                        v7 = icmp.{} v6, v3
                        v8 = iconst.i32 7
                        brif v7, {second}
                    block2:
                        v10 = iconst.i32 5
                        return v10
                    block3(v11: i32):
                        return v11
                    }}",
                    start[0],
                    start[1],
                    if inverted { "uge" } else { "ult" },
                );
                let before = keel_ir::parse(&source).unwrap();
                let mut after = before.clone();
                assert_eq!(run(&mut after.functions[0]), merges, "{source}");
                keel_ir::verify_module(&after).unwrap();
                for x in i8::MIN..=i8::MAX {
                    let [old, new] = [&before, &after]
                        .map(|m| Interpreter::new(m).call("run", &[Val::I8(x as _)]));
                    assert!(matches!(old, Outcome::Return(_)));
                    assert_eq!(old, new, "{x} in {source}");
                }
            }
        }
    }

    /// `(u8)(c - 'a') < 26 || (u8)(c - 'A') < 26` as C computes it: the byte
    /// is promoted, the difference narrowed and promoted again.
    const PROMOTED: &str = "func @run(i8) -> i32 {
        block0(v0: i8):
            v1 = uext.i32 v0
            v2 = iconst.i32 97
            v3 = isub v1, v2
            v4 = trunc.i8 v3
            v5 = uext.i32 v4
            v6 = iconst.i32 26
            v7 = icmp.slt v5, v6
            brif v7, block3, block1
        block1:
            v8 = iconst.i32 65
            v9 = isub v1, v8
            v10 = trunc.i8 v9
            v11 = uext.i32 v10
            v12 = icmp.slt v11, v6
            brif v12, block3, block2
        block2:
            v13 = iconst.i32 5
            return v13
        block3:
            v14 = iconst.i32 7
            return v14
        }";

    #[test]
    fn promoted_bytes_share_a_test_of_the_byte() {
        for (from, to, merges) in [
            ("", "", true),
            // The low bits of a sign extension are the byte too.
            ("v1 = uext.i32 v0", "v1 = sext.i32 v0", true),
            // A plain test of the promoted byte joins a narrowed one.
            (
                "v9 = isub v1, v8\n            v10 = trunc.i8 v9\n            v11 = uext.i32 v10\n            v12 = icmp.slt v11, v6",
                "v15 = iconst.i32 123\n            v12 = icmp.eq v1, v15",
                true,
            ),
            // 300 is no byte, so that test never passes and is not a range.
            (
                "v9 = isub v1, v8\n            v10 = trunc.i8 v9\n            v11 = uext.i32 v10\n            v12 = icmp.slt v11, v6",
                "v15 = iconst.i32 300\n            v12 = icmp.eq v1, v15",
                false,
            ),
            // Every byte is below 256.
            ("v6 = iconst.i32 26", "v6 = iconst.i32 256", false),
            // `(signed char)(c - 'a') < 26` also holds for the differences
            // from 128, so it does not test the byte for a range of 26.
            ("v5 = uext.i32 v4", "v5 = sext.i32 v4", false),
            // Sixteen bits of the difference depend on more than the byte's
            // own extension when the test keeps them all.
            ("v10 = trunc.i8 v9", "v10 = trunc.i16 v9", false),
            // The second test is of another byte.
            (
                "v9 = isub v1, v8",
                "v16 = iconst.i8 1\n            v17 = iadd v0, v16\n            v18 = uext.i32 v17\n            v9 = isub v18, v8",
                false,
            ),
        ] {
            let source = PROMOTED.replacen(from, to, 1);
            let before = keel_ir::parse(&source).unwrap();
            let mut after = before.clone();
            assert_eq!(run(&mut after.functions[0]), merges, "{to}");
            keel_ir::verify_module(&after).unwrap();
            for x in i8::MIN..=i8::MAX {
                let [old, new] =
                    [&before, &after].map(|m| Interpreter::new(m).call("run", &[Val::I8(x as _)]));
                assert!(matches!(old, Outcome::Return(_)));
                assert_eq!(old, new, "{x} in {source}");
            }
        }
        // Tests of one promoted value keep their width: only tests that
        // share nothing but the byte go to it.
        let mut module = keel_ir::parse(PROMOTED).unwrap();
        assert!(run(&mut module.functions[0]));
        let text = module.to_string();
        assert!(
            text.contains("and v0,") && !text.contains("brif v12"),
            "{text}"
        );
    }

    #[test]
    fn a_test_that_every_byte_passes_is_not_narrowed() {
        // Both tests hold for every byte, through different wide values. As
        // tests of the byte they would be whole circles, which an interval
        // cannot be. Their complements would be empty and start at 128 and
        // at 0, one bit apart.
        let source = "func @run(i8) -> i32 {
        block0(v0: i8):
            v1 = uext.i32 v0
            v2 = iconst.i32 128
            v3 = isub v1, v2
            v4 = trunc.i8 v3
            v5 = uext.i32 v4
            v6 = iconst.i32 256
            v7 = icmp.ult v5, v6
            brif v7, block1, block3
        block1:
            v8 = uext.i64 v0
            v9 = iconst.i64 256
            v10 = icmp.ult v8, v9
            brif v10, block2, block3
        block2:
            v11 = iconst.i32 5
            return v11
        block3:
            v12 = iconst.i32 7
            return v12
        }";
        let before = keel_ir::parse(source).unwrap();
        let mut after = before.clone();
        assert!(!run(&mut after.functions[0]));
        assert_eq!(before.to_string(), after.to_string());
    }

    #[test]
    fn narrowed_tests_compare_the_byte_and_not_a_wide_sum() {
        // Two tests of one byte through different wide values: `c < 141` and
        // `c - 97 < 103`. The first compares a 32-bit sum that adds 159,
        // which is -97 only modulo 256. The merged range starts at 97, but
        // that sum is not the byte's distance from 97.
        let source = "func @run(i8) -> i32 {
        block0(v0: i8):
            v1 = uext.i32 v0
            v2 = iconst.i32 159
            v3 = iadd v1, v2
            v4 = iconst.i32 300
            v5 = icmp.ult v3, v4
            brif v5, block1, block3
        block1:
            v6 = uext.i64 v0
            v7 = iconst.i64 97
            v8 = isub v6, v7
            v9 = iconst.i64 103
            v10 = icmp.ult v8, v9
            brif v10, block2, block3
        block2:
            v11 = iconst.i32 5
            return v11
        block3:
            v12 = iconst.i32 7
            return v12
        }";
        let before = keel_ir::parse(source).unwrap();
        let mut after = before.clone();
        assert!(run(&mut after.functions[0]));
        keel_ir::verify_module(&after).unwrap();
        for x in i8::MIN..=i8::MAX {
            let [old, new] =
                [&before, &after].map(|m| Interpreter::new(m).call("run", &[Val::I8(x as _)]));
            assert!(matches!(old, Outcome::Return(_)));
            assert_eq!(old, new, "{x} in {after}");
        }
    }

    #[test]
    fn a_difference_with_other_uses_is_compared_itself() {
        // `d = c - '0'; if (d >= 0 && d <= 9) return d;`
        let source = "func @run(i8) -> i32 {
        block0(v0: i8):
            v1 = iconst.i8 48
            v2 = isub v0, v1
            v3 = iconst.i8 0
            v4 = icmp.sge v2, v3
            brif v4, block1, block3
        block1:
            v5 = iconst.i8 9
            v6 = icmp.sle v2, v5
            brif v6, block2, block3
        block2:
            v7 = sext.i32 v2
            return v7
        block3:
            v8 = iconst.i32 -1
            return v8
        }";
        let before = keel_ir::parse(source).unwrap();
        let mut after = before.clone();
        assert!(run(&mut after.functions[0]));
        keel_ir::verify_module(&after).unwrap();
        let text = after.to_string();
        assert!(
            text.contains("icmp.ule v2,") && !text.contains("iadd"),
            "{text}"
        );
        for x in i8::MIN..=i8::MAX {
            let [old, new] =
                [&before, &after].map(|m| Interpreter::new(m).call("run", &[Val::I8(x as _)]));
            assert_eq!(old, new, "{x}");
        }
        // A range that starts elsewhere needs its own subtraction.
        let shifted = source.replace("v3 = iconst.i8 0", "v3 = iconst.i8 1");
        let mut module = keel_ir::parse(&shifted).unwrap();
        assert!(run(&mut module.functions[0]));
        assert!(module.to_string().contains("iadd v0,"), "{module}");
        // `d >= 0 && d <= 79` is `c >= '0'`. One comparison of the byte
        // decides that range without a subtraction, so the difference is
        // left alone although the range starts where it is zero.
        let bounded = source.replace("v5 = iconst.i8 9", "v5 = iconst.i8 79");
        let before = keel_ir::parse(&bounded).unwrap();
        let mut after = before.clone();
        assert!(run(&mut after.functions[0]));
        keel_ir::verify_module(&after).unwrap();
        let text = after.to_string();
        assert!(
            text.contains("icmp.sge v0,") && !text.contains("icmp.ule v2,"),
            "{text}"
        );
        for x in i8::MIN..=i8::MAX {
            let [old, new] =
                [&before, &after].map(|m| Interpreter::new(m).call("run", &[Val::I8(x as _)]));
            assert_eq!(old, new, "{x}");
        }
    }

    #[test]
    fn other_values_or_exits_stay_separate() {
        let source = "func @run(i32, i32) -> i32 {
        block0(v0: i32, v1: i32):
            v2 = iconst.i32 48
            v3 = icmp.sge v0, v2
            brif v3, block1, block3
        block1:
            v4 = iconst.i32 57
            v5 = icmp.sle v0, v4
            brif v5, block2, block3
        block2:
            return v0
        block3:
            return v1
        }";
        for (from, to, merges) in [
            ("", "", true),
            // Another value, another exit, a division that only runs in range.
            ("icmp.sle v0, v4", "icmp.sle v1, v4", false),
            ("block2, block3", "block2, block2", false),
            ("v5 = ", "v9 = sdiv v0, v1\n v5 = ", false),
        ] {
            let mut module = keel_ir::parse(&source.replacen(from, to, 1)).unwrap();
            assert_eq!(run(&mut module.functions[0]), merges, "{to}");
            keel_ir::verify_module(&module).unwrap();
        }
        // One exit that gets another constant from each test.
        for (second, merges) in [(7, true), (8, false)] {
            let source = format!(
                "func @run(i32) -> i32 {{
                block0(v0: i32):
                    v1 = iconst.i32 48
                    v2 = iconst.i32 7
                    v3 = icmp.sge v0, v1
                    brif v3, block1, block3(v2)
                block1:
                    v4 = iconst.i32 57
                    v5 = iconst.i32 {second}
                    v6 = icmp.sle v0, v4
                    brif v6, block2, block3(v5)
                block2:
                    return v0
                block3(v7: i32):
                    return v7
                }}"
            );
            let mut module = keel_ir::parse(&source).unwrap();
            assert_eq!(run(&mut module.functions[0]), merges, "{second}");
            keel_ir::verify_module(&module).unwrap();
        }
    }

    #[test]
    fn i64_half_circle_range_does_not_overflow_bound() {
        // Unsigned interval [1, 2^63]: len = 2^63 = 1u128 << 63.
        let source = "func @run(i64) -> i32 {
        block0(v0: i64):
            v1 = iconst.i64 1
            v2 = icmp.uge v0, v1
            brif v2, block1, block3
        block1:
            v3 = iconst.i64 -9223372036854775808
            v4 = icmp.ule v0, v3
            brif v4, block2, block3
        block2:
            v5 = iconst.i32 1
            return v5
        block3:
            v6 = iconst.i32 0
            return v6
        }";
        let before = keel_ir::parse(source).unwrap();
        let mut after = before.clone();
        assert!(run(&mut after.functions[0]));
        keel_ir::verify_module(&after).unwrap();
        for x in [
            0u64,
            1,
            2,
            (1u64 << 63) - 1,
            1u64 << 63,
            (1u64 << 63) + 1,
            u64::MAX,
        ] {
            let [old, new] =
                [&before, &after].map(|m| Interpreter::new(m).call("run", &[Val::I64(x)]));
            assert_eq!(old, new, "x={x:#x}");
        }
    }

    /// Runs `source` before and after the pass on every value of `inputs`.
    fn agrees(source: &str, inputs: impl IntoIterator<Item = Vec<Val>>) -> (bool, String) {
        let before = keel_ir::parse(source).unwrap();
        keel_ir::verify_module(&before).unwrap();
        let mut after = before.clone();
        let changed = run(&mut after.functions[0]);
        keel_ir::verify_module(&after).unwrap();
        for input in inputs {
            let [old, new] = [&before, &after].map(|m| Interpreter::new(m).call("run", &input));
            assert!(matches!(old, Outcome::Return(_)));
            assert_eq!(old, new, "{input:?} in {source}\n{after}");
        }
        (changed, after.to_string())
    }

    #[test]
    fn joined_comparisons_agree_for_every_byte() {
        use IntCC::*;
        let conditions = [Eq, Ne, Slt, Sle, Sgt, Sge, Ult, Ule, Ugt, Uge];
        let mut merged = 0;
        for (op, a, b) in ["and", "or"].into_iter().flat_map(|op| {
            conditions
                .into_iter()
                .flat_map(move |a| conditions.map(move |b| (op, a, b)))
        }) {
            for (j, k) in [-128, -1, 0, 1, 65, 127]
                .into_iter()
                .flat_map(|j| [-128, 0, 33, 97, 127].map(|k| (j, k)))
            {
                let source = format!(
                    "func @run(i8) -> i8 {{
                    block0(v0: i8):
                        v1 = iconst.i8 {j}
                        v2 = icmp.{a} v0, v1
                        v3 = iconst.i8 {k}
                        v4 = icmp.{b} v0, v3
                        v5 = {op} v2, v4
                        return v5
                    }}"
                );
                let (changed, after) = agrees(&source, (0..=255).map(|x| vec![Val::I8(x)]));
                if changed {
                    merged += 1;
                    assert_eq!(after.matches("icmp").count(), 1, "{after}");
                }
            }
        }
        assert!(merged > 3000, "{merged}");
    }

    #[test]
    fn joined_ranges_agree_at_the_bounds_of_every_width() {
        let mut merged = 0;
        for (ty, bits) in [("i8", 8), ("i16", 16), ("i32", 32), ("i64", 64)] {
            let signed = |x: u64| (x << (64 - bits)) as i64 >> (64 - bits);
            let max = u64::MAX >> (64 - bits);
            let sign = 1u64 << (bits - 1);
            // The start and the length of two ranges. Some wrap at zero, some
            // at the sign, and some have a partner one bit away.
            for (starts, len) in [
                ([0x41, 0x61], 26),
                ([0x41, 0x61], 32),
                ([0x41, 0x62], 26),
                ([0x30, 0x3a], 10),
                ([0x30, 0x35], 10),
                ([0x30, 0x3b], 10),
                ([0x5f, 0x7f], 1),
                ([max - 4, 0], 5),
                ([max - 4, 5], 10),
                ([sign - 8, sign], 8),
                ([sign - 8, sign + 8], 16),
                ([0, sign], 7),
                ([max - 15, sign - 16], 16),
                ([1, max], sign - 1),
            ] {
                for (op, cond) in [("or", "ult"), ("and", "uge")] {
                    let [a, b] = starts.map(signed);
                    let source = format!(
                        "func @run({ty}) -> i8 {{
                        block0(v0: {ty}):
                            v1 = iconst.{ty} {a}
                            v2 = isub v0, v1
                            v3 = iconst.{ty} {}
                            v4 = icmp.{cond} v2, v3
                            v5 = iconst.{ty} {b}
                            v6 = isub v0, v5
                            v7 = icmp.{cond} v6, v3
                            v8 = {op} v4, v7
                            return v8
                        }}",
                        signed(len)
                    );
                    let inputs = starts
                        .into_iter()
                        .flat_map(|start| [start, start.wrapping_add(len)])
                        .chain([0, sign, 0x100, 0x141, 0x161, 0x8000_0041])
                        .flat_map(|x| [x.wrapping_sub(1), x, x.wrapping_add(1), x ^ 32, x ^ sign])
                        .map(|x| x & max)
                        .map(|x| {
                            vec![match bits {
                                8 => Val::I8(x as _),
                                16 => Val::I16(x as _),
                                32 => Val::I32(x as _),
                                _ => Val::I64(x),
                            }]
                        });
                    merged += u32::from(agrees(&source, inputs).0);
                }
            }
        }
        assert_eq!(merged, 4 * 2 * 12);
    }

    #[test]
    fn a_join_merges_tests_that_are_not_neighbours() {
        let source = "func @run(i8, i8) -> i8 {
        block0(v0: i8, v9: i8):
            v1 = iconst.i8 97
            v2 = icmp.eq v0, v1
            v3 = iconst.i8 7
            v4 = icmp.eq v9, v3
            v5 = or v2, v4
            v6 = iconst.i8 65
            v7 = icmp.eq v0, v6
            v8 = or v5, v7
            return v8
        }";
        let inputs = || [6, 7, 8, 64, 65, 66, 96, 97, 98];
        let inputs = || {
            inputs()
                .into_iter()
                .flat_map(|x| inputs().map(|y| vec![Val::I8(x), Val::I8(y)]))
        };
        let (changed, after) = agrees(source, inputs());
        assert!(changed && after.matches("icmp").count() == 2, "{after}");
        // The first part is also a result of its own, so its tests stay.
        let shared = source.replace("return v8", "v10 = xor v8, v5\n return v10");
        assert!(!agrees(&shared, inputs()).0);
        let mixed = source.replace("v5 = or", "v5 = and");
        assert!(!agrees(&mixed, inputs()).0);
    }

    #[test]
    fn a_test_merges_across_others_with_the_same_exit() {
        // Letter, digit, letter of the other case, underscore.
        let source = "func @run(i8, i8) -> i32 {
        block0(v0: i8, v30: i8):
            v1 = iconst.i8 97
            v2 = isub v0, v1
            v3 = iconst.i8 26
            v4 = icmp.ult v2, v3
            brif v4, block5, block1
        block1:
            v5 = iconst.i8 48
            v6 = isub v30, v5
            v7 = iconst.i8 10
            v8 = icmp.ult v6, v7
            brif v8, block5, block2
        block2:
            v9 = iconst.i8 65
            v10 = isub v0, v9
            v11 = icmp.ult v10, v3
            brif v11, block5, block3
        block3:
            v12 = iconst.i8 95
            v13 = icmp.eq v0, v12
            brif v13, block5, block4
        block4:
            v14 = iconst.i32 0
            return v14
        block5:
            v15 = iconst.i32 1
            return v15
        }";
        let inputs =
            || (0..=255).flat_map(|x| [47, 48, 57, 58].map(|y| vec![Val::I8(x), Val::I8(y)]));
        let (changed, after) = agrees(source, inputs());
        assert!(changed && after.matches("icmp").count() == 3, "{after}");
        let apart = source
            .replace("iconst.i8 97", "iconst.i8 58")
            .replace("iconst.i8 26", "iconst.i8 12")
            .replace("iconst.i8 65", "iconst.i8 48");
        let (changed, after) = agrees(&apart, inputs());
        assert!(changed && after.matches("icmp").count() == 3, "{after}");
        // The values that stay, 48..60, start where the later test's sum is
        // zero, but that sum comes after the test in between.
        let inside = "func @run(i8, i8) -> i32 {
        block0(v0: i8, v30: i8):
            v1 = iconst.i8 40
            v2 = isub v0, v1
            v3 = iconst.i8 20
            v4 = icmp.ult v2, v3
            brif v4, block1, block4
        block1:
            v5 = iconst.i8 50
            v6 = icmp.ult v30, v5
            brif v6, block2, block4
        block2:
            v7 = iconst.i8 48
            v8 = isub v0, v7
            v9 = iconst.i8 22
            v10 = icmp.ult v8, v9
            brif v10, block3, block4
        block3:
            v11 = uext.i32 v8
            return v11
        block4:
            v12 = iconst.i32 99
            return v12
        }";
        let (changed, after) = agrees(inside, inputs());
        assert!(changed && after.matches("icmp").count() == 2, "{after}");
        for (from, to) in [
            // A test in between with another exit, or with work to keep.
            ("brif v8, block5, block2", "brif v8, block4, block2"),
            (
                "v8 = icmp.ult v6, v7",
                "v16 = udiv v30, v7\n v8 = icmp.ult v16, v7",
            ),
            // A second way into the later test.
            (
                "brif v13, block5, block4",
                "brif v13, block5, block6\n block6:\n brif v30, block2, block4",
            ),
        ] {
            let other = source.replacen(from, to, 1);
            assert_ne!(other, source);
            let mut after = keel_ir::parse(&other).unwrap();
            keel_ir::verify_module(&after).unwrap();
            assert!(!run(&mut after.functions[0]), "{to}");
        }
    }
}
