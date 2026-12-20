//! Switch defaults, table encodings, out-of-line case argument copies and the
//! order of blocks.
use keel_codegen::{
    CodegenPipeline, SelectionTier,
    regalloc::{AllocationTier, CallSiteAllocator, RegisterAllocator},
};

#[path = "switch_edges/block_order.rs"]
mod block_order;
#[path = "switch_edges/early_copies.rs"]
mod early_copies;
#[path = "common/native_oracle.rs"]
mod native_oracle;

#[test]
fn x86_size_switch_narrows_direct_and_indexed_offsets() {
    use keel_codegen::{CodegenGoal, EmissionOptions, Request, Target};
    let cases = (37..=101)
        .filter(|case| case % 4 != 0)
        .map(|case| match case {
            37 => "37: block2(v1, v2)".into(),
            39 => "39: block2(v2, v1)".into(),
            _ => format!("{case}: block3"),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let mut source = String::new();
    for (name, cases) in [
        ("indexed", cases.as_str()),
        (
            "direct",
            "37: block2(v1, v2), 39: block2(v2, v1), 41: block3, 42: block3",
        ),
    ] {
        source.push_str(&format!(
            "func @{name}(i64, i64, i64) -> i64 cc(c) {{
block0(v0: i64, v1: i64, v2: i64):
    switch v0, block1, [{cases}]
block1:
    v3 = iconst.i64 -500
    return v3
block2(v4: i64, v5: i64):
    v6 = isub v4, v5
    return v6
block3:
    v7 = iconst.i64 712
    return v7
}}
"
        ));
    }
    let module = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let mut emission = EmissionOptions::default();
    emission.goal = CodegenGoal::Size;
    let request = Request::new(
        Target::X86_64LinuxGnu,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Compact,
        },
    )
    .emission(emission);
    let text = request.text(&module).unwrap();
    assert_eq!(
        text.matches("\tmovsx\trax, word ptr [rcx").count(),
        2,
        "{text}"
    );
    assert_eq!(
        text.matches("\tmovzx\teax, byte ptr [rcx").count(),
        1,
        "{text}"
    );
    let object =
        keel_asm::x86::assemble_program_object(&request.program(&module).unwrap()).unwrap();
    assert_eq!(object, keel_asm::x86::assemble_object(&text).unwrap());

    if Target::host() == Some(Target::X86_64LinuxGnu) {
        use std::{fs, path::Path, process::Command};
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("switch-signed-offsets");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("switch.o"), object).unwrap();
        fs::write(
            dir.join("driver.c"),
            "long indexed(long, long, long), direct(long, long, long);
int main(void) {
    for (long i = -1; i <= 102; ++i) {
        long a = i == 37 ? 52 : i == 39 ? -52 : i >= 37 && i <= 101 && i % 4 != 0 ? 712 : -500;
        long b = i == 37 ? 52 : i == 39 ? -52 : i == 41 || i == 42 ? 712 : -500;
        if (indexed(i, 81, 29) != a || direct(i, 81, 29) != b) return 1;
    }
    return indexed(0x100000025L, 81, 29) != -500;
}",
        )
        .unwrap();
        let output = Command::new("clang")
            .current_dir(&dir)
            .args(["driver.c", "switch.o", "-o", "run"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(Command::new(dir.join("run")).status().unwrap().success());
    }
}

#[test]
fn arm_size_switch_indexes_unique_targets_and_preserves_distinct_case_copies() {
    use keel_codegen::{CodegenGoal, EmissionOptions, Request, Target};
    let cases = (37..=101)
        .filter(|case| case % 4 != 0)
        .map(|case| match case {
            37 => "37: block2(v1, v2)".to_owned(),
            39 => "39: block2(v2, v1)".to_owned(),
            _ => format!("{case}: block3"),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let mut source = String::new();
    for bits in [32, 64] {
        source.push_str(&format!(
            "func @compact{bits}(i{bits}, i64, i64) -> i64 {{
block0(v0: i{bits}, v1: i64, v2: i64):
    switch v0, block1, [{cases}]
block1:
    v3 = iconst.i64 -500
    return v3
block2(v4: i64, v5: i64):
    v6 = isub v4, v5
    return v6
block3:
    v7 = iconst.i64 712
    return v7
}}
"
        ));
    }
    let module = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let mut emission = EmissionOptions::default();
    emission.goal = CodegenGoal::Size;
    let request = Request::new(
        Target::Aarch64AppleDarwin,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Compact,
        },
    )
    .emission(emission);
    let text = request.text(&module).unwrap();
    assert_eq!(text.matches("_table_offsets:\n").count(), 2, "{text}");
    assert_eq!(text.matches("\tldrb\t").count(), 2, "{text}");
    let program = request.program(&module).unwrap();
    let object =
        keel_asm::assemble_program_object(&program, keel_asm::TargetFeatures::default()).unwrap();
    assert_eq!(object, keel_asm::assemble_object(&text).unwrap());
    let oracle = native_oracle::PreparedOracle::new(
        "arm-size-switch",
        "#include <stdint.h>
        int64_t compact32(uint32_t, int64_t, int64_t);
        int64_t compact64(uint64_t, int64_t, int64_t);
        int main(void) {
          for (uint32_t x = 0; x < 110; ++x) {
            int64_t expected = x == 37 ? 52 : x == 39 ? -52
              : x >= 37 && x <= 101 && x % 4 != 0 ? 712 : -500;
            if (compact32(x, 81, 29) != expected || compact64(x, 81, 29) != expected)
              return 1;
          }
          return compact32(UINT32_MAX, 81, 29) != -500
              || compact64(UINT64_C(0x100000025), 81, 29) != -500;
        }",
        &["-O2"],
    );
    oracle.run(&object, "compact byte indices, default and case pads");
}

#[test]
fn dense_dispatch_tails_share_the_table_and_case_copies() {
    let cases = (0..64)
        .map(|case| format!("{case}: block{}(v4)", 5 + case % 12))
        .collect::<Vec<_>>()
        .join(", ");
    let mut source = format!(
        "decl @dispatch_key(i64) -> i64 cc(c)
func @dispatch(i64, i32, i64, i64) -> i64 cc(c) {{
block0(v0: i64, v1: i32, v2: i64, v3: i64):
    brif v1, block1, block2
block1:
    v6 = call @dispatch_key(v0)
    jump block3(v6, v2)
block2:
    jump block3(v0, v3)
block3(v4: i64, v5: i64):
    switch v4, block4, [{cases}]
block4:
    return v5
"
    );
    for block in 5..17 {
        source.push_str(&format!(
            "block{block}(v{}: i64):\n    return v{}\n",
            block + 2,
            block + 2
        ));
    }
    source.push('}');
    let module = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let adapter = CallSiteAllocator {
        base: AllocationTier::Bounded,
    };
    for allocator in [&AllocationTier::Bounded as &dyn RegisterAllocator, &adapter] {
        let pipeline = CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator,
        };
        let pools = &keel_codegen::x86_64::REGISTERS;
        let text = keel_codegen::x86_64::compile_with_pipeline(&module, pools, &pipeline).unwrap();
        let program =
            keel_codegen::x86_64::compile_program_with_pipeline(&module, pools, &pipeline).unwrap();
        let object = keel_asm::x86::assemble_program_object(&program).unwrap();
        assert_eq!(object, keel_asm::x86::assemble_object(&text).unwrap());
        assert_eq!(text.matches("_table:\n").count(), 1, "{text}");
        assert_eq!(text.matches("jmp\tr10").count(), 3, "{text}");

        let pools = &keel_codegen::aarch64::REGISTERS;
        let arm = keel_codegen::aarch64::compile_with_pipeline(&module, pools, &pipeline).unwrap();
        let arm_program =
            keel_codegen::aarch64::compile_program_with_pipeline(&module, pools, &pipeline)
                .unwrap();
        let arm_object =
            keel_asm::assemble_program_object(&arm_program, keel_asm::TargetFeatures::default())
                .unwrap();
        assert_eq!(arm_object, keel_asm::assemble_object(&arm).unwrap());
        assert_eq!(arm.matches("_table:\n").count(), 1, "{arm}");
        assert_eq!(arm.matches("\tbr\tx17").count(), 3, "{arm}");

        let native = if cfg!(all(target_arch = "x86_64", target_os = "linux")) {
            Some(object)
        } else if cfg!(all(target_arch = "aarch64", target_os = "macos")) {
            Some(arm_object)
        } else {
            None
        };
        if let Some(native) = native {
            run_dispatch(
                allocator.name(),
                &native,
                "long dispatch_key(long key) { return key; } long dispatch(long, int, long, long); int main(void) { for (long i = -1; i <= 64; ++i) for (int b = 0; b <= 1; ++b) if (dispatch(i,b,71,93) != (i >= 0 && i < 64 ? i : b ? 71 : 93)) return 1; return 0; }",
            );
        }
    }
}

fn run_dispatch(name: &str, object: &[u8], driver: &str) {
    use std::{fs, path::Path, process::Command};
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("switch-dispatch-{name}"));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("dispatch.o"), object).unwrap();
    fs::write(dir.join("driver.c"), driver).unwrap();
    let output = Command::new("clang")
        .current_dir(&dir)
        .args(["-O2", "driver.c", "dispatch.o", "-o", "run"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        Command::new(dir.join("run")).status().unwrap().success(),
        "{name}"
    );
}

fn dispatch_cases() -> String {
    (0..64)
        .map(|i| format!("{i}: case{i}"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[test]
fn x86_byte_dispatch_keeps_the_cursor_and_opcode_live() {
    let cases = dispatch_cases();
    let mut source = format!(
        "func @dispatch(ptr) -> i32 cc(c) {{
entry(v0: ptr):
    v1 = iconst.i64 0
    v10 = iconst.i32 0
    jump dispatch(v1, v0, v10, v0)
fetch:
    v2 = iconst.i64 1
    v3 = ptradd v8, v2
    v4 = load.i8 trap_ub v8
    v5 = uext.i32 v4
    v6 = uext.i64 v4
    v11 = iconst.i64 2
    v12 = ptradd v13, v11
    jump dispatch(v6, v3, v5, v12)
dispatch(v7: i64, v8: ptr, v9: i32, v13: ptr):
    switch v7, done, [{cases}]
done:
    v14 = load.i8 trap_ub v13
    v15 = uext.i32 v14
    v16 = iadd v9, v15
    return v16
"
    );
    for i in 0..64 {
        source.push_str(&format!("case{i}:\n    jump fetch\n"));
    }
    source.push('}');
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Bounded,
    };
    let pool = &keel_codegen::x86_64::REGISTERS;
    let retained = source.replace(
        "return v16",
        "v17 = trunc.i32 v7\n    v18 = iadd v16, v17\n    return v18",
    );
    for (name, ir, factor) in [("single", source, 1), ("retained", retained, 2)] {
        let module = keel_ir::parse(&ir).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let text = keel_codegen::x86_64::compile_with_pipeline(&module, pool, &pipeline).unwrap();
        let fetch = text
            .split_once("= ptradd")
            .unwrap()
            .1
            .split_once("\tjmp\t")
            .unwrap()
            .0;
        // An extra user of the i64 key still needs its allocated register.
        assert_eq!(
            fetch.find("\tmovzx\t").unwrap() > fetch.find("# jump").unwrap(),
            factor == 1,
            "{fetch}"
        );
        if factor == 1 {
            assert!(!fetch.contains("\tmov\t"), "{fetch}");
        }
        if cfg!(all(target_arch = "x86_64", target_os = "linux")) {
            let driver = format!(
                "int dispatch(const unsigned char *);
                int main(void) {{
                    for (int i = 64; i < 256; ++i) {{
                        unsigned char code[] = {{0, 63, 7, i, 0, 0, 0, 0, 31}};
                        if (dispatch(code) != i * {factor} + 31) return 1;
                    }}
                    return 0;
                }}"
            );
            let object = keel_asm::x86::assemble_object(&text).unwrap();
            run_dispatch(name, &object, &driver);
        }
    }
}

#[test]
fn x86_dispatch_uses_the_masked_word_as_the_wide_switch_key() {
    let cases = dispatch_cases();
    let mut source = format!(
        "func @dispatch(i64, ptr) -> i32 cc(c) {{
entry(v1: i64, v0: ptr):
    v2 = iconst.i32 0
    jump dispatch(v1, v0, v2)
fetch:
    v3 = iconst.i64 4
    v4 = ptradd v10, v3
    v5 = load.i32 trap_ub v10
    v6 = iconst.i32 127
    v7 = and v5, v6
    v8 = uext.i64 v7
    jump dispatch(v8, v4, v5)
dispatch(v9: i64, v10: ptr, v11: i32):
    switch v9, done, [{cases}]
done:
    return v11
"
    );
    for i in 0..64 {
        source.push_str(&format!("case{i}:\n    jump fetch\n"));
    }
    source.push('}');
    let module = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Bounded,
    };
    let text = keel_codegen::x86_64::compile_with_pipeline(
        &module,
        &keel_codegen::x86_64::REGISTERS,
        &pipeline,
    )
    .unwrap();
    let extension = text
        .split_once("= uext.i64")
        .unwrap()
        .1
        .split_once("# jump")
        .unwrap()
        .0;
    assert!(!extension.contains("\tmov\t"), "{extension}");
    if cfg!(all(target_arch = "x86_64", target_os = "linux")) {
        let object = keel_asm::x86::assemble_object(&text).unwrap();
        run_dispatch(
            "masked-key",
            &object,
            "unsigned dispatch(unsigned long, const unsigned *);
             int main(void) {
                 unsigned code[] = {0x80000000u, 0xffffffbfu, 0xffffffc0u};
                 return dispatch(0, code) != code[2];
             }",
        );
    }
}

#[test]
fn x86_dispatch_rebuilds_fixed_addresses_after_calls() {
    let cases = dispatch_cases();
    let mut source = format!(
        "decl @seed(ptr) -> i64 cc(c)
decl @fill(ptr, ptr, ptr, ptr, ptr) cc(c)
func @dispatch(ptr sret {{i64,i64}}, ptr byval {{i64,i64}}, ptr byval {{i64,i64,i64}}, ptr) cc(c) {{
    ss0 = stack_slot 8, align 8
entry(v0: ptr, v1: ptr, v2: ptr, v5: ptr):
    v3 = stack_addr ss0
    v4 = call @seed(v3)
    switch v4, done, [{cases}]
done:
    call @fill(v0, v1, v2, v3, v5)
    return
"
    );
    for i in 0..64 {
        source.push_str(&format!("case{i}:\n    jump done\n"));
    }
    source.push('}');
    let module = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Bounded,
    };
    let pool = keel_codegen::regalloc::Pools {
        callee_saved: &[],
        ..keel_codegen::x86_64::REGISTERS
    };
    let text = keel_codegen::x86_64::compile_with_pipeline(&module, &pool, &pipeline).unwrap();
    // The return area, both by-value arguments and the local are fixed.
    // The final pointer comes from the caller and must survive seed.
    let fill = text
        .split_once("# call @fill")
        .unwrap()
        .1
        .split_once("\tcall\t")
        .unwrap()
        .0;
    assert_eq!(fill.matches("\tlea\t").count(), 4, "{fill}");
    assert!(fill.contains("qword ptr [rbp"), "{fill}");
    if cfg!(all(target_arch = "x86_64", target_os = "linux")) {
        run_dispatch(
            "fixed-addresses",
            &keel_asm::x86::assemble_object(&text).unwrap(),
            "typedef struct { long a, b; } Pair;
             typedef struct { long x, y, z; } Triple;
             Pair dispatch(Pair, Triple, long *);
             long seed(long *slot) { *slot = 13; return 7; }
             void fill(Pair *out, Pair *in, Triple *stack, long *slot, long *input) {
                 out->a = in->b + stack->z + *input;
                 out->b = in->a + stack->x + *slot;
             }
             int main(void) {
                 long input = 19;
                 Pair p = dispatch((Pair){3, 5}, (Triple){7, 11, 17}, &input);
                 return p.a != 41 || p.b != 23;
             }",
        );
    }
}

#[test]
fn x86_dispatch_tests_spilled_conditions_in_place() {
    let cases = dispatch_cases();
    let mut source = format!(
        "decl @dispatch_key(i64) -> i64 cc(c)
func @dispatch(i32, i64, i64) -> i32 cc(c) {{
entry(v0:i32, v1:i64, v2:i64):
    v3 = call @dispatch_key(v2)
    switch v3, check, [{cases}]
check:
    brif v0, check_wide, zero
check_wide:
    brif v1, nonzero, zero
zero:
    v4 = iconst.i32 0
    return v4
nonzero:
    v5 = iconst.i32 1
    return v5
"
    );
    for case in 0..64 {
        source.push_str(&format!("case{case}:\n    jump check\n"));
    }
    source.push('}');
    let module = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let pool = keel_codegen::regalloc::Pools {
        callee_saved: &[],
        ..keel_codegen::x86_64::REGISTERS
    };
    let wrapped = CallSiteAllocator {
        base: AllocationTier::Bounded,
    };
    for allocator in [&AllocationTier::Bounded as &dyn RegisterAllocator, &wrapped] {
        let pipeline = CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator,
        };
        let text = keel_codegen::x86_64::compile_with_pipeline(&module, &pool, &pipeline).unwrap();
        for width in ["dword", "qword"] {
            assert!(
                text.lines()
                    .any(|line| line.starts_with(&format!("\tcmp\t{width} ptr [rbp"))
                        && line.ends_with("], 0")),
                "{text}"
            );
        }
        let program =
            keel_codegen::x86_64::compile_program_with_pipeline(&module, &pool, &pipeline).unwrap();
        let object = keel_asm::x86::assemble_program_object(&program).unwrap();
        assert_eq!(object, keel_asm::x86::assemble_object(&text).unwrap());
        if cfg!(all(target_arch = "x86_64", target_os = "linux")) {
            run_dispatch(
                &format!("spill-{}", allocator.name()),
                &object,
                "#include <stdint.h>
                int64_t dispatch_key(int64_t key) { return key; }
                int32_t dispatch(int32_t, int64_t, int64_t);
                int main(void) {
                    for (int64_t key = -1; key <= 64; ++key) {
                        if (dispatch(0, INT64_C(1) << 40, key) != 0) return 1;
                        if (dispatch(-1, 0, key) != 0) return 2;
                        if (dispatch(1, INT64_C(1) << 40, key) != 1) return 3;
                    }
                    return 0;
                }",
            );
        }
    }
}

#[test]
fn x86_sparse_switch_falls_through_on_the_last_match() {
    let module = keel_ir::parse(
        "func @select_case(i32) -> i32 cc(c) {
entry(v0: i32):
    switch v0, miss, [38: first, 22: second, 6: last]
first:
    v1 = iconst.i32 1
    return v1
second:
    v2 = iconst.i32 2
    return v2
last:
    v3 = iconst.i32 3
    return v3
miss:
    v4 = iconst.i32 0
    return v4
}",
    )
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Bounded,
    };
    let text = keel_codegen::x86_64::compile_with_pipeline(
        &module,
        &keel_codegen::x86_64::REGISTERS,
        &pipeline,
    )
    .unwrap();
    assert!(text.contains("\tjne\t"), "{text}");
    assert!(!text.contains("\tjmp\t"), "{text}");
    if cfg!(all(target_arch = "x86_64", target_os = "linux")) {
        let object = keel_asm::x86::assemble_object(&text).unwrap();
        run_dispatch(
            "last-match",
            &object,
            "int select_case(int);
            int main(void) {
                return select_case(38) != 1 || select_case(22) != 2 ||
                       select_case(6) != 3 || select_case(7) != 0;
            }",
        );
    }
}

#[test]
fn sparse_default_jumps_over_case_pads_on_both_targets() {
    let module = keel_ir::parse(
        "func @f(i32) -> i32 {
block0(v0: i32):
    v1 = iconst.i32 1
    switch v0, block1, [259: block2(v1), 288: block2(v0)]
block1:
    v2 = iconst.i32 0
    jump block2(v2)
block2(v3: i32):
    return v3
}",
    )
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    for selection in [SelectionTier::Baseline, SelectionTier::Full] {
        for allocation in [AllocationTier::Fast, AllocationTier::Full] {
            let pipeline = CodegenPipeline {
                selector: &selection,
                allocator: &allocation,
            };
            let arm = keel_codegen::aarch64::compile_with_pipeline(
                &module,
                &keel_codegen::aarch64::REGISTERS,
                &pipeline,
            )
            .unwrap();
            keel_asm::assemble_object(&arm).unwrap();
            let x86 = keel_codegen::x86_64::compile_with_pipeline(
                &module,
                &keel_codegen::x86_64::REGISTERS,
                &pipeline,
            )
            .unwrap();
            keel_asm::x86::assemble_object(&x86).unwrap();
            for (text, jump) in [(&arm, "b"), (&x86, "jmp")] {
                // An unmatched value traverses every comparison. The last
                // instruction before the first case pad must reach default,
                // rather than falling into the case's argument-copy path.
                let first_pad = text
                    .lines()
                    .position(|line| line.ends_with(':') && line.contains("_edge"))
                    .expect("case argument landing pad");
                let previous = text.lines().take(first_pad).last().unwrap().trim();
                let mut words = previous.split_whitespace();
                assert_eq!(words.next(), Some(jump), "{text}");
                assert!(
                    words
                        .next()
                        .unwrap()
                        .trim_matches('"')
                        .ends_with("f_block1"),
                    "{text}"
                );
            }
        }
    }
}

#[test]
fn x86_edges_whose_arguments_are_in_place_need_no_landing_pad() {
    // Both back edges pass block1's own parameter, so their copies are
    // no-ops and each branch can target block1 directly.
    let module = keel_ir::parse(
        "func @f(i32, i32, i32) -> i32 {
block0(v0: i32, v1: i32, v5: i32):
    jump block1(v1)
block1(v2: i32):
    v3 = iadd v2, v5
    brif v3, block2, block1(v2)
block2:
    switch v0, block3, [1: block1(v2), 2: block3, 3: block1(v2), 4: block3]
block3:
    return v3
}",
    )
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    for selection in [SelectionTier::Baseline, SelectionTier::Full] {
        for allocation in [AllocationTier::Fast, AllocationTier::Full] {
            let pipeline = CodegenPipeline {
                selector: &selection,
                allocator: &allocation,
            };
            let x86 = keel_codegen::x86_64::compile_with_pipeline(
                &module,
                &keel_codegen::x86_64::REGISTERS,
                &pipeline,
            )
            .unwrap();
            keel_asm::x86::assemble_object(&x86).unwrap();
            assert!(
                !x86.lines().any(|line| line.ends_with(':')
                    && (line.contains("_else") || line.contains("_edge"))),
                "{x86}"
            );
        }
    }
}

#[test]
fn masked_switches_fill_both_default_entries_before_dropping_bounds_checks() {
    use keel_codegen::{
        InstructionSelector, OptionsSelector, SelectionOptions, Target, cover::Cover,
    };
    let source = "func @bounded(i64) -> i64 cc(c) {
block0(v0:i64):
 v1 = iconst.i64 7
 v2 = and v0, v1
 switch v2, block2(v2), [1:block1(v2),2:block1(v2),3:block1(v2),4:block1(v2),5:block1(v2),6:block1(v2)]
block1(v3:i64):
 v4 = iconst.i64 10
 v5 = iadd v3, v4
 return v5
block2(v6:i64):
 v7 = iconst.i64 20
 v8 = iadd v6, v7
 return v8
}";
    let module = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let mut reference = SelectionOptions::ALL;
    reference.covers.remove(Cover::BoundedSwitch);
    for target in Target::NATIVE {
        for options in [SelectionOptions::ALL, reference] {
            let selector = OptionsSelector(options);
            let selected = selector.select(
                &module.functions[0],
                keel_codegen::select::Target::Aarch64,
                &|_| vec![],
            );
            let proven = options.covers.contains(Cover::BoundedSwitch);
            // Ablation preserves the explicit checking route.
            assert_eq!(
                selected.owner(
                    module.functions[0].block_insts(module.functions[0].entry_block().unwrap())[2]
                ),
                proven.then_some(Cover::BoundedSwitch)
            );
            let assembly = keel_codegen::compile_with_pipeline(
                &module,
                target,
                &CodegenPipeline {
                    selector: &selector,
                    allocator: &AllocationTier::Full,
                },
            )
            .unwrap();
            assert_eq!(assembly.contains("\tcmp\t"), !proven, "{assembly}");
            if Some(target) == Target::host() {
                let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
                    .join(format!("switch-range-{proven}"));
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("f.s"), assembly).unwrap();
                std::fs::write(dir.join("driver.c"), "#include <stdint.h>\nextern uint64_t bounded(uint64_t); int main(void) { uint64_t x=1; for(unsigned i=0;i<10000;i++){x^=x<<13;x^=x>>7;x^=x<<17;uint64_t k=x&7;if(bounded(x)!=k+((k>=1&&k<=6)?10:20))return 1;}return 0;}").unwrap();
                let build = std::process::Command::new("clang")
                    .current_dir(&dir)
                    .args(["f.s", "driver.c", "-o", "run"])
                    .output()
                    .unwrap();
                assert!(
                    build.status.success(),
                    "{}",
                    String::from_utf8_lossy(&build.stderr)
                );
                assert!(
                    std::process::Command::new(dir.join("run"))
                        .status()
                        .unwrap()
                        .success()
                );
            }
        }
        let unknown = keel_ir::parse(&source.replace("and v0, v1", "or v0, v1")).unwrap();
        let assembly =
            keel_codegen::compile_with_options(&unknown, target, SelectionOptions::ALL).unwrap();
        assert!(
            assembly.contains("\tcmp\t"),
            "unknown range lost bounds check: {assembly}"
        );
    }
}

#[test]
fn x86_speed_switch_pads_a_proven_large_range() {
    use keel_codegen::{CodegenGoal, EmissionOptions, Request, Target};
    use object::{Object, ObjectSection};
    let cases = (5..45)
        .filter(|case| *case != 12)
        .map(|case| format!("{case}: matched"))
        .collect::<Vec<_>>()
        .join(", ");
    let source = format!(
        "func @padded(i64) -> i64 cc(c) {{
entry(v0:i64):
 v1 = iconst.i64 63
 v2 = and v0, v1
 switch v2, default, [{cases}]
matched:
 return v2
default:
 v3 = iconst.i64 -1
 return v3
}}"
    );
    let target = Target::X86_64LinuxGnu;
    let module = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let request = Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Full,
        },
    );
    let text = request.text(&module).unwrap();
    assert!(!text.contains("\tcmp\t"), "{text}");
    assert_eq!(text.matches("\t.quad ").count(), 64, "{text}");
    assert!(text.contains("\tjmp\tqword ptr ["), "{text}");

    let mut emission = EmissionOptions::default();
    emission.goal = CodegenGoal::Size;
    let size = Request::new(target, request.pipeline).emission(emission);
    let too_wide = keel_ir::parse(&source.replace("iconst.i64 63", "iconst.i64 127")).unwrap();
    for checked in [
        size.text(&module).unwrap(),
        request.text(&too_wide).unwrap(),
    ] {
        assert!(checked.contains("\tcmp\t"), "{checked}");
    }

    let object =
        keel_asm::x86::assemble_program_object(&request.program(&module).unwrap()).unwrap();
    assert_eq!(object, keel_asm::x86::assemble_object(&text).unwrap());
    let elf = object::File::parse(object.as_slice()).unwrap();
    let table = elf.section_by_name(".data.rel.ro").unwrap();
    assert_eq!(table.size(), 64 * 8);
    assert_eq!(table.relocations().count(), 64);
    assert!(table.relocations().all(|(_, relocation)| {
        relocation.flags()
            == object::RelocationFlags::Elf {
                r_type: object::elf::R_X86_64_64,
            }
    }));
    if Target::host() == Some(target) {
        use std::{fs, path::Path, process::Command};
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("x86-padded-switch");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("switch.o"), object).unwrap();
        fs::write(
            dir.join("driver.c"),
            "#include <stdint.h>
int64_t padded(uint64_t);
int main(void) {
    for (uint64_t i = 0; i < 128; ++i) {
        int64_t k = i & 63;
        if (padded(i) != (5 <= k && k < 45 && k != 12 ? k : -1))
            return 1;
    }
    return padded(UINT64_MAX) != -1;
}",
        )
        .unwrap();
        for link_mode in ["-pie", "-no-pie"] {
            let build = Command::new("clang")
                .current_dir(&dir)
                .args([
                    link_mode,
                    "-Wl,-z,text",
                    "driver.c",
                    "switch.o",
                    "-o",
                    "run",
                ])
                .output()
                .unwrap();
            assert!(
                build.status.success(),
                "{link_mode}: {}",
                String::from_utf8_lossy(&build.stderr)
            );
            assert!(
                Command::new(dir.join("run")).status().unwrap().success(),
                "{link_mode}"
            );
        }
    } else {
        keel_test_support::skip_part!("requires x86-64 Linux");
    }
}

#[test]
fn x86_debug_switch_offsets_keep_the_input_live_and_check_the_unsigned_index() {
    use keel_codegen::{Request, Target};
    let request = Request::new(
        Target::X86_64LinuxGnu,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Full,
        },
    );
    for (min, displacement) in [(1u32, -1), (1 << 31, i32::MIN), (u32::MAX - 3, 4)] {
        let cases = (min..=min + 3)
            .map(|case| format!("{case}: matched(v0)"))
            .collect::<Vec<_>>()
            .join(", ");
        let source = format!(
            "file f0 = \"switch.c\"
func @offset(i32) -> i32 cc(c) {{
entry(v0:i32):
 switch v0, default, [{cases}] !f0:4:1
matched(v1:i32):
 return v1
default:
 v2 = iconst.i32 -1
 return v2
}}"
        );
        let module = keel_ir::parse(&source).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let text = request.text(&module).unwrap();
        let lea = text
            .lines()
            .find(|line| line.starts_with("\tlea\teax, ["))
            .unwrap();
        assert!(lea.ends_with(&format!(" + {displacement}]")), "{text}");
        assert!(text.contains("\tcmp\teax, 3\n\tja\t"), "{text}");
        assert!(text.contains("[rcx + rax * 4]"), "{text}");
        let object =
            keel_asm::x86::assemble_program_object(&request.program(&module).unwrap()).unwrap();
        assert_eq!(object, keel_asm::x86::assemble_object(&text).unwrap());
    }
}

#[test]
fn x86_tables_index_a_zero_extended_i32_in_place() {
    use keel_codegen::{SelectionOptions, Target};
    // A parameter's upper half is undefined, so the switch zero-extends it
    // into rax. An `and` wrote its register with a 32-bit instruction, so
    // the table load indexes that register.
    let source = |index: &str| {
        format!(
            "func @f(i32, i32) -> i32 cc(c) {{
block0(v0:i32, v1:i32):
 v2 = and v0, v1
 switch {index}, block5, [0:block1,1:block2,2:block3,3:block4]
block1:
 v3 = iconst.i32 11
 return v3
block2:
 v4 = iconst.i32 22
 return v4
block3:
 v5 = iconst.i32 33
 return v5
block4:
 v6 = iconst.i32 44
 return v6
block5:
 return v2
}}"
        )
    };
    for (index, copies) in [("v0", true), ("v2", false)] {
        let module = keel_ir::parse(&source(index)).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let assembly = keel_codegen::compile_with_options(
            &module,
            Target::X86_64LinuxGnu,
            SelectionOptions::ALL,
        )
        .unwrap();
        assert_eq!(
            assembly.contains("[rcx + rax * 4]"),
            copies,
            "{index}: {assembly}"
        );
        keel_asm::x86::assemble_object(&assembly).unwrap();
    }
}

#[test]
fn switch_bounds_merge_every_argument_even_from_the_same_predecessor() {
    use keel_codegen::{SelectionOptions, Target};
    let source = "func @merged(i64,i64,i32) -> i64 cc(c) {
entry(v0:i64,v1:i64,v2:i32):
 v3 = iconst.i64 7
 v4 = and v0, v3
 v5 = and v1, v3
 brif v2, dispatch(v4), dispatch(v5)
dispatch(v6:i64):
 switch v6, default, [0:valid,1:valid,2:valid,3:valid,4:valid,5:valid,6:valid,7:valid]
valid:
 return v6
default:
 v7 = iconst.i64 -1
 return v7
}";
    for (source, checked) in [
        (source.to_owned(), false),
        (source.replace("dispatch(v5)", "dispatch(v1)"), true),
    ] {
        let module = keel_ir::parse(&source).unwrap();
        keel_ir::verify_module(&module).unwrap();
        for target in Target::NATIVE {
            let text =
                keel_codegen::compile_with_options(&module, target, SelectionOptions::ALL).unwrap();
            assert_eq!(text.contains("\tcmp\t"), checked, "{text}");
        }
    }
}

#[test]
fn bounded_switches_keep_flag_definitions_for_opaque_observers() {
    use keel_codegen::{SelectionOptions, Target};
    for target in Target::NATIVE {
        let observers = if target == Target::X86_64LinuxGnu {
            vec![
                "v3 = asm \"sete %b0\", \"=r\"() -> i8\n v4 = uext.i64 v3",
                "v4 = intrinsic x86_rflags_read()",
            ]
        } else {
            vec!["v3 = asm \"cset %w0, eq\", \"=r\"() -> i8\n v4 = uext.i64 v3"]
        };
        for (index, observer) in observers.iter().enumerate() {
            let source = format!(
                "func @f(i64) -> i64 cc(c) {{\nblock0(v0:i64):\n v1 = iconst.i64 7\n v2 = and v0,v1\n switch v2, block2, [0:block1,1:block1,2:block1,3:block1,4:block1,5:block1,6:block1]\nblock1:\n {observer}\n return v4\nblock2:\n v5 = iconst.i64 13\n return v5\n}}"
            );
            let module = keel_ir::parse(&source).unwrap();
            keel_ir::verify_module(&module).unwrap();
            let assembly =
                keel_codegen::compile_with_options(&module, target, SelectionOptions::ALL).unwrap();
            assert!(
                assembly.contains("\tcmp\t"),
                "flag definition disappeared: {assembly}"
            );
            if target != Target::Aarch64AppleDarwin || Target::host() != Some(target) {
                continue;
            }
            let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join(format!("switch-opaque-flags-{index}"));
            std::fs::create_dir_all(&dir).unwrap();
            // Set EQ before calling f. Its switch must replace those flags,
            // and its case's inline assembly observes the original table CMP.
            let wrapper = "\n.globl _invoke\n_invoke:\n stp x29,x30,[sp,#-16]!\n mov x29,sp\n cmp xzr,xzr\n bl _f\n ldp x29,x30,[sp],#16\n ret\n";
            std::fs::write(dir.join("f.s"), assembly + wrapper).unwrap();
            std::fs::write(dir.join("driver.c"), "extern unsigned long invoke(unsigned long); int main(void){for(unsigned long i=0;i<256;i++){unsigned long k=i&7;unsigned long expected=k==7?13:k==6;if(invoke(i)!=expected)return 1;}return 0;}").unwrap();
            let build = std::process::Command::new("clang")
                .current_dir(&dir)
                .args(["f.s", "driver.c", "-o", "run"])
                .output()
                .unwrap();
            assert!(
                build.status.success(),
                "{}",
                String::from_utf8_lossy(&build.stderr)
            );
            assert!(
                std::process::Command::new(dir.join("run"))
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }
}

#[test]
fn aarch64_elf_labels_stay_out_of_the_c_name_space() {
    use keel_codegen::{Request, Target};
    let cases = (0..20)
        .map(|case| format!("{case}: block{}", 2 + case % 3))
        .collect::<Vec<_>>()
        .join(", ");
    let source = format!(
        "func @f(i32) -> i32 cc(c) {{
block0(v0: i32):
    switch v0, block1, [{cases}]
block1:
    trap
block2:
    v1 = iconst.i32 11
    return v1
block3:
    v2 = udiv v0, v0
    return v2
block4:
    brif v0, block2, block3
}}
func @Lf_block2(i32) -> i32 cc(c) {{
block0(v0: i32):
    return v0
}}"
    );
    let module = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    for selector in [SelectionTier::Baseline, SelectionTier::Full] {
        let pipeline = CodegenPipeline {
            selector: &selector,
            allocator: &AllocationTier::Full,
        };
        let request = Request::new(Target::Aarch64LinuxGnu, pipeline);
        let text = request.text(&module).unwrap();
        let labels = text.lines().filter(|line| line.starts_with('L'));
        assert_eq!(labels.collect::<Vec<_>>(), ["Lf_block2:"], "{text}");
        assert_eq!(
            keel_asm::assemble_source_for(Target::Aarch64LinuxGnu, &text).unwrap(),
            keel_asm::assemble_program_for(
                Target::Aarch64LinuxGnu,
                &request.program(&module).unwrap()
            )
            .unwrap()
        );
    }
}
