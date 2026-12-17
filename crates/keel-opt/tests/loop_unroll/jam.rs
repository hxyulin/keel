use keel_ir::{InstData as D, Module, parse, verify_module};
use keel_ir_interp::{Interpreter, Outcome, Val};
use keel_opt::VectorTarget;

/// `for k in 0..m { if k >= limit { return -1 } let x = a[k]; for j in 0..n { c[j] += x * b[k][j] } }`
const NEST: &str = "func @jam(ptr,ptr,ptr,i64,i64,i64) -> i64 cc(c) {
block0(v0: ptr,v1: ptr,v2: ptr,v3: i64,v4: i64,v5: i64):
 v6 = iconst.i64 0
 jump block1(v6)
block1(v7: i64):
 v8 = icmp.ult v7,v3
 brif v8,block2,block7
block2:
 v9 = icmp.ult v7,v5
 brif v9,block3,block8
block3:
 v10 = iconst.i64 2
 v11 = shl v7,v10
 v12 = ptradd v1,v11
 v13 = load.f32 notrap v12
 v14 = imul v11,v4
 v15 = ptradd v2,v14
 jump block4(v6)
block4(v16: i64):
 v17 = icmp.ult v16,v4
 brif v17,block5,block6
block5:
 v18 = shl v16,v10
 v19 = ptradd v15,v18
 v20 = load.f32 trap_ub v19
 v21 = fmul v13,v20
 v22 = ptradd v0,v18
 v23 = load.f32 trap_ub v22
 v24 = fadd v23,v21
 store trap_ub v24,v22
 v25 = iconst.i64 1
 v26 = iadd v16,v25
 jump block4(v26)
block6:
 v27 = iconst.i64 1
 v28 = iadd v7,v27
 jump block1(v28)
block7:
 return v7
block8:
 v29 = iconst.i64 -1
 return v29
}";

/// `for k in 0..m { let row = *table[k]; for j in 0..n { c[j] += row[j] } }`
const TABLE: &str = "func @jam(ptr,ptr,i64,i64) -> i64 cc(c) {
block0(v0: ptr,v1: ptr,v2: i64,v3: i64):
 v4 = iconst.i64 0
 v5 = iconst.i64 3
 jump block1(v4)
block1(v6: i64):
 v7 = icmp.ult v6,v2
 brif v7,block2,block6
block2:
 v8 = shl v6,v5
 v9 = ptradd v1,v8
 v10 = load.ptr trap_ub v9
 v11 = load.ptr trap_ub v10
 jump block3(v4)
block3(v12: i64):
 v13 = icmp.ult v12,v3
 brif v13,block4,block5
block4:
 v14 = shl v12,v5
 v15 = ptradd v11,v14
 v16 = load.i64 trap_ub v15
 v17 = ptradd v0,v14
 v18 = load.i64 trap_ub v17
 v19 = iadd v18,v16
 store trap_ub v19,v17
 v20 = iconst.i64 1
 v21 = iadd v12,v20
 jump block3(v21)
block5:
 v22 = iconst.i64 1
 v23 = iadd v6,v22
 jump block1(v23)
block6:
 return v6
}";

fn jam(source: &str, target: VectorTarget) -> (Module, Module) {
    let before = parse(source).unwrap();
    verify_module(&before).unwrap();
    let mut after = before.clone();
    keel_opt::run_passes_for_target(&mut after, &["loop-jam"], target).unwrap();
    verify_module(&after).unwrap();
    (before, after)
}

fn stores(m: &Module) -> usize {
    let f = &m.functions[0];
    f.layout_insts()
        .filter(|&(_, i)| matches!(f.inst_data(i), D::Store { .. }))
        .count()
}

/// What `m` returns and leaves in memory, and how many loads it makes.
fn run(m: &Module, bytes: &[u8], args: impl Fn(u64) -> Vec<Val>) -> (Outcome, Vec<u8>, usize) {
    let mut interp = Interpreter::new(m).with_load_trace();
    let base = interp.memory_mut().alloc_bytes(bytes, 8);
    let outcome = interp.call("jam", &args(base));
    let memory = interp.memory().read(base, bytes.len() as u64).unwrap();
    (outcome, memory.to_vec(), interp.load_trace().len())
}

#[test]
fn jammed_floating_updates_keep_their_order() {
    let (before, after) = jam(NEST, VectorTarget::Aarch64Neon);
    assert_eq!(stores(&after), 2, "{after}");
    // A second run finds nothing more to do.
    let mut again = after.clone();
    keel_opt::run_passes_for_target(&mut again, &["loop-jam"], VectorTarget::Aarch64Neon).unwrap();
    assert_eq!(again.to_string(), after.to_string());

    for m in [0usize, 1, 3, 4, 5, 8, 11] {
        for n in [0usize, 1, 15, 16, 17, 33] {
            // The index where the bounds check fails, if it does.
            for limit in [m, 1, 2, 3, 6] {
                let (a, b) = (0, m);
                let end = b + m * n;
                // Behind the inputs, on `a`, within a row, and on a row.
                for c in [end, a, a + 1, b, b + 1, b + n, b + 2 * n + 3] {
                    // Sums of numbers this far apart depend on their order.
                    let bytes: Vec<u8> = (0..end.max(c) + n)
                        .flat_map(|i| {
                            let sign = if i % 3 == 0 { -1.0 } else { 1.0 };
                            let x = sign * (1.0 + i as f32 * 0.37) * 8f32.powi(i as i32 * 7 % 9);
                            x.to_le_bytes()
                        })
                        .collect();
                    let args = |base: u64| {
                        let at = |index: usize| Val::Ptr(base + 4 * index as u64);
                        let count = |n: usize| Val::I64(n as u64);
                        vec![at(c), at(a), at(b), count(m), count(n), count(limit)]
                    };
                    let want = run(&before, &bytes, args);
                    let got = run(&after, &bytes, args);
                    let case = format!("m={m} n={n} limit={limit} c={c}");
                    assert_eq!((&got.0, &got.1), (&want.0, &want.1), "{case}");
                    if c == end && m.min(limit) >= 4 && n >= 16 {
                        assert!(got.2 < want.2, "{case}: the new loop did not run");
                    }
                }
            }
        }
    }
}

/// The output can hold the row pointers. Those of a later iteration are then
/// wrong until the iterations before it are done, and must not be followed.
#[test]
fn loads_wait_until_the_stores_before_them_are_known_to_miss() {
    let (before, after) = jam(TABLE, VectorTarget::Aarch64Neon);
    assert_eq!(stores(&after), 2, "{after}");
    const ROWS: usize = 8;
    const N: usize = 20;
    // The table, the pointers it leads to, the rows, and a separate output.
    let (cells, rows) = (ROWS, 2 * ROWS);
    let end = rows + ROWS * N;
    for output in [end, cells, 0, rows, rows + N + 1] {
        let mut interp = [&before, &after].map(Interpreter::new);
        let results = interp.each_mut().map(|interp| {
            let base = interp.memory_mut().alloc_bytes(&vec![0; 8 * (end + N)], 8);
            let address = |index: usize| base + 8 * index as u64;
            let mut words = vec![0u64; end + N];
            for k in 0..ROWS {
                words[k] = address(cells + k);
                words[cells + k] = address(rows + k * N);
            }
            // The first row adds what makes the later pointers valid.
            if output == 0 || output == cells {
                for k in 1..ROWS {
                    words[rows + k] = words[output + k];
                    words[output + k] = 0;
                }
            }
            let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            interp.memory_mut().write(base, &bytes).unwrap();
            let count = |n: usize| Val::I64(n as u64);
            let args = [
                Val::Ptr(address(output)),
                Val::Ptr(base),
                count(ROWS),
                count(N),
            ];
            let outcome = interp.call("jam", &args);
            let memory = interp.memory().read(base, bytes.len() as u64).unwrap();
            (outcome, memory.to_vec())
        });
        assert_eq!(results[0].0, Outcome::Return(vec![Val::I64(ROWS as u64)]));
        assert_eq!(results[0], results[1], "output={output}");
    }
}

#[test]
fn inner_loops_of_different_lengths_run_alone() {
    // The inner bound is the outer counter plus sixteen.
    let source = NEST
        .replace(
            " v15 = ptradd v2,v14\n",
            " v15 = ptradd v2,v14\n v30 = iconst.i64 16\n v31 = iadd v7,v30\n",
        )
        .replace("icmp.ult v16,v4", "icmp.ult v16,v31");
    let (before, after) = jam(&source, VectorTarget::Aarch64Neon);
    assert_eq!(stores(&after), 2, "{after}");
    let bytes: Vec<u8> = (0..1024).flat_map(|i| (i as f32).to_le_bytes()).collect();
    let args = |base| {
        let counts = [9, 32, 9].map(Val::I64);
        let pointers = [4 * 900, 0, 4 * 16].map(|offset| Val::Ptr(base + offset));
        [pointers, counts].concat()
    };
    let (want, got) = (run(&before, &bytes, args), run(&after, &bytes, args));
    assert_eq!((got.0, got.1), (want.0, want.1));
}

#[test]
fn nests_outside_the_contract_stay() {
    let reject = |source: &str, target| {
        let (before, after) = jam(source, target);
        assert_eq!(before.to_string(), after.to_string(), "{target:?} {source}");
    };
    for target in [VectorTarget::Portable, VectorTarget::X86Sse2] {
        reject(NEST, target);
    }
    for (from, to) in [
        // Faults that the program can observe keep their place.
        ("load.f32 notrap v12", "load.f32 v12"),
        ("load.f32 trap_ub v19", "load.f32 v19"),
        ("load.f32 trap_ub v22", "load.f32 v22"),
        ("store trap_ub v24", "store v24"),
        ("load.f32 notrap v12", "load.f32 volatile v12"),
        ("load.f32 notrap v12", "load.f32 volatile notrap v12"),
        // The output steps by another distance than its elements have.
        ("v22 = ptradd v0,v18", "v22 = ptradd v0,v16"),
        // The output moves with the inner loop's data.
        ("v22 = ptradd v0,v18", "v22 = ptradd v19,v18"),
        // Fewer than sixteen iterations.
        (
            " v10 = iconst.i64 2\n",
            " v10 = iconst.i64 2\n v4x = iconst.i64 8\n",
        ),
        // The outer loop stores too.
        (" v14 = imul", " store trap_ub v13,v0\n v14 = imul"),
        (
            " v27 = iconst.i64 1\n",
            " v27 = iconst.i64 1\n store trap_ub v13,v0\n",
        ),
        // The inner counter survives its loop.
        ("v28 = iadd v7,v27", "v28 = iadd v16,v27"),
        // A second store.
        (
            " v25 = iconst.i64 1\n",
            " v25 = iconst.i64 1\n store trap_ub v24,v19\n",
        ),
    ] {
        assert!(NEST.contains(from), "{from}");
        let source = NEST.replace(from, to);
        // The short loop needs its bound replaced as well.
        let source = if source.contains("v4x") {
            source
                .replace("v4x", "v30")
                .replace("ult v16,v4", "ult v16,v30")
        } else {
            source
        };
        reject(&source, VectorTarget::Aarch64Neon);
    }
}

/// The jammed loop has one output and four inputs, which the vectorizer takes.
#[test]
fn jammed_loops_vectorize() {
    let mut m = parse(NEST).unwrap();
    let passes = ["loop-jam", "gvn", "dce", "gcm", "loop-vectorize"];
    keel_opt::run_passes_for_target(&mut m, &passes, VectorTarget::Aarch64Neon).unwrap();
    verify_module(&m).unwrap();
    let before = parse(NEST).unwrap();
    for n in [16usize, 29, 64] {
        let rows = 9;
        let end = rows + rows * n;
        let bytes: Vec<u8> = (0..end + n)
            .flat_map(|i| (1.5 + i as f32 * 0.73).to_le_bytes())
            .collect();
        let args = |base: u64| {
            let at = |index: usize| Val::Ptr(base + 4 * index as u64);
            let count = |n: usize| Val::I64(n as u64);
            vec![at(end), at(0), at(rows), count(rows), count(n), count(rows)]
        };
        let (want, got) = (run(&before, &bytes, args), run(&m, &bytes, args));
        assert_eq!((&got.0, &got.1), (&want.0, &want.1), "n={n}");
        assert!(got.2 * 4 < want.2, "n={n}: {} of {} loads", got.2, want.2);
    }
}
