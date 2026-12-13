//! Public presets must preserve behavior across native targets and stage overrides.
#[path = "optimization_levels/codegen_threads.rs"]
mod codegen_threads;
#[path = "optimization_levels/compatible_flags.rs"]
mod compatible_flags;
#[path = "optimization_levels/fast_math.rs"]
mod fast_math;
#[path = "optimization_levels/loop_unroll.rs"]
mod loop_unroll;
#[path = "optimization_levels/memory_kernels.rs"]
mod memory_kernels;
#[path = "optimization_levels/opt_controls.rs"]
mod opt_controls;
#[path = "optimization_levels/profile_layout.rs"]
mod profile_layout;
#[path = "optimization_levels/verification_policy.rs"]
mod verification_policy;

use std::{fs, path::Path, process::Command};

fn invoke(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_keel"))
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn successful(dir: &Path, args: &[&str]) -> Vec<u8> {
    let output = invoke(dir, args);
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[test]
fn optimized_debug_tracks_values_without_pinning_scalars() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("optimized-debug");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("input.c"),
        r#"
        volatile int seen;
        int demo(int a, volatile int b, int c) {
            int combined = a + c;
            int dead = a * 19;
            int x = a;
            if (c) x += b;
            seen = b;
            return x + combined;
        }
        int repeated(int a, int b) {
            int x = a;
            int earlier = b + 1;
            seen = x;
            seen = earlier;
            x = b + 1;
            seen = b;
            return x + earlier;
        }
    "#,
    )
    .unwrap();
    let ir = |flags: &[&str]| {
        let mut args = vec!["cc", "input.c", "--emit-ir", "--verify-each"];
        args.extend_from_slice(flags);
        String::from_utf8(successful(&dir, &args)).unwrap()
    };
    let editable = ir(&["-g", "-O0"]);
    assert!(editable.contains("dvar \"combined\""));
    assert!(!editable.contains("dvalue "));
    let lines = ir(&["-O2", "-g", "-gline-tables-only"]);
    assert!(lines.contains("!f0:"));
    assert!(!lines.contains("dtype ") && !lines.contains("dvar ") && !lines.contains("dvalue "));
    assert_eq!(ir(&["-O2", "-gline-tables-only", "-g0"]), ir(&["-O2"]));

    for preset in ["-O1", "-O2"] {
        let source = ir(&[preset, "-gline-tables-only", "-g"]);
        assert!(source.contains("dparam \"b\""), "{source}");
        let module = keel_ir::parse(&source).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let bindings = &module.functions[0].debug_values;
        let find = |name| bindings.iter().find(|v| v.name == name).unwrap();
        assert_eq!(find("a").param, Some(0));
        assert_eq!(find("c").param, Some(2));
        assert!(find("combined").value.is_some());
        assert!(find("dead").value.is_none());
        assert!(find("x").value.is_none());
        assert_eq!(module.functions[0].num_stack_slots(), 1);
        // Reusing the earlier expression must not show x = b + 1
        // at the first store, where x still equals a.
        let repeated = &module.functions[1].debug_values;
        let get = |name| repeated.iter().find(|v| v.name == name).unwrap().value;
        assert!(get("earlier").is_some());
        assert_ne!(get("x"), get("earlier"));
    }
    for target in [
        "aarch64-apple-darwin",
        "aarch64-unknown-linux-gnu",
        "x86_64-unknown-linux-gnu",
    ] {
        for flag in ["-g", "-gline-tables-only"] {
            successful(
                &dir,
                &[
                    "cc",
                    "--target",
                    target,
                    "-O2",
                    flag,
                    "-ffunction-sections",
                    "--emit-object",
                    "input.c",
                    "-o",
                    "input.o",
                ],
            );
            let bytes = fs::read(dir.join("input.o")).unwrap();
            let has = |name: &[u8]| bytes.windows(name.len()).any(|s| s == name);
            assert!(has(b"debug_line"));
            assert_eq!(has(b"debug_loc"), flag == "-g", "{target} {flag}");
        }
    }
}

#[test]
fn optimized_debug_describes_both_pieces_of_a_struct() {
    use keel_ir::DebugBinding;
    use object::{Object, ObjectSection};

    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("debug-pairs");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("input.c"),
        r#"
        struct Pair { long a, b; };
        volatile long seen;
        long local(long a, long b) {
            struct Pair p = {a+1, b+2};
            seen = a;
            seen = b;
            return p.a + p.b + seen;
        }
        long arg(long first, struct Pair p, long last) {
            seen = first;
            seen = p.a;
            seen = p.b;
            return p.a + p.b + seen + last;
        }
        extern long hide(struct Pair *);
        long fallback(long a, long b) {
            struct Pair changed = {a+1, b+2};
            struct Pair escaped = {a+3, b+4};
            volatile struct Pair saved = {a+5, b+6};
            struct Pair early = {a, b};
            struct Pair partial = {a+7, b+8};
            if (a) changed.a += 42;
            return hide(&escaped) + changed.a + saved.b + early.a
                + *(unsigned char *)&partial.b;
        }
        "#,
    )
    .unwrap();
    let ir = |level| {
        let output = successful(
            &dir,
            &["cc", "input.c", "--emit-ir", "--verify-each", "-g", level],
        );
        let module = keel_ir::parse(std::str::from_utf8(&output).unwrap()).unwrap();
        keel_ir::verify_module(&module).unwrap();
        module
    };
    assert!(
        ir("-O0")
            .functions
            .iter()
            .all(|f| f.debug_values.is_empty())
    );
    for level in ["-O1", "-O2"] {
        let module = ir(level);
        for (f, position) in module.functions.iter().zip([None, Some(1)]) {
            assert!(f.debug_vars.is_empty());
            let p = f.debug_values.iter().find(|v| v.name == "p").unwrap();
            assert_eq!(p.param, position);
            assert!(matches!(p.value, Some(DebugBinding::Pair(_))));
        }
        let homes = &module.functions[2].debug_vars;
        assert_eq!(
            homes.iter().map(|v| v.name.as_str()).collect::<Vec<_>>(),
            ["changed", "escaped", "saved", "early", "partial"]
        );
    }

    for (target, level) in [
        ("aarch64-apple-darwin", "-O1"),
        ("aarch64-apple-darwin", "-O2"),
        ("aarch64-unknown-linux-gnu", "-O2"),
        ("x86_64-unknown-linux-gnu", "-O2"),
    ] {
        successful(
            &dir,
            &[
                "cc",
                "--target",
                target,
                level,
                "-g",
                "--emit-object",
                "input.c",
                "-o",
                "input.o",
            ],
        );
        let bytes = fs::read(dir.join("input.o")).unwrap();
        let file = object::File::parse(&*bytes).unwrap();
        let loc = file.section_by_name(".debug_loc").unwrap().data().unwrap();
        // Both the local and the byval argument survive register promotion.
        let pairs = loc
            .windows(6)
            .filter(|w| w[1..3] == [0x93, 8] && w[4..6] == [0x93, 8])
            .count();
        assert!(
            pairs >= 2,
            "{target} {level} produced {pairs} composite ranges"
        );
    }
}

#[test]
fn levels_have_distinct_pipelines_and_last_preset_wins() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("optimization-levels");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("input.c"), "static int helper(int x) { return x * 3 + 1; } int f(int x) { return helper(x) + helper(x + 1); }").unwrap();
    let ir = |flags: &[&str]| {
        let mut args = vec![
            "cc",
            "input.c",
            "--target",
            "x86_64-unknown-linux-gnu",
            "--emit-ir",
        ];
        args.extend_from_slice(flags);
        String::from_utf8(successful(&dir, &args)).unwrap()
    };
    let unoptimized = ir(&["-O0"]);
    let full = ir(&["-O3"]);
    let size = ir(&["-Os"]);
    assert!(unoptimized.contains("call @helper"), "{unoptimized}");
    assert!(size.contains("call @helper"), "{size}");
    assert!(!full.contains("call @helper"), "{full}");
    assert_eq!(full, ir(&["-O"]));
    assert_eq!(unoptimized, ir(&["-O3", "-O0"]));
    assert_eq!(full, ir(&["-O0", "-O3"]));
    for level in ["-O0", "-O1", "-O2", "-O3", "-Os"] {
        let report_name = format!("{level}.json");
        let output = successful(
            &dir,
            &[
                "cc",
                "input.c",
                "--target",
                "x86_64-unknown-linux-gnu",
                level,
                "--emit-ir",
                "--opt-report",
                &report_name,
            ],
        );
        assert_eq!(output, ir(&[level]).as_bytes());
        let report = fs::read_to_string(dir.join(&report_name)).unwrap();
        if level == "-Os" {
            assert!(!report.contains("loop-unroll"));
            assert!(!report.contains("inline-cheap-reserve"));
        }
        fs::remove_file(dir.join(report_name)).unwrap();
    }
    assert!(invoke(&dir, &["cc", "input.c", "-O4"]).status.code() == Some(1));
    for (flags, expected) in [
        (vec!["-O0"], "0 0"),
        (vec!["-O1"], "1 0"),
        (vec!["-O2"], "1 0"),
        (vec!["-O3"], "1 0"),
        (vec!["-Os"], "1 1"),
        (vec!["-Os", "-U__OPTIMIZE_SIZE__"], "1 0"),
    ] {
        fs::write(dir.join("macros.c"), "#ifdef __OPTIMIZE__\n#define SPEED 1\n#else\n#define SPEED 0\n#endif\n#ifdef __OPTIMIZE_SIZE__\n#define SIZE 1\n#else\n#define SIZE 0\n#endif\nSPEED SIZE\n").unwrap();
        let mut args = vec![
            "cc",
            "macros.c",
            "--target",
            "x86_64-unknown-linux-gnu",
            "-E",
        ];
        args.extend(flags);
        let result = String::from_utf8(successful(&dir, &args)).unwrap();
        assert!(
            result.lines().any(|line| line.trim() == expected),
            "{args:?}: {result}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn native_presets_and_stable_backends_execute_the_same_program() {
    let Some(target) = keel_ir::Target::host() else {
        return;
    };
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("optimization-levels-native");
    fs::create_dir_all(&dir).unwrap();
    let source = "static unsigned mix(unsigned x) { return (x ^ (x >> 7)) * 33u; }\nunsigned compute(unsigned n) { unsigned a=17, b=3; for(unsigned i=0;i<n;i++){a=mix(a+i); b+=a^(i*13u);} return a^b; }\nint main(void) { unsigned n=100; volatile unsigned *p=&n; return compute(*p) != 1444267299u; }\n";
    fs::write(dir.join("input.c"), source).unwrap();
    let clang = std::env::var("KEEL_CLANG").unwrap_or_else(|_| "clang".into());
    let reference = Command::new(&clang)
        .current_dir(&dir)
        .args(["-O2", "input.c", "-o", "reference"])
        .output()
        .unwrap();
    assert!(
        reference.status.success(),
        "{}",
        String::from_utf8_lossy(&reference.stderr)
    );
    assert!(
        Command::new(dir.join("reference"))
            .status()
            .unwrap()
            .success(),
        "invalid independent expected value"
    );
    // Each level runs with its preset backend. The unoptimized and Full IR
    // levels also run with every selector and allocator.
    let mut runs = Vec::new();
    for level in ["-O0", "-O1", "-O2", "-O3", "-Os"] {
        if level == "-O0" || level == "-O3" {
            for selection in ["baseline", "covers", "trees", "full"] {
                for allocation in ["fast", "full", "bounded"] {
                    runs.push(vec![
                        level,
                        "--isel-tier",
                        selection,
                        "--regalloc",
                        allocation,
                    ]);
                }
            }
        } else {
            runs.push(vec![level]);
        }
    }
    for flags in runs {
        let mut args = vec!["cc", "input.c", "--target", target.triple()];
        args.extend(&flags);
        args.extend(["--emit-object", "-o", "output.o"]);
        successful(&dir, &args);
        let result = Command::new(&clang)
            .current_dir(&dir)
            .args(["output.o", "-o", "output"])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            Command::new(dir.join("output")).status().unwrap().success(),
            "{flags:?}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn size_preset_controls_codegen_independently_of_pass_and_stage_overrides() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("size-emission-preset");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("input.c"), "long leaf(long x) { return x + 3; }\n").unwrap();
    for (flags, size) in [
        (vec!["-Os"], true),
        (vec!["-Os", "--opt-tier", "none"], true),
        (
            vec![
                "-Os",
                "-p",
                "dce",
                "--isel-tier",
                "baseline",
                "--regalloc",
                "fast",
            ],
            true,
        ),
        (vec!["-O2", "-Os"], true),
        (vec!["-Os", "-O2"], false),
        (vec!["--opt-tier", "size"], false),
    ] {
        let mut args = vec!["cc", "input.c", "--target", "x86_64-unknown-linux-gnu"];
        args.extend(flags);
        let text = String::from_utf8(successful(&dir, &args)).unwrap();
        assert_eq!(text.contains(".p2align\t4"), !size, "{args:?}: {text}");
        // Size omits the leaf frame for every selection tier.
        if size {
            assert!(!text.contains("push\trbp"), "{args:?}: {text}");
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[path = "optimization_levels/call_sites.rs"]
mod call_sites;

#[test]
fn named_modes_reach_native_emission_and_preserve_numbered_presets() {
    let dir = keel_test_support::TempDir::new("named-modes");
    fs::write(
        dir.join("input.c"),
        "long f(long x,long y) { return (x ^ -1L) * y; }\n",
    )
    .unwrap();
    fs::write(dir.join("input.keel"),"func @f(i64,i64)->i64 {\nblock0(v0:i64,v1:i64):\n v2=iconst.i64 -1\n v3=xor v0,v2\n v4=imul v3,v1\n return v4\n}\n").unwrap();
    for target in [
        "aarch64-apple-darwin",
        "aarch64-unknown-linux-gnu",
        "x86_64-unknown-linux-gnu",
    ] {
        for (mode, level) in [("no-opt", "-O0"), ("balanced", "-O2"), ("full", "-O3")] {
            let named = successful(
                dir.path(),
                &[
                    "cc",
                    "input.c",
                    "--target",
                    target,
                    "--mode",
                    mode,
                    "--emit-ir",
                ],
            );
            let numbered = successful(
                dir.path(),
                &["cc", "input.c", "--target", target, level, "--emit-ir"],
            );
            assert_eq!(named, numbered, "{target}/{mode}");
        }
        let report = format!("{target}.json");
        successful(
            dir.path(),
            &[
                "compile",
                "input.keel",
                "--mode",
                "speed",
                "--target",
                target,
                "--emit-object",
                "--codegen-report",
                &report,
                "-o",
                "one.o",
            ],
        );
        let bytes = fs::read(dir.join("one.o")).unwrap();
        successful(
            dir.path(),
            &[
                "compile",
                "input.keel",
                "--mode",
                "speed",
                "--target",
                target,
                "--codegen-threads",
                "3",
                "--emit-object",
                "-o",
                "three.o",
            ],
        );
        assert_eq!(bytes, fs::read(dir.join("three.o")).unwrap());
        let report: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join(report)).unwrap()).unwrap();
        assert_eq!(report["counters"]["direct_functions"].as_u64(), Some(1));
    }
    // Changing presets also turns direct emission off, independent of IR tier overrides.
    let standard = successful(dir.path(), &["compile", "input.keel", "-O0"]);
    let reset = successful(
        dir.path(),
        &["compile", "input.keel", "--mode", "speed", "-O0"],
    );
    assert_eq!(standard, reset);
    let bad = invoke(dir.path(), &["compile", "input.keel", "--mode", "unknown"]);
    assert!(!bad.status.success());
    let wasm = invoke(
        dir.path(),
        &[
            "compile",
            "input.keel",
            "--emit-wasm",
            "--target",
            "wasm32-unknown-unknown",
            "--mode",
            "speed",
        ],
    );
    assert!(!wasm.status.success());
    assert!(String::from_utf8_lossy(&wasm.stderr).contains("--mode"));
}
