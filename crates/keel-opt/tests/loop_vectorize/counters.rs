//! Loops that use their counter as data, and wide sums of narrow elements.
use keel_ir::{InstData, Module};
use keel_ir_interp::{Interpreter, Outcome, Val};
use keel_opt::VectorTarget;

/// Lengths around one vector, one group of them and what they leave.
const LENGTHS: [usize; 22] = [
    0, 1, 2, 3, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 65, 79, 80, 127, 128, 143, 300,
];

fn optimize(source: &str) -> Module {
    let mut m = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let passes = ["instcombine", "dce", "loop-vectorize", "loop-reduce"];
    keel_opt::run_passes_for_target(&mut m, &passes, VectorTarget::Aarch64Neon).unwrap();
    keel_ir::verify_module(&m).unwrap();
    m
}

/// The bytes each iteration of the widest vector loop loads or stores.
fn group(m: &Module) -> u32 {
    let f = &m.functions[0];
    f.blocks()
        .map(|block| {
            let accesses = f
                .block_insts(block)
                .iter()
                .filter(|&&i| match f.inst_data(i) {
                    InstData::Load { ty, .. } => ty.is_vector(),
                    InstData::Store { value, .. } => f.value_type(*value).is_vector(),
                    _ => false,
                });
            16 * accesses.count() as u32
        })
        .max()
        .unwrap()
}

/// Stores `value`, computed from `v5`, to `out[i]`, for each `i` in `start..n`.
fn fill(counter: &str, element: &str, value: &str) -> String {
    let shift = match element {
        "i8" => 0,
        "i16" => 1,
        "i32" => 2,
        _ => 3,
    };
    let (index, cond) = match counter {
        "i32" => (" v20 = uext.i64 v5\n", "ult"),
        _ => (" v20 = iadd v5, v19\n", "slt"),
    };
    format!(
        "func @f(ptr, {counter}, {counter}) {{
block0(v0: ptr, v1: {counter}, v2: {counter}):
 v19 = iconst.i64 0
 jump block1(v1)
block1(v5: {counter}):
 v6 = icmp.{cond} v5, v2
 brif v6, block2, block3
block2:
{value}
{index} v21 = iconst.i64 {shift}
 v22 = shl v20, v21
 v23 = ptradd v0, v22
 store trap_ub v10, v23
 v24 = iconst.{counter} 1
 v25 = iadd v5, v24
 jump block1(v25)
block3:
 return
}}"
    )
}

#[test]
fn stored_counters_match_at_every_length_and_width() {
    let cases = [
        ("i32", "i32", " v8 = iconst.i32 77\n v10 = imul v5, v8"),
        (
            "i32",
            "i64",
            " v8 = uext.i64 v5\n v9 = iconst.i64 3\n v10 = iadd v8, v9",
        ),
        // The stored lanes wrap long before the counter does.
        ("i64", "i8", " v10 = trunc.i8 v5"),
        (
            "i64",
            "i8",
            " v8 = trunc.i8 v5\n v9 = iconst.i8 -37\n v10 = imul v8, v9",
        ),
        (
            "i64",
            "i16",
            " v8 = iconst.i64 1000\n v9 = imul v5, v8\n v10 = trunc.i16 v9",
        ),
        // Not a ramp itself, but computed from two.
        (
            "i32",
            "i32",
            " v8 = iconst.i32 5\n v9 = iadd v5, v8\n v10 = xor v5, v9",
        ),
        (
            "i64",
            "i64",
            " v8 = iconst.i64 5\n v9 = isub v8, v5\n v10 = and v5, v9",
        ),
    ];
    for (counter, element, value) in cases {
        let source = fill(counter, element, value);
        let before = keel_ir::parse(&source).unwrap();
        let after = optimize(&source);
        assert_eq!(group(&after), 64, "{after}");
        let bytes = match element {
            "i8" => 1,
            "i16" => 2,
            "i32" => 4,
            _ => 8,
        };
        for n in LENGTHS.map(|n| n as u64) {
            for start in [0, 1, 5] {
                let run = |m: &Module| {
                    let mut interp = Interpreter::new(m);
                    // Exactly sized, so a wider store would trap.
                    let out = interp
                        .memory_mut()
                        .alloc_bytes(&vec![0x5a; n as usize * bytes], 8);
                    let [start, n_] = [start, n].map(|v| match counter {
                        "i32" => Val::I32(v as u32),
                        _ => Val::I64(v),
                    });
                    let outcome = interp.call("f", &[Val::Ptr(out), start, n_]);
                    assert!(matches!(outcome, Outcome::Return(_)), "{outcome:?}");
                    interp
                        .memory_mut()
                        .read(out, n * bytes as u64)
                        .unwrap()
                        .to_vec()
                };
                assert_eq!(run(&after), run(&before), "{value}, {start}..{n}: {after}");
            }
        }
    }
}

#[test]
fn a_counter_that_is_not_the_exit_test_may_wrap() {
    // The pointer ends the loop, so the stored i32 may pass zero in any lane.
    let source = "func @f(ptr, ptr, i32) -> i32 {
block0(v0: ptr, v1: ptr, v2: i32):
 jump block1(v0, v2)
block1(v3: ptr, v4: i32):
 v5 = icmp.ne v3, v1
 brif v5, block2, block3
block2:
 store trap_ub v4, v3
 v6 = iconst.i64 4
 v7 = ptradd v3, v6
 v8 = iconst.i32 3
 v9 = iadd v4, v8
 jump block1(v7, v9)
block3:
 return v4
}";
    let before = keel_ir::parse(source).unwrap();
    let after = optimize(source);
    assert_eq!(group(&after), 64, "{after}");
    for n in LENGTHS {
        for start in [
            0,
            u32::MAX,
            u32::MAX - 20,
            u32::MAX - 100,
            i32::MAX as u32 - 9,
        ] {
            let run = |m: &Module| {
                let mut interp = Interpreter::new(m);
                let out = interp.memory_mut().alloc_bytes(&vec![0; n * 4], 8);
                let end = out + n as u64 * 4;
                let outcome = interp.call("f", &[Val::Ptr(out), Val::Ptr(end), Val::I32(start)]);
                let stored = interp
                    .memory_mut()
                    .read(out, n as u64 * 4)
                    .unwrap()
                    .to_vec();
                (outcome, stored)
            };
            assert_eq!(run(&after), run(&before), "{start}, n={n}: {after}");
        }
    }
}

#[test]
fn the_header_may_widen_the_counter_for_later_reads() {
    // The widened counter is both the index and the length after the loop. A
    // literal for the exit's argument follows the comparison.
    let source = "func @f(ptr, i32) -> i64 {
block0(v0: ptr, v1: i32):
 v2 = iconst.i32 0
 jump block1(v2)
block1(v3: i32):
 v4 = uext.i64 v3
 v5 = icmp.ult v3, v1
 v6 = iconst.i64 5
 brif v5, block2, block3(v6)
block2:
 v7 = iconst.i32 -1640531535
 v8 = imul v3, v7
 v9 = iconst.i64 2
 v10 = shl v4, v9
 v11 = ptradd v0, v10
 store trap_ub v8, v11
 v12 = iconst.i32 1
 v13 = iadd v3, v12
 jump block1(v13)
block3(v14: i64):
 v15 = iadd v4, v14
 return v15
}";
    let optimize = |source: &str| {
        let mut m = keel_ir::parse(source).unwrap();
        keel_opt::run_passes_for_target(&mut m, &["loop-vectorize"], VectorTarget::Aarch64Neon)
            .unwrap();
        m
    };
    let before = keel_ir::parse(source).unwrap();
    let after = optimize(source);
    assert_eq!(group(&after), 64, "{after}");
    for n in LENGTHS {
        let run = |m: &Module| {
            let mut interp = Interpreter::new(m);
            let out = interp.memory_mut().alloc_bytes(&vec![0; n * 4], 8);
            let outcome = interp.call("f", &[Val::Ptr(out), Val::I32(n as u32)]);
            let stored = interp.memory().read(out, n as u64 * 4).unwrap().to_vec();
            (outcome, stored)
        };
        assert_eq!(run(&after), run(&before), "n={n}: {after}");
    }
    // Only a counter that stops at its bound widens without a wrap.
    for (from, to) in [
        ("icmp.ult v3, v1", "icmp.slt v3, v1"),
        ("icmp.ult v3, v1", "icmp.ne v3, v1"),
        ("uext.i64 v3", "sext.i64 v3"),
    ] {
        let m = optimize(&source.replace(from, to));
        assert_eq!(group(&m), 0, "{to}: {m}");
    }
}

/// Adds what `value` computes from `v10` in `acc` for each element.
fn sum(element: &str, acc: &str, value: &str) -> String {
    let shift = if element == "i8" { 0 } else { 1 };
    format!(
        "func @f(ptr, i64, {acc}) -> {acc} {{
block0(v0: ptr, v1: i64, v2: {acc}):
 v3 = iconst.i64 0
 jump block1(v3, v2)
block1(v5: i64, v4: {acc}):
 v6 = icmp.ult v5, v1
 brif v6, block2, block3
block2:
 v7 = iconst.i64 {shift}
 v8 = shl v5, v7
 v9 = ptradd v0, v8
 v10 = load.{element} trap_ub v9
 v11 = iconst.i64 1
 v12 = iadd v5, v11
{value}
block3:
 return v4
}}"
    )
}

#[test]
fn wide_sums_of_narrow_elements_match_at_every_length() {
    let plain = |op: &str, acc: &str| {
        format!(" v13 = {op}.{acc} v10\n v14 = iadd v4, v13\n jump block1(v12, v14)")
    };
    let compare = |element: &str, acc: &str| {
        format!(
            " v13 = iconst.{element} 1\n v14 = icmp.eq v10, v13
 v15 = uext.{acc} v14\n v16 = iadd v15, v4\n jump block1(v12, v16)"
        )
    };
    // Counts up by `n` in a branch of its own.
    let branch = |acc: &str, n: i64| {
        format!(
            " brif v10, block4, block1(v12, v4)
block4:
 v13 = iconst.{acc} {n}
 v14 = iadd v4, v13
 jump block1(v12, v14)"
        )
    };
    // Adds `n` or zero, chosen before it is extended.
    let choose = |element: &str, acc: &str, op: &str, n: i64| {
        format!(
            " v13 = iconst.{element} {n}\n v14 = iconst.{element} 0
 v15 = select v10, v13, v14\n v16 = {op}.{acc} v15
 v17 = iadd v4, v16\n jump block1(v12, v17)"
        )
    };
    let mut cases = Vec::new();
    for acc in ["i32", "i64"] {
        for element in ["i8", "i16"] {
            cases.push((element, acc, plain("uext", acc)));
            cases.push((element, acc, plain("sext", acc)));
            cases.push((element, acc, compare(element, acc)));
            // The lanes that count hold 0 or 1 in every chunk, up to 64, 255
            // or 128 each, which limits how many of them fit a narrow lane.
            for n in [1, 64, 127, 128, 255, -1] {
                cases.push((element, acc, branch(acc, n)));
            }
            for n in [32, 64, 100, -33, -128] {
                cases.push((element, acc, choose(element, acc, "sext", n)));
                cases.push((element, acc, choose(element, acc, "uext", n)));
            }
        }
    }
    // Every lane at its largest magnitude, and mixtures.
    let patterns: [&[u8]; 6] = [
        &[0xff],
        &[0x80],
        &[0x7f],
        &[1],
        &[0, 1, 1, 0, 0x80, 0xff, 2],
        &[0, 0, 0, 0, 1],
    ];
    for (element, acc, value) in cases {
        let source = sum(element, acc, &value);
        let before = keel_ir::parse(&source).unwrap();
        let bytes = if element == "i8" { 1 } else { 2 };
        let after = optimize(&source);
        for n in LENGTHS {
            for pattern in patterns {
                let data: Vec<u8> = pattern.iter().copied().cycle().take(n * bytes).collect();
                // The sum wraps around its own type.
                let initial = match acc {
                    "i32" => Val::I32(u32::MAX - 70),
                    _ => Val::I64(u64::MAX - 70),
                };
                let run = |m: &Module| {
                    let mut interp = Interpreter::new(m);
                    let data = interp.memory_mut().alloc_bytes(&data, 8);
                    interp.call("f", &[Val::Ptr(data), Val::I64(n as u64), initial.clone()])
                };
                let expected = run(&before);
                assert!(matches!(expected, Outcome::Return(_)), "{expected:?}");
                assert_eq!(run(&after), expected, "n={n}: {after}");
            }
        }
    }
}

#[test]
fn narrow_sums_fill_whole_vectors() {
    let count = " v13 = iconst.i8 1\n v14 = icmp.eq v10, v13
 v15 = uext.i64 v14\n v16 = iadd v15, v4\n jump block1(v12, v16)";
    let plain = " v13 = uext.i64 v10\n v14 = iadd v4, v13\n jump block1(v12, v14)";
    for value in [count, plain] {
        let after = optimize(&sum("i8", "i64", value));
        assert_eq!(group(&after), 64, "{after}");
    }
}
