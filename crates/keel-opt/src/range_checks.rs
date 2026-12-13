//! Merge two successive tests of one value against constants into one test.
//!
//! The values that pass a comparison with a constant form one interval on the
//! circle of the type's bit patterns. When both tests must pass to reach a
//! block and their intervals meet in one interval, `x - low <= size` decides
//! both. This covers `c >= 'A' && c <= 'Z'`, its negation and the like.
//!
//! When either test can leave for one block and their intervals differ in one
//! bit, as the two cases of a letter do, one test ignores that bit.
use crate::ir_match::int_bits;
use crate::scratch::Scratch;
use keel_ir::{
    BinaryOp, Block, BlockCall, EntityRef, Function, InsertPoint, Inst, InstData, IntCC, Type,
    Value, ValueDef,
};

/// `len` consecutive bit patterns from `start`, wrapping at the type's width.
/// Never empty and never the whole circle.
#[derive(Clone, Copy)]
struct Interval {
    start: u128,
    len: u128,
}

pub(crate) fn run(f: &mut Function) -> bool {
    let mut edges = Scratch::filled(f.num_blocks(), 0u32);
    for block in f.blocks() {
        if let Some(&term) = f.block_insts(block).last() {
            for dest in f.inst_data(term).branch_dests() {
                edges[dest.block.index()] += 1;
            }
        }
    }
    let mut changed = false;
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

struct Merged {
    block: Block,
    exit: Block,
}

/// Merge `head`'s branch with the branch of the successor that only tests the
/// same value again.
fn merge(f: &mut Function, head: Block, edges: &[u32]) -> Option<Merged> {
    let &term = f.block_insts(head).last()?;
    let (value, first, dests) = test(f, term)?;
    for taken in 0..2 {
        let (block, exit) = (dests[taken].block, &dests[1 - taken]);
        if edges[block.index()] != 1
            || block == head
            || !dests[taken].args.is_empty()
            || Some(block) == f.entry_block()
        {
            continue;
        }
        let Some((&next, body)) = f.block_insts(block).split_last() else {
            continue;
        };
        if !body.iter().all(|&i| movable(f, i)) {
            continue;
        }
        let Some((other, second, inner)) = test(f, next) else {
            continue;
        };
        let Some(out) = (0..2).find(|&i| same_call(f, &inner[i], exit)) else {
            continue;
        };
        if other != value || inner[1 - out].block == block || exit.block == block {
            continue;
        }
        let ty = f.value_type(value);
        let circle = size(ty)?;
        let pass = |set: Interval, edge| if edge == 0 { set } else { inverse(set, circle) };
        let (first, second) = (pass(first, taken), pass(second, 1 - out));
        let merged = match intersect(first, second, circle) {
            Some(both) => (None, both),
            None => match one_bit_apart(inverse(first, circle), inverse(second, circle)) {
                Some((bit, leaving)) => (Some(bit), leaving),
                None => continue,
            },
        };
        let through = inner[1 - out].clone();
        let exit = exit.clone();
        let exit_block = exit.block;
        let body = body.to_vec();
        for i in body {
            f.move_inst(i, InsertPoint::Before(term));
        }
        let (ignored, set) = merged;
        let mut dests = Box::new([through, exit]);
        let mut value = value;
        if let Some(bit) = ignored {
            let mask = !(bit as i64);
            let mask = f.ins(InsertPoint::Before(term)).iconst(ty, mask);
            value = f
                .ins(InsertPoint::Before(term))
                .binary(BinaryOp::And, value, mask);
            dests.swap(0, 1);
        }
        let cond = contains(f, term, value, set);
        f.replace_inst(term, InstData::Brif { cond, dests });
        return Some(Merged {
            block,
            exit: exit_block,
        });
    }
    None
}

fn movable(f: &Function, i: Inst) -> bool {
    matches!(
        f.inst_data(i),
        InstData::Iconst { .. }
            | InstData::Icmp { .. }
            | InstData::Binary {
                op: BinaryOp::Iadd,
                ..
            }
    ) && f.resolve(f.first_result(i)) == f.first_result(i)
}

/// The number of bit patterns of an integer type of at most 64 bits.
fn size(ty: Type) -> Option<u128> {
    matches!(ty, Type::I8 | Type::I16 | Type::I32 | Type::I64)
        .then(|| 1 << (8 * ty.bytes().unwrap()))
}

/// The value a conditional branch compares with a constant, and the interval
/// that takes its first edge.
fn test(f: &Function, term: Inst) -> Option<(Value, Interval, [BlockCall; 2])> {
    let InstData::Brif { cond, dests } = f.inst_data(term) else {
        return None;
    };
    let cond = f.resolve(*cond);
    let (value, set) = if let ValueDef::Result(i, 0) = f.value_def(cond)
        && let InstData::Icmp { cond: cc, args } = *f.inst_data(i)
    {
        let k = int_bits(f, args[1])?;
        let circle = size(f.value_type(args[0]))?;
        let set = interval(cc, k, circle)?;
        let value = f.resolve(args[0]);
        // A range test may subtract the range's start first.
        if let ValueDef::Result(i, 0) = f.value_def(value)
            && let InstData::Binary {
                op: BinaryOp::Iadd,
                args: [base, offset],
            } = *f.inst_data(i)
            && let Some(offset) = int_bits(f, offset)
        {
            let start = (set.start + circle - offset) % circle;
            (f.resolve(base), Some(Interval { start, ..set }))
        } else {
            (value, Some(set))
        }
    } else {
        // The branch tests the value itself for zero.
        (cond, interval(IntCC::Ne, 0, size(f.value_type(cond))?))
    };
    Some((value, set?, (**dests).clone()))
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

/// Test whether `value` is in `set` with at most one addition.
fn contains(f: &mut Function, at: Inst, value: Value, set: Interval) -> Value {
    let ty = f.value_type(value);
    let circle = size(ty).expect("a tested type");
    let last = (set.start + set.len - 1) % circle;
    let (cc, bound) = if set.len == 1 {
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
        let offset = (circle - set.start) as i64;
        let offset = f.ins(InsertPoint::Before(at)).iconst(ty, offset);
        let moved = f
            .ins(InsertPoint::Before(at))
            .binary(BinaryOp::Iadd, value, offset);
        let bound = f
            .ins(InsertPoint::Before(at))
            .iconst(ty, (set.len - 1) as i64);
        return f
            .ins(InsertPoint::Before(at))
            .icmp(IntCC::Ule, moved, bound);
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
            for (first, second) in [
                ("block3(v9), block1", "block3(v8), block2"),
                ("block3(v9), block1", "block2, block3(v8)"),
            ] {
                let inverted = second.starts_with("block2");
                let source = format!(
                    "func @run(i8) -> i32 {{
                    block0(v0: i8):
                        v1 = iconst.i8 {}
                        v2 = iadd v0, v1
                        v3 = iconst.i8 {len}
                        v4 = icmp.ult v2, v3
                        v9 = iconst.i32 7
                        brif v4, {first}
                    block1:
                        v5 = iconst.i8 {}
                        v6 = iadd v0, v5
                        v7 = icmp.{} v6, v3
                        v8 = iconst.i32 7
                        brif v7, {second}
                    block2:
                        v10 = iconst.i32 5
                        return v10
                    block3(v11: i32):
                        return v11
                    }}",
                    a.wrapping_neg() as i8,
                    b.wrapping_neg() as i8,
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
}
