//! Loops whose body branches, and loops that keep a minimum or maximum.
use keel_ir::Module;
use keel_ir_interp::{Interpreter, Outcome, Val};
use keel_opt::VectorTarget;

const TARGETS: [VectorTarget; 2] = [VectorTarget::Aarch64Neon, VectorTarget::X86Sse2];

/// Optimizes `source`, whose loop is vectorized exactly when `expected`.
fn optimize(source: &str, target: VectorTarget, expected: bool) -> Module {
    let mut m = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&m).unwrap();
    keel_opt::run_passes_for_target(
        &mut m,
        &["instcombine", "dce", "loop-vectorize", "loop-reduce"],
        target,
    )
    .unwrap();
    keel_ir::verify_module(&m).unwrap();
    let f = &m.functions[0];
    let packed = f
        .layout_insts()
        .any(|(_, i)| f.inst_data(i).is_vector_instruction());
    assert_eq!(packed, expected, "{target:?}: {m}");
    m
}

/// A read-only loop over `@f(ptr, n, &initial)`, exiting first. `body` computes
/// the next accumulator `acc` from `x` and returns to `head(next, acc)`.
fn reduction(element: &str, acc: &str, below: &str, body: &str) -> String {
    let shift = if element == "i32" { 2 } else { 3 };
    format!(
        "func @f(ptr, i64, {acc}) -> {acc} {{
block0(v0: ptr, v1: i64, v2: {acc}):
 v3 = iconst.i64 0
 jump block1(v2, v3)
block1(v4: {acc}, v5: i64):
 v6 = icmp.{below} v5, v1
 brif v6, block2, block3
block2:
 v7 = iconst.i64 {shift}
 v8 = shl v5, v7
 v9 = ptradd v0, v8
 v10 = load.{element} trap_ub v9
 v11 = iconst.i64 1
 v12 = iadd v5, v11
{body}
block3:
 return v4
}}"
    )
}

fn call(m: &Module, bytes: &[u8], n: u64, initial: &Val) -> Outcome {
    let mut interp = Interpreter::new(m);
    let data = interp.memory_mut().alloc_bytes(bytes, 8);
    interp.call("f", &[Val::Ptr(data), Val::I64(n), initial.clone()])
}

/// Both versions agree on exactly sized arrays, so a wider read would trap.
fn check_reduction(targets: &[VectorTarget], source: &str, words: &[u64], initials: &[Val]) {
    let before = keel_ir::parse(source).unwrap();
    let wide = source.contains("load.i64");
    for &target in targets {
        let after = optimize(source, target, true);
        for n in (0..=67).chain([100]) {
            for start in [0, 1, 7] {
                let values = (0..n).map(|i| words[(start + i) % words.len()]);
                let bytes: Vec<u8> = if wide {
                    values.flat_map(u64::to_le_bytes).collect()
                } else {
                    values.flat_map(|w| (w as u32).to_le_bytes()).collect()
                };
                for initial in initials {
                    let expected = call(&before, &bytes, n as u64, initial);
                    assert!(matches!(expected, Outcome::Return(_)), "{expected:?}");
                    assert_eq!(
                        call(&after, &bytes, n as u64, initial),
                        expected,
                        "{target:?}, n={n}: {after}"
                    );
                }
            }
        }
    }
}

#[test]
fn sums_of_multiples_match_for_every_kind_of_divisor() {
    // Odd, even, and the largest divisors. A power of two becomes a mask.
    for divisor in [3u32, 4, 5, 6, 7, 28, 1000, 0x7fff_ffff, 0xffff_fffe] {
        let last = u32::MAX / divisor * divisor;
        let words: Vec<u64> = [0, 1, 2, divisor, last, u32::MAX, 1 << 31]
            .into_iter()
            .flat_map(|w| [w.wrapping_sub(1), w, w.wrapping_add(1)])
            .map(u64::from)
            .collect();
        for (cond, dests) in [
            ("eq", "block4, block1(v4, v12)"),
            ("ne", "block1(v4, v12), block4"),
        ] {
            let source = reduction(
                "i32",
                "i64",
                "ult",
                &format!(
                    " v20 = iconst.i32 {}
 v21 = urem v10, v20
 v22 = iconst.i32 0
 v23 = icmp.{cond} v21, v22
 brif v23, {dests}
block4:
 v24 = uext.i64 v10
 v25 = iadd v4, v24
 jump block1(v25, v12)",
                    divisor as i32
                ),
            );
            // SSE2 has no packed rotation for the even divisors.
            let targets = &TARGETS[..if divisor % 2 == 1 || divisor == 4 {
                2
            } else {
                1
            }];
            check_reduction(targets, &source, &words, &[Val::I64(u64::MAX - 5)]);
        }
    }
}

#[test]
fn conditional_sums_keep_their_width_and_signedness() {
    let words = [0, 1, 5, 6, u64::MAX, 1 << 31, (1 << 31) - 1, 0xffff_fff0];
    // The condition also decides between two addends, and counts.
    for (acc, extend) in [("i32", ""), ("i64", "uext.i64 "), ("i64", "sext.i64 ")] {
        for cond in ["slt", "uge", "ne"] {
            let value = if extend.is_empty() {
                " v30 = iadd v10, v20".to_owned()
            } else {
                format!(" v30 = {extend}v10")
            };
            let source = reduction(
                "i32",
                acc,
                "ult",
                &format!(
                    " v20 = iconst.i32 5
 v21 = icmp.{cond} v10, v20
{value}
 v31 = iconst.{acc} 1
 brif v21, block4, block5
block4:
 v32 = iadd v4, v30
 jump block1(v32, v12)
block5:
 v33 = iadd v31, v4
 jump block1(v33, v12)"
                ),
            );
            let initial = if acc == "i32" {
                Val::I32(7)
            } else {
                Val::I64(7)
            };
            check_reduction(&TARGETS, &source, &words, &[initial]);
        }
    }
}

#[test]
fn minimums_and_maximums_include_the_initial_value() {
    let words = [
        3,
        u64::MAX,
        1 << 31,
        1 << 63,
        (1 << 31) - 1,
        (1 << 63) - 1,
        0,
        0x8000_0000_0000_0001,
    ];
    for cond in ["slt", "sle", "sgt", "sge", "ult", "ule", "ugt", "uge"] {
        // Equal values may be chosen by a second comparison.
        for tie in [false, true] {
            let body = if tie {
                format!(
                    " v20 = icmp.{cond} v10, v4
 v21 = icmp.eq v10, v4
 v22 = select v21, v10, v4
 v23 = select v20, v10, v22
 jump block1(v23, v12)"
                )
            } else {
                format!(
                    " v20 = icmp.{cond} v10, v4
 brif v20, block1(v10, v12), block1(v4, v12)"
                )
            };
            let initials = [0, 3, u32::MAX, 1 << 31].map(Val::I32);
            check_reduction(
                &TARGETS,
                &reduction("i32", "i32", "ult", &body),
                &words,
                &initials,
            );
            // SSE2 compares 64-bit lanes too slowly.
            let source = reduction("i64", "i64", "slt", &body);
            optimize(&source, VectorTarget::X86Sse2, false);
            let initials = [0, 3, u64::MAX, 1 << 63].map(Val::I64);
            check_reduction(&TARGETS[..1], &source, &words, &initials);
        }
    }
}

/// Returns the last maximum of `v0[..v1]`, kept as a pointer, or -1 when the
/// array is empty.
const POINTER_TO_MAXIMUM: &str = "func @f(ptr, i64, i32) -> i32 {
block0(v0: ptr, v1: i64, v2: i32):
 brif v1, block1, block2
block2:
 v3 = iconst.i32 -1
 return v3
block1:
 v4 = iconst.i64 1
 jump block3(v4, v0)
block3(v5: i64, v6: ptr):
 v7 = icmp.ugt v1, v5
 brif v7, block4, block5
block4:
 v8 = iconst.i64 2
 v9 = shl v5, v8
 v10 = ptradd v0, v9
 v11 = load.i32 trap_ub v6
 v12 = load.i32 trap_ub v10
 v13 = icmp.ult v11, v12
 brif v13, block6(v10), block7
block7:
 v14 = icmp.eq v11, v12
 v15 = select v14, v10, v6
 jump block6(v15)
block6(v16: ptr):
 v17 = iconst.i64 1
 v18 = iadd v5, v17
 jump block3(v18, v16)
block5:
 v19 = load.i32 trap_ub v6
 return v19
}";

#[test]
fn a_kept_pointer_becomes_the_value_it_points_to() {
    let words = [3, 9, 1 << 31, 0, u64::MAX, u64::MAX, 7];
    check_reduction(&TARGETS, POINTER_TO_MAXIMUM, &words, &[Val::I32(0)]);
    check_reduction(&TARGETS, POINTER_TO_MAXIMUM, &words[..4], &[Val::I32(0)]);
    // The loop may be entered by one edge of a branch.
    let source = POINTER_TO_MAXIMUM
        .replace(
            " brif v1, block1, block2",
            " v4 = iconst.i64 1\n brif v1, block3(v4, v0), block2",
        )
        .replace("block1:\n v4 = iconst.i64 1\n jump block3(v4, v0)\n", "");
    check_reduction(&TARGETS, &source, &words, &[Val::I32(0)]);
    for source in [
        // The pointer itself is returned.
        POINTER_TO_MAXIMUM.replace(
            " return v19",
            " v30 = ptrtoint.i64 v6\n v31 = trunc.i32 v30\n return v31",
        ),
        // The value changes before it is read.
        POINTER_TO_MAXIMUM.replace("block5:\n", "block5:\n store trap_ub v5, v0\n"),
        // The loop writes to the array, which may change the value.
        POINTER_TO_MAXIMUM.replace(
            "block6(v16: ptr):\n",
            "block6(v16: ptr):\n store trap_ub v2, v10\n",
        ),
    ] {
        for target in TARGETS {
            optimize(&source, target, false);
        }
    }
}

#[test]
fn a_kept_pointer_may_be_unaligned_when_the_loop_does_not_run() {
    let source = POINTER_TO_MAXIMUM
        .replace("v11 = load.i32 ", "v11 = load.i32 align 4 ")
        .replace("v12 = load.i32 ", "v12 = load.i32 align 4 ");
    for target in TARGETS {
        let m = optimize(&source, target, true);
        let mut interp = Interpreter::new(&m);
        let data = interp.memory_mut().alloc_bytes(&[0, 1, 2, 3, 4], 4);
        let args = [Val::Ptr(data + 1), Val::I64(1), Val::I32(0)];
        let expected = Outcome::Return(vec![Val::I32(0x0403_0201)]);
        assert_eq!(interp.call("f", &args), expected);
    }
}

#[test]
fn loops_of_one_function_do_not_disturb_each_other() {
    // Finds the unsigned maximum, then the signed one three times, in an outer
    // loop. Both searches start from the same pointer.
    let source = POINTER_TO_MAXIMUM.replace(
        " v19 = load.i32 trap_ub v6\n return v19",
        " v19 = load.i32 trap_ub v6
 v20 = iconst.i32 3
 jump block8(v20, v19)
block8(v21: i32, v22: i32):
 brif v21, block9, block15
block9:
 v23 = iconst.i64 0
 jump block10(v23, v0)
block10(v24: i64, v25: ptr):
 v26 = icmp.ult v24, v1
 brif v26, block11, block14
block11:
 v27 = iconst.i64 2
 v28 = shl v24, v27
 v29 = ptradd v0, v28
 v30 = load.i32 trap_ub v25
 v31 = load.i32 trap_ub v29
 v32 = icmp.slt v30, v31
 brif v32, block12, block13(v25)
block12:
 jump block13(v29)
block13(v33: ptr):
 v34 = iconst.i64 1
 v35 = iadd v24, v34
 jump block10(v35, v33)
block14:
 v36 = load.i32 trap_ub v25
 v37 = iadd v22, v36
 v38 = iconst.i32 -1
 v39 = iadd v21, v38
 jump block8(v39, v37)
block15:
 return v22",
    );
    let words = [3, 9, 1 << 31, 0, u64::MAX, 8, 7];
    check_reduction(&TARGETS, &source, &words, &[Val::I32(0)]);
    for target in TARGETS {
        let m = optimize(&source, target, true);
        let f = &m.functions[0];
        let reduced = |i| matches!(f.inst_data(i), keel_ir::InstData::VectorReduce { .. });
        assert_eq!(f.layout_insts().filter(|&(_, i)| reduced(i)).count(), 2);
    }
}

#[test]
fn counters_may_be_signed_start_anywhere_and_end_before_they_start() {
    let source = "func @f(ptr, i32, i32) -> i32 {
block0(v0: ptr, v1: i32, v2: i32):
 v3 = iconst.i32 0
 jump block1(v3, v1)
block1(v4: i32, v5: i32):
 v6 = icmp.sge v5, v2
 brif v6, block3, block2
block2:
 v7 = sext.i64 v5
 v8 = iconst.i64 2
 v9 = shl v7, v8
 v10 = ptradd v0, v9
 v11 = load.i32 trap_ub v10
 v12 = iconst.i32 1
 v13 = iadd v5, v12
 v14 = icmp.slt v11, v12
 brif v14, block1(v4, v13), block4
block4:
 v15 = iadd v4, v11
 jump block1(v15, v13)
block3:
 v16 = xor v4, v5
 return v16
}";
    let before = keel_ir::parse(source).unwrap();
    let bytes: Vec<u8> = (-40..40i32)
        .flat_map(|i| i.wrapping_mul(0x0765_4321).to_le_bytes())
        .collect();
    for target in TARGETS {
        let after = optimize(source, target, true);
        for start in [-40, -17, -1, 0, 3, 39, i32::MAX - 2] {
            for end in [i32::MIN, -40, -24, -1, 0, 15, 16, 17, 39, 40] {
                if start > 40 && end > start {
                    continue;
                }
                let run = |m: &Module| {
                    let mut interp = Interpreter::new(m);
                    let data = interp.memory_mut().alloc_bytes(&bytes, 8);
                    interp.call(
                        "f",
                        &[
                            Val::Ptr(data + 160),
                            Val::I32(start as u32),
                            Val::I32(end as u32),
                        ],
                    )
                };
                let expected = run(&before);
                assert!(matches!(expected, Outcome::Return(_)), "{expected:?}");
                assert_eq!(run(&after), expected, "{target:?}, {start}..{end}");
            }
        }
    }
}

/// Sums the odd values of `[v0, v1)`, stopping when the pointers are equal.
const POINTERS: &str = "func @f(ptr, ptr, i64) -> i64 {
block0(v0: ptr, v1: ptr, v2: i64):
 jump block1(v0, v2)
block1(v3: ptr, v4: i64):
 v5 = icmp.ne v1, v3
 brif v5, block2, block3
block2:
 v6 = iconst.i64 4
 v7 = ptradd v3, v6
 v8 = load.i32 trap_ub v3
 v9 = iconst.i32 1
 v10 = and v8, v9
 brif v10, block4, block1(v7, v4)
block4:
 v11 = uext.i64 v8
 v12 = iadd v4, v11
 jump block1(v7, v12)
block3:
 return v4
}";

#[test]
fn pointer_loops_stop_at_the_end_pointer() {
    let before = keel_ir::parse(POINTERS).unwrap();
    let bytes: Vec<u8> = (0..70u32)
        .flat_map(|i| i.wrapping_mul(0x4765_4321).to_le_bytes())
        .collect();
    let run = |m: &Module, bytes: &[u8], end: u64| {
        let mut interp = Interpreter::new(m);
        let data = interp.memory_mut().alloc_bytes(bytes, 8);
        let end = Val::Ptr(data.wrapping_add(end));
        interp.call("f", &[Val::Ptr(data), end, Val::I64(9)])
    };
    for target in TARGETS {
        let after = optimize(POINTERS, target, true);
        for n in 0..=70 {
            let bytes = &bytes[..4 * n];
            let expected = run(&before, bytes, 4 * n as u64);
            assert!(matches!(expected, Outcome::Return(_)), "{expected:?}");
            assert_eq!(run(&after, bytes, 4 * n as u64), expected);
        }
        // An end that the pointer steps over, or that lies before the start,
        // leaves both loops running off the array.
        for end in [130, 4u64.wrapping_neg()] {
            assert!(matches!(run(&before, &bytes, end), Outcome::Trap(_)));
            assert!(matches!(run(&after, &bytes, end), Outcome::Trap(_)));
        }
    }
}

/// `p[i] = p[i] - 97 < 26 ? p[i] - 32 : q[i]`, for bytes.
const MAP: &str = "func @f(ptr, ptr, i64) {
block0(v0: ptr, v1: ptr, v2: i64):
 v3 = iconst.i64 0
 jump block1(v3)
block1(v4: i64):
 v5 = icmp.ugt v2, v4
 brif v5, block2, block3
block2:
 v6 = ptradd v0, v4
 v7 = ptradd v1, v4
 v8 = load.i8 trap_ub v6
 v9 = load.i8 trap_ub v7
 v10 = uext.i32 v8
 v11 = iconst.i32 97
 v12 = isub v10, v11
 v13 = trunc.i8 v12
 v14 = uext.i32 v13
 v15 = iconst.i32 26
 v16 = icmp.slt v14, v15
 brif v16, block4, block5(v9)
block4:
 v17 = iconst.i32 32
 v18 = isub v10, v17
 v19 = trunc.i8 v18
 jump block5(v19)
block5(v20: i8):
 store trap_ub v20, v6
 v21 = iconst.i64 1
 v22 = iadd v4, v21
 jump block1(v22)
block3:
 return
}";

#[test]
fn byte_maps_match_whether_or_not_the_streams_overlap() {
    let before = keel_ir::parse(MAP).unwrap();
    let bytes: Vec<u8> = (0..160u32).map(|i| (i * 37) as u8).collect();
    for target in TARGETS {
        let after = optimize(MAP, target, true);
        for n in (0..=50).chain([64]) {
            for q in [0, 1, 15, 16, 17, 31, 47, 48, 49, 96] {
                let run = |m: &Module| {
                    let mut interp = Interpreter::new(m);
                    let data = interp.memory_mut().alloc_bytes(&bytes, 8);
                    let p = Val::Ptr(data + 48);
                    let outcome = interp.call("f", &[p, Val::Ptr(data + q), Val::I64(n)]);
                    assert!(matches!(outcome, Outcome::Return(_)), "{outcome:?}");
                    interp.memory().read(data, 160).unwrap().to_vec()
                };
                assert_eq!(run(&after), run(&before), "{target:?}, n={n}, q={q}");
            }
        }
    }
}

/// Inverts `v0[..v1]` when the byte `v2` is set. The elements are halfwords.
const NARROW_FLAG: &str = "func @f(ptr, i64, i8) {
block0(v0: ptr, v1: i64, v2: i8):
 v3 = iconst.i64 0
 jump block1(v3)
block1(v4: i64):
 v5 = icmp.ult v4, v1
 brif v5, block2, block3
block2:
 v6 = iconst.i64 1
 v7 = shl v4, v6
 v8 = ptradd v0, v7
 v9 = load.i16 trap_ub v8
 brif v2, block4, block5(v9)
block4:
 v10 = iconst.i16 -1
 v11 = xor v9, v10
 jump block5(v11)
block5(v12: i16):
 store trap_ub v12, v8
 v13 = iadd v4, v6
 jump block1(v13)
block3:
 return
}";

#[test]
fn a_condition_may_be_narrower_than_every_element() {
    let before = keel_ir::parse(NARROW_FLAG).unwrap();
    let after = optimize(NARROW_FLAG, VectorTarget::Aarch64Neon, true);
    for n in (0..=40).chain([64, 70]) {
        for flag in [0, 1, 0x80] {
            let run = |m: &Module| {
                let mut interp = Interpreter::new(m);
                let bytes: Vec<u8> = (0..2 * n).map(|i| (i * 37) as u8).collect();
                let data = interp.memory_mut().alloc_bytes(&bytes, 8);
                let outcome = interp.call("f", &[Val::Ptr(data), Val::I64(n), Val::I8(flag)]);
                assert!(matches!(outcome, Outcome::Return(_)), "{outcome:?}");
                interp.memory().read(data, 2 * n).unwrap().to_vec()
            };
            assert_eq!(run(&after), run(&before), "n={n}, flag={flag}: {after}");
        }
    }
    // SSE2 cannot widen the masks of bytes.
    optimize(NARROW_FLAG, VectorTarget::X86Sse2, false);
}

#[test]
fn conditions_that_share_operands_do_not_take_exponential_time() {
    let mut body = String::from(
        " v20 = iconst.i32 5
 v21 = icmp.slt v10, v20
 v22 = icmp.ugt v10, v20\n",
    );
    for i in (21..91).step_by(2) {
        let (a, b, next) = (i, i + 1, i + 2);
        body += &format!(
            " v{next} = and v{a}, v{b}\n v{} = or v{b}, v{a}\n",
            next + 1
        );
    }
    body += " brif v91, block4, block1(v4, v12)
block4:
 v100 = iadd v4, v10
 jump block1(v100, v12)";
    let mut m = keel_ir::parse(&reduction("i32", "i32", "ult", &body)).unwrap();
    keel_opt::run_passes_for_target(&mut m, &["loop-reduce"], VectorTarget::Aarch64Neon).unwrap();
}

#[test]
fn loops_that_vectors_would_change_stay_scalar() {
    let sum = reduction(
        "i32",
        "i32",
        "ult",
        " v20 = iconst.i32 5
 v21 = icmp.slt v10, v20
 brif v21, block4, block1(v4, v12)
block4:
 v32 = iadd v4, v10
 jump block1(v32, v12)",
    );
    let cases = [
        // Reads memory only on some paths.
        sum.replace(
            "block4:\n",
            "block4:\n v30 = iconst.i64 400\n v31 = ptradd v9, v30\n v33 = load.i32 trap_ub v31\n",
        )
        .replace("iadd v4, v10", "iadd v4, v33"),
        // A fault would come too early.
        sum.replace("trap_ub ", ""),
        sum.replace("trap_ub", "volatile"),
        // The condition depends on the sum.
        sum.replace("icmp.slt v10", "icmp.slt v4"),
        // The sum is scaled.
        sum.replace("iadd v4, v10", "imul v4, v10"),
        // Looks like a division by 641, but shifts by a variable.
        sum.replace(
            " v21 = icmp.slt v10, v20",
            " v22 = iconst.i32 6700417\n v23 = umulhi v10, v22\n v24 = ushr v23, v1\n v27 = iconst.i32 641\n v28 = imul v24, v27\n v21 = icmp.eq v10, v28",
        ),
        // An outer loop counts how often this one is left and entered again.
        sum.replace(
            " jump block1(v2, v3)",
            " jump block5(v2, v3, v2)
block5(v30: i32, v31: i64, v33: i32):
 v34 = iconst.i32 1
 v35 = iadd v33, v34
 jump block1(v30, v31)",
        )
        .replace(
            " v21 = icmp.slt",
            " v36 = icmp.eq v10, v2
 brif v36, block5(v4, v12, v35), block6
block6:
 v21 = icmp.slt",
        )
        .replace("return v4", "v37 = xor v4, v35\n return v37"),
        // Calls, and stores on some paths.
        format!(
            "decl @effect()\n{}",
            sum.replace("block4:\n", "block4:\n call @effect()\n")
        ),
        sum.replace("block4:\n", "block4:\n store trap_ub v10, v9\n"),
        // The counter skips elements.
        sum.replace("v11 = iconst.i64 1", "v11 = iconst.i64 2"),
        // Adding floats in another order rounds differently.
        sum.replace("i32", "f32")
            .replace("iconst.f32 5", "fconst.f32 1.0")
            .replace("icmp.slt", "fcmp.lt")
            .replace("iadd v4, v10", "fadd v4, v10"),
        // Another store in the same iteration may change what is read.
        MAP.replace(
            " v9 = load.i8 trap_ub v7",
            " store trap_ub v8, v6\n v9 = load.i8 trap_ub v7",
        ),
        MAP.replace("store trap_ub v20", "store v20"),
    ];
    for target in TARGETS {
        optimize(&sum, target, true);
        for source in &cases {
            optimize(source, target, false);
        }
    }
}

#[test]
fn exit_load_is_not_hoisted_past_trapping_instructions() {
    for trap_inst in ["v30 = sdiv v1, v5", "v30 = load.i32 v0"] {
        let source = POINTER_TO_MAXIMUM.replace("block5:\n", &format!("block5:\n {trap_inst}\n"));
        for target in TARGETS {
            optimize(&source, target, false);
        }
    }
}

#[test]
fn region_vectorization_emits_overflow_and_wraparound_guards() {
    // Conditional `i32` sum goes through `region::run` with `bytes = 4` (`shift = 2`),
    // so it must emit both `(length >> shift) == count` (`ushr`) and unsigned `end >= start` (`icmp.uge`).
    let sum_i32 = reduction(
        "i32",
        "i32",
        "ult",
        " v20 = iconst.i32 5
 v21 = icmp.slt v10, v20
 brif v21, block4, block1(v4, v12)
block4:
 v22 = iadd v4, v10
 jump block1(v22, v12)",
    );
    for target in TARGETS {
        let after = optimize(&sum_i32, target, true);
        let text = after.to_string();
        assert!(
            text.contains("ushr"),
            "{target:?}: missing length overflow guard:\n{text}"
        );
        assert!(
            text.contains("icmp.uge"),
            "{target:?}: missing pointer wraparound guard:\n{text}"
        );
    }
}

#[test]
fn multiple_vectorized_loops_refresh_facts_and_shared_without_panicking() {
    // Two back-to-back vectorizable loops in one function:
    // 1) Byte-sum loops on Aarch64Neon exercise `run_candidates_with_context`
    //    calling `region::run_loop` and invalidating `Shared` + `Facts`.
    let two_byte_loops = "func @two(ptr, ptr, i64) -> i64 {
block0(v0: ptr, v1: ptr, v2: i64):
 v3 = iconst.i64 0
 jump block1(v3, v3)
block1(v4: i64, v5: i64):
 v6 = icmp.ult v5, v2
 brif v6, block2, block3
block2:
 v7 = ptradd v0, v5
 v8 = load.i8 trap_ub v7
 v9 = uext.i64 v8
 v10 = iadd v4, v9
 v11 = iconst.i64 1
 v12 = iadd v5, v11
 jump block1(v10, v12)
block3:
 v13 = iconst.i64 0
 jump block4(v4, v13)
block4(v14: i64, v15: i64):
 v16 = icmp.ult v15, v2
 brif v16, block5, block6
block5:
 v17 = ptradd v1, v15
 v18 = load.i8 trap_ub v17
 v19 = uext.i64 v18
 v20 = iadd v14, v19
 v21 = iconst.i64 1
 v22 = iadd v15, v21
 jump block4(v20, v22)
block6:
 return v14
}";
    let after = optimize(two_byte_loops, VectorTarget::Aarch64Neon, true);
    let mut interp = Interpreter::new(&after);
    let a: Vec<u8> = (0..40).collect();
    let b: Vec<u8> = (10..50).collect();
    let pa = interp.memory_mut().alloc_bytes(&a, 16);
    let pb = interp.memory_mut().alloc_bytes(&b, 16);
    let expected: u64 = a.iter().chain(&b).map(|&x| u64::from(x)).sum();
    assert_eq!(
        interp.call("two", &[Val::Ptr(pa), Val::Ptr(pb), Val::I64(40)]),
        Outcome::Return(vec![Val::I64(expected)]),
    );

    // 2) Two back-to-back conditional `i32` sums exercise `region::run`
    //    invalidating `Facts` across loops on both targets.
    let two_cond_loops = "func @two_cond(ptr, ptr, i64) -> i32 {
block0(v0: ptr, v1: ptr, v2: i64):
 v3 = iconst.i64 0
 v4 = iconst.i32 0
 jump block1(v4, v3)
block1(v5: i32, v6: i64):
 v7 = icmp.ult v6, v2
 brif v7, block2, block4
block2:
 v8 = iconst.i64 2
 v9 = shl v6, v8
 v10 = ptradd v0, v9
 v11 = load.i32 trap_ub v10
 v12 = iconst.i64 1
 v13 = iadd v6, v12
 v14 = iconst.i32 5
 v15 = icmp.slt v11, v14
 brif v15, block3, block1(v5, v13)
block3:
 v16 = iadd v5, v11
 jump block1(v16, v13)
block4:
 v17 = iconst.i64 0
 jump block5(v5, v17)
block5(v18: i32, v19: i64):
 v20 = icmp.ult v19, v2
 brif v20, block6, block8
block6:
 v21 = iconst.i64 2
 v22 = shl v19, v21
 v23 = ptradd v1, v22
 v24 = load.i32 trap_ub v23
 v25 = iconst.i64 1
 v26 = iadd v19, v25
 v27 = iconst.i32 5
 v28 = icmp.slt v24, v27
 brif v28, block7, block5(v18, v26)
block7:
 v29 = iadd v18, v24
 jump block5(v29, v26)
block8:
 return v18
}";
    for target in TARGETS {
        let after = optimize(two_cond_loops, target, true);
        let mut interp = Interpreter::new(&after);
        let xs: Vec<i32> = (0..40).map(|i| (i % 10) - 2).collect();
        let bytes: Vec<u8> = xs.iter().flat_map(|x| x.to_le_bytes()).collect();
        let pa = interp.memory_mut().alloc_bytes(&bytes, 16);
        let pb = interp.memory_mut().alloc_bytes(&bytes, 16);
        let expected: i32 = 2 * xs.iter().copied().filter(|&x| x < 5).sum::<i32>();
        assert_eq!(
            interp.call("two_cond", &[Val::Ptr(pa), Val::Ptr(pb), Val::I64(40)]),
            Outcome::Return(vec![Val::I32(expected as u32)]),
            "{target:?}"
        );
    }
}
