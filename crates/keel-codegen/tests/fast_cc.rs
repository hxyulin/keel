#[allow(dead_code)]
#[path = "common/native_oracle.rs"]
mod native_oracle;

use keel_codegen::regalloc::{AllocationTier, Pools};
use keel_codegen::{CodegenPipeline, SelectionTier};

const SOURCE: &str = include_str!("../../../suite/ir/llvm_import_fast_fixtures/fast.keel");
const EMPTY: Pools = Pools {
    caller_saved: &[],
    callee_saved: &[],
    float_caller_saved: &[],
    float_callee_saved: &[],
};

#[test]
fn private_fast_calls_cover_stack_args_recursion_and_spills() {
    let m = keel_ir::parse(SOURCE).unwrap();
    keel_ir::verify_module(&m).unwrap();
    for selector in [SelectionTier::Baseline, SelectionTier::Full] {
        for allocator in [AllocationTier::Fast, AllocationTier::Full] {
            let pipeline = CodegenPipeline {
                selector: &selector,
                allocator: &allocator,
            };
            for arm in [true, false] {
                let (text, program) = if arm {
                    (
                        keel_codegen::aarch64::compile_with_pipeline(&m, &EMPTY, &pipeline)
                            .unwrap(),
                        keel_codegen::aarch64::compile_program_with_pipeline(&m, &EMPTY, &pipeline)
                            .unwrap(),
                    )
                } else {
                    (
                        keel_codegen::x86_64::compile_with_pipeline(&m, &EMPTY, &pipeline).unwrap(),
                        keel_codegen::x86_64::compile_program_with_pipeline(&m, &EMPTY, &pipeline)
                            .unwrap(),
                    )
                };
                let (parsed, typed) = if arm {
                    (
                        keel_asm::assemble_object(&text).unwrap(),
                        keel_asm::assemble_program_object(&program, Default::default()).unwrap(),
                    )
                } else {
                    (
                        keel_asm::x86::assemble_object(&text).unwrap(),
                        keel_asm::x86::assemble_program_object(&program).unwrap(),
                    )
                };
                assert_eq!(parsed, typed);
            }
        }
    }
}

const LEAF: &str = "func @leaf(i64) -> i64 cc(fast) local {
block0(v0: i64):
 v1 = iconst.i64 42
 v2 = iadd v0, v1
 return v2
}";

#[test]
fn fast_leaf_omits_frame_and_retains_unwind_metadata() {
    use object::{Object, ObjectSection};
    let m = keel_ir::parse(LEAF).unwrap();
    keel_ir::verify_module(&m).unwrap();
    for selector in [SelectionTier::Baseline, SelectionTier::Full] {
        for allocator in [AllocationTier::Fast, AllocationTier::Full] {
            let pipeline = CodegenPipeline {
                selector: &selector,
                allocator: &allocator,
            };
            let arm = keel_codegen::aarch64::compile_with_pipeline(
                &m,
                &keel_codegen::aarch64::REGISTERS,
                &pipeline,
            )
            .unwrap();
            assert!(!arm.contains("stp\tx29, x30"), "{arm}");
            if selector == SelectionTier::Full {
                assert!(arm.contains("add\tx0, x0, #42"), "{arm}");
                assert!(!arm.contains("mov\tx9, x0"), "{arm}");
            }
            let program = keel_codegen::aarch64::compile_program_with_pipeline(
                &m,
                &keel_codegen::aarch64::REGISTERS,
                &pipeline,
            )
            .unwrap();
            let bytes = keel_asm::assemble_program_object(&program, Default::default()).unwrap();
            assert_eq!(bytes, keel_asm::assemble_object(&arm).unwrap());
            let file = object::File::parse(bytes.as_slice()).unwrap();
            let unwind = file
                .section_by_name("__compact_unwind")
                .unwrap()
                .data()
                .unwrap();
            assert_eq!(
                u32::from_le_bytes(unwind[12..16].try_into().unwrap()),
                0x0200_0000
            );
            let x86 = keel_codegen::x86_64::compile_with_pipeline(
                &m,
                &keel_codegen::x86_64::REGISTERS,
                &pipeline,
            )
            .unwrap();
            assert!(!x86.contains("push\trbp"), "{x86}");
            let program = keel_codegen::x86_64::compile_program_with_pipeline(
                &m,
                &keel_codegen::x86_64::REGISTERS,
                &pipeline,
            )
            .unwrap();
            let bytes = keel_asm::x86::assemble_program_object(&program).unwrap();
            assert_eq!(bytes, keel_asm::x86::assemble_object(&x86).unwrap());
            let file = object::File::parse(bytes.as_slice()).unwrap();
            assert!(file.section_by_name(".eh_frame").unwrap().size() > 0);
        }
    }
}

#[test]
fn frame_observers_calls_debug_spills_and_stack_arguments_retain_frames() {
    let mut modules = vec![
        keel_ir::parse(&LEAF.replace("cc(fast) local", "cc(c) local")).unwrap(),
        keel_ir::parse(&LEAF.replace(
            " v1 = iconst.i64 42",
            " v8 = intrinsic frame_address()\n v1 = iconst.i64 42",
        ))
        .unwrap(),
        keel_ir::parse(&LEAF.replace(
            " v1 = iconst.i64 42",
            " v8 = intrinsic stack_save()\n v1 = iconst.i64 42",
        ))
        .unwrap(),
        keel_ir::parse(&format!(
            "decl @outside()\n{}",
            LEAF.replace(
                " v1 = iconst.i64 42",
                " call @outside()\n v1 = iconst.i64 42"
            )
        ))
        .unwrap(),
        keel_ir::parse(&LEAF.replace(
            " v1 = iconst.i64 42",
            " asm \"nop\", \"\"()\n v1 = iconst.i64 42",
        ))
        .unwrap(),
    ];
    let mut debug = keel_ir::parse(LEAF).unwrap();
    debug.files.push("private-leaf.c".into());
    modules.push(debug);
    let params = (0..10)
        .map(|i| format!("v{i}: i64"))
        .collect::<Vec<_>>()
        .join(", ");
    modules.push(
        keel_ir::parse(&format!(
            "func @stack({}) -> i64 cc(fast) local {{\nblock0({params}):\n return v9\n}}",
            ["i64"; 10].join(", ")
        ))
        .unwrap(),
    );
    for m in modules {
        keel_ir::verify_module(&m).unwrap();
        let arm = keel_codegen::compile(&m, keel_codegen::Target::Aarch64AppleDarwin).unwrap();
        assert!(arm.contains("stp\tx29, x30"), "{arm}");
        // The x86 backend rejects stack intrinsics and inline asm independently.
        if let Ok(x86) = keel_codegen::compile(&m, keel_codegen::Target::X86_64LinuxGnu) {
            assert!(x86.contains("push\trbp"), "{x86}");
        }
    }
    let m = keel_ir::parse(LEAF).unwrap();
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Full,
    };
    let arm = keel_codegen::aarch64::compile_with_pipeline(&m, &EMPTY, &pipeline).unwrap();
    assert!(arm.contains("stp\tx29, x30"));
    let x86 = keel_codegen::x86_64::compile_with_pipeline(&m, &EMPTY, &pipeline).unwrap();
    assert!(x86.contains("push\trbp"));
}

#[test]
fn tls_getters_keep_lr_frame_and_argument_bank_reserved() {
    let m = keel_ir::parse("data @tls = thread_local align 8 { i64 5 }\nfunc @leaf(i64) -> i64 cc(fast) local {\nblock0(v0: i64):\n v1 = symbol_addr @tls\n v2 = load.i64 v1\n v3 = iadd v0, v2\n return v3\n}").unwrap();
    keel_ir::verify_module(&m).unwrap();
    let arm = keel_codegen::compile(&m, keel_codegen::Target::Aarch64AppleDarwin).unwrap();
    assert!(arm.contains("stp\tx29, x30"), "{arm}");
    assert!(arm.contains("mov\tx9, x0"), "{arm}");
    let x86 = keel_codegen::compile(&m, keel_codegen::Target::X86_64LinuxGnu).unwrap();
    assert!(x86.contains("push\trbp"), "{x86}");
}

/// `@helper` is called directly and through two escaped addresses.
const ADDRESSED: &str = "func @helper(i8 sext, i64, f64) -> i64 noinline local {
block0(v0: i8, v1: i64, v2: f64):
 v3 = sext.i64 v0
 v4 = fptosi.i64 v2
 v5 = iadd v3, v1
 v6 = iadd v5, v4
 return v6
}
func @direct(i64, f64) -> i64 {
block0(v0: i64, v1: f64):
 v2 = trunc.i8 v0
 v3 = call @helper(v2, v0, v1)
 return v3
}
func @address() -> ptr {
block0:
 v0 = symbol_addr @helper
 return v0
}
data @table = align 8 { ptr @helper }";

const ADDRESSED_ORACLE: &str = r#"
#include <stdint.h>
typedef int64_t (*F)(signed char, int64_t, double);
int64_t direct(int64_t, double);
F address(void);
extern F table;
int main(void) {
    F f = address();
    if (f != table) return 1;
    for (int64_t i = -300; i <= 300; i += 7) {
        signed char c = (signed char)(i * 37);
        double d = (double)i / 3;
        if (f(c, i, d) != (int64_t)c + i + (int64_t)d) return 2;
        if (direct(i, d) != (int64_t)(signed char)i + i + (int64_t)d) return 3;
    }
    return 0;
}
"#;

/// The instructions between `label` and `end`, without directives or comments.
fn thunk_instructions<'t>(text: &'t str, label: &str, end: &str) -> Vec<&'t str> {
    let body = text.split(label).nth(1).unwrap();
    body[..body.find(end).unwrap()]
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with(['.', ';', '#']) && !l.ends_with(':'))
        .collect()
}

#[test]
fn address_taken_fast_helpers_run_through_their_c_thunk() {
    let mut m = keel_ir::parse(ADDRESSED).unwrap();
    keel_opt::run_passes(&mut m, &["internal-fast-calls", "tail-calls"]).unwrap();
    keel_ir::verify_module(&m).unwrap();
    assert_eq!(m.functions[0].sig.cc, keel_ir::CallConv::Fast);
    assert!(m.functions.iter().any(|f| f.name == "helper.c"));
    let oracle = native_oracle::PreparedOracle::new("fast-thunk", ADDRESSED_ORACLE, &["-O2"]);
    for selector in [SelectionTier::Baseline, SelectionTier::Full] {
        for allocator in [AllocationTier::Fast, AllocationTier::Full] {
            let pipeline = CodegenPipeline {
                selector: &selector,
                allocator: &allocator,
            };
            let registers = &keel_codegen::aarch64::REGISTERS;
            let text =
                keel_codegen::aarch64::compile_with_pipeline(&m, registers, &pipeline).unwrap();
            // The thunk is a single jump to the fast body.
            assert_eq!(
                thunk_instructions(&text, "_helper.c:", "Lhelper.c_end:"),
                ["b\t_helper"]
            );
            let program =
                keel_codegen::aarch64::compile_program_with_pipeline(&m, registers, &pipeline)
                    .unwrap();
            let object = keel_asm::assemble_program_object(&program, Default::default()).unwrap();
            assert_eq!(keel_asm::assemble_object(&text).unwrap(), object);
            oracle.run(&object, &format!("{selector:?} {allocator:?}"));
            let x86 = keel_codegen::x86_64::compile_with_pipeline(
                &m,
                &keel_codegen::x86_64::REGISTERS,
                &pipeline,
            )
            .unwrap();
            assert_eq!(
                thunk_instructions(&x86, "\"helper.c\":", ".Lhelper.c_end:"),
                ["jmp\t\"helper\""]
            );
            keel_asm::x86::assemble_object(&x86).unwrap();
        }
    }
}

#[test]
fn forwarders_jump_only_when_arguments_are_already_placed() {
    let source = |caller: &str, callee: &str| {
        format!(
            "func @g({callee}) -> i64 noinline local {{\nblock0(v0: i8):\n v1 = sext.i64 v0\n return v1\n}}\nfunc @f({caller}) -> i64 {{\nblock0(v0: i8):\n return_call @g(v0)\n}}"
        )
    };
    for (caller, callee, jumps) in [
        ("i8 sext", "i8 sext", true),
        ("i8 sext", "i8", true),
        // `@g` relies on an extension that `@f`'s callers did not apply.
        ("i8", "i8 sext", false),
        ("i8 uext", "i8 sext", false),
    ] {
        let m = keel_ir::parse(&source(caller, callee)).unwrap();
        keel_ir::verify_module(&m).unwrap();
        let arm = keel_codegen::aarch64::compile(&m).unwrap();
        let x86 = keel_codegen::x86_64::compile(&m).unwrap();
        let arm = thunk_instructions(&arm, "_f:", "Lf_end:");
        let x86 = thunk_instructions(&x86, "\"f\":", ".Lf_end:");
        assert_eq!(arm == ["b\t_g"], jumps, "{caller} -> {callee}: {arm:?}");
        assert_eq!(
            x86 == ["jmp\t\"g\""],
            jumps,
            "{caller} -> {callee}: {x86:?}"
        );
    }
}

#[test]
fn checked_peek_matches_the_nine_instruction_leaf_shape() {
    let mut m = keel_ir::parse(include_str!("programs/checked_peek.keel")).unwrap();
    keel_opt::optimize(&mut m).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Full,
    };
    let text = keel_codegen::aarch64::compile_with_pipeline(
        &m,
        &keel_codegen::aarch64::REGISTERS,
        &pipeline,
    )
    .unwrap();
    let hot = text
        .split("Lchecked_peek_block0:")
        .nth(1)
        .unwrap()
        .split("\tret\n")
        .next()
        .unwrap();
    assert!(hot.contains("adds"), "{hot}");
    assert!(
        !hot.contains("cset")
            && !hot.contains("eor")
            && !hot.contains("stp")
            && !hot.contains("sub\tsp"),
        "{hot}"
    );
    let instructions: Vec<_> = hot
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with(';') && !line.ends_with(':'))
        .collect();
    assert_eq!(
        instructions.len(),
        8,
        "nine instructions including RET: {instructions:?}"
    );
    let program = keel_codegen::aarch64::compile_program_with_pipeline(
        &m,
        &keel_codegen::aarch64::REGISTERS,
        &pipeline,
    )
    .unwrap();
    let parsed = keel_asm::assemble_object(&text).unwrap();
    let typed = keel_asm::assemble_program_object(&program, Default::default()).unwrap();
    assert_eq!(parsed, typed);
    let oracle = native_oracle::PreparedOracle::new(
        "checked-peek",
        include_str!("programs/checked_peek.c"),
        &["-O2"],
    );
    oracle.run(&typed, "checked peek hot and panic paths");
}

const GUARDED_CONVERSION: &str = "decl @convert_slow(ptr, ptr, ptr) -> i32 cc(c)
func @convert_tagged(ptr, ptr) -> i32 cc(c) {
 ss0 = stack_slot 16, align 8
entry(v0: ptr, v1: ptr):
 v2 = iconst.i64 8
 v3 = ptradd v0, v2
 v4 = load.i8 trap_ub v3
 v5 = uext.i32 v4
 v6 = iconst.i32 3
 v7 = icmp.eq v5, v6
 brif v7, fast, slow
fast:
 v8 = load.i64 v0
 v9 = sitofp.f64 v8
 store v9, v1
 v10 = iconst.i32 1
 return v10
slow:
 v11 = stack_addr ss0
 v12 = call @convert_slow(v0, v1, v11)
 return v12
}";

#[test]
fn tagged_conversion_preserves_rounding_and_unwind_in_both_paths() {
    use keel_codegen::regalloc::{CallSiteAllocator, RegisterAllocator};
    use object::{Object, ObjectSection};
    let oracle = native_oracle::PreparedOracle::new(
        "tagged-conversion",
        r#"#include <fenv.h>
#include <stdint.h>
#pragma STDC FENV_ACCESS ON
struct tagged { int64_t payload; uint8_t tag; };
extern int convert_tagged(const struct tagged *, double *);
static unsigned slow_calls;
int convert_slow(const struct tagged *value, double *out, void *scratch) {
    *(uint8_t *)scratch = value->tag;
    *out = -*(uint8_t *)scratch;
    ++slow_calls;
    return 2;
}
int main(void) {
    const int modes[] = {FE_TONEAREST, FE_UPWARD, FE_DOWNWARD, FE_TOWARDZERO};
    const int64_t payloads[] = {1, -3, INT64_MIN, INT64_MAX, 9007199254740993LL};
    for (unsigned mode = 0; mode < sizeof(modes) / sizeof(modes[0]); ++mode) {
        if (fesetround(modes[mode])) return 1;
        for (unsigned i = 0; i < sizeof(payloads) / sizeof(payloads[0]); ++i) {
            struct tagged value = {payloads[i], 3};
            volatile int64_t payload = value.payload;
            double result = 0.0;
            if (convert_tagged(&value, &result) != 1 || result != (double)payload || slow_calls)
                return 2;
        }
    }
    struct tagged value = {45, 28};
    double result = 0.0;
    if (convert_tagged(&value, &result) != 2 || result != -28 || slow_calls != 1) return 3;
    return 0;
}
"#,
        &["-O2"],
    );
    let adapter = CallSiteAllocator {
        base: AllocationTier::Bounded,
    };
    for allowed in [true, false] {
        let source = if allowed {
            GUARDED_CONVERSION.to_owned()
        } else {
            GUARDED_CONVERSION.replace("load.i8 trap_ub", "load.i8 volatile")
        };
        let module = keel_ir::parse(&source).unwrap();
        keel_ir::verify_module(&module).unwrap();
        for allocator in [&AllocationTier::Bounded as &dyn RegisterAllocator, &adapter] {
            let pipeline = CodegenPipeline {
                selector: &SelectionTier::Full,
                allocator,
            };
            let registers = &keel_codegen::aarch64::REGISTERS;
            let text = keel_codegen::aarch64::compile_with_pipeline(&module, registers, &pipeline)
                .unwrap();
            assert_eq!(text.contains("_framed_entry"), allowed, "{text}");
            if allowed {
                let path = text.split("Lconvert_tagged_framed_entry:").next().unwrap();
                assert!(
                    path.contains(".cfi_def_cfa_offset 0") && path.contains("\tret\n"),
                    "{path}"
                );
                assert!(!path.contains("stp\tx29, x30"), "{path}");
            }
            let program =
                keel_codegen::aarch64::compile_program_with_pipeline(&module, registers, &pipeline)
                    .unwrap();
            let object = keel_asm::assemble_program_object(&program, Default::default()).unwrap();
            assert_eq!(keel_asm::assemble_object(&text).unwrap(), object);
            if allowed {
                let file = object::File::parse(object.as_slice()).unwrap();
                let unwind = file
                    .section_by_name("__compact_unwind")
                    .unwrap()
                    .data()
                    .unwrap();
                assert_eq!(
                    u32::from_le_bytes(unwind[12..16].try_into().unwrap()),
                    0x0300_0000
                );
                assert!(file.section_by_name("__eh_frame").is_some());
            }
            oracle.run(
                &object,
                if allowed {
                    "guarded fast path"
                } else {
                    "volatile fallback"
                },
            );
        }
    }
}

#[test]
fn aarch64_linux_size_leaf_reuses_its_argument_register() {
    let module = keel_ir::parse(
        "func @leaf(ptr) -> i64 {\nblock0(v0: ptr):\n v1 = load.i64 v0\n return v1\n}",
    )
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    let allocator = keel_codegen::regalloc::CallSiteAllocator {
        base: AllocationTier::Compact,
    };
    let request = keel_codegen::Request::new(
        keel_codegen::Target::Aarch64LinuxGnu,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &allocator,
        },
    );
    let default = request.text(&module).unwrap();
    assert!(default.contains("mov\tx9, x0"), "{default}");
    let mut size = keel_codegen::EmissionOptions::default();
    size.goal = keel_codegen::CodegenGoal::Size;
    let request = request.emission(size);
    let assembly = request.text(&module).unwrap();
    assert!(assembly.contains("ldr\tx0, [x0]"), "{assembly}");
    assert!(!assembly.contains("stp\tx29, x30"), "{assembly}");
    let target = keel_codegen::Target::Aarch64LinuxGnu;
    assert_eq!(
        keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap(),
        keel_asm::assemble_source_for(target, &assembly).unwrap(),
    );
}

#[test]
fn aarch64_size_stages_only_indirect_targets_overwritten_by_arguments() {
    let module = keel_ir::parse(
        r#"
func @kept(i64,ptr) -> i64 cc(c) {
block0(v0:i64, v1:ptr):
 v2 = call_indirect v1(v0) : (i64) -> i64 cc(c)
 return v2
}
func @overwritten(ptr,i64) -> i64 cc(c) {
block0(v0:ptr, v1:i64):
 v2 = call_indirect v0(v1) : (i64) -> i64 cc(c)
 return v2
}
"#,
    )
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    let allocator = keel_codegen::regalloc::CallSiteAllocator {
        base: AllocationTier::Compact,
    };
    let mut size = keel_codegen::EmissionOptions::default();
    size.goal = keel_codegen::CodegenGoal::Size;
    for target in [
        keel_codegen::Target::Aarch64AppleDarwin,
        keel_codegen::Target::Aarch64LinuxGnu,
    ] {
        let request = keel_codegen::Request::new(
            target,
            CodegenPipeline {
                selector: &SelectionTier::Full,
                allocator: &allocator,
            },
        )
        .emission(size);
        let text = request.text(&module).unwrap();
        let (kept, overwritten) = text.split_once("overwritten:").unwrap();
        assert!(kept.contains("blr\tx1"), "{kept}");
        assert!(!kept.contains("str\tx1"), "{kept}");
        assert!(overwritten.contains("blr\tx16"), "{overwritten}");
        assert!(overwritten.contains("str\tx0"), "{overwritten}");
        assert_eq!(
            keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap(),
            keel_asm::assemble_source_for(target, &text).unwrap(),
        );
    }
}

/// Four results and a ninth integer argument, which only `cc(fast)` accepts
/// together, and a narrow value without an extension.
const REMOTE: &str = "func @remote(i8, i64, i64, i64, i64, i64, i64, i64, i64, f64) -> (i64, i8, i64, f64) cc(fast) noninterposable hidden {
block0(v0: i8, v1: i64, v2: i64, v3: i64, v4: i64, v5: i64, v6: i64, v7: i64, v8: i64, v9: f64):
 v10 = iadd v1, v2
 v11 = iadd v3, v4
 v12 = iadd v5, v6
 v13 = iadd v7, v8
 v14 = iadd v10, v11
 v15 = iadd v12, v13
 v16 = iadd v14, v15
 v17 = isub v8, v1
 v18 = fadd v9, v9
 return v16, v0, v17, v18
}";

/// Values live across both calls must survive a callee that keel cannot see.
const REMOTE_CALLER: &str = "decl @remote(i8, i64, i64, i64, i64, i64, i64, i64, i64, f64) -> (i64, i8, i64, f64) cc(fast) noninterposable
func @entry(i64, f64) -> i64 {
block0(v0: i64, v1: f64):
 v2 = trunc.i8 v0
 v3 = iconst.i64 3
 v4 = imul v0, v3
 v5, v6, v7, v8 = call @remote(v2, v0, v4, v0, v4, v0, v4, v0, v4, v1)
 v9, v10, v11, v12 = call @remote(v6, v5, v7, v0, v4, v0, v4, v0, v4, v8)
 v13 = sext.i64 v10
 v14 = iadd v9, v13
 v15 = imul v11, v3
 v16 = iadd v14, v15
 v17 = fadd v12, v1
 v18 = fptosi.i64 v17
 v19 = iadd v16, v18
 v20 = iadd v19, v0
 return v20
}";

const REMOTE_ORACLE: &str = r#"
#include <stdint.h>
int64_t entry(int64_t, double);
int main(void) {
    for (int64_t x = -300; x <= 300; x++) {
        double d = (double)x / 4;
        int64_t t = 3 * x;
        int64_t sum = 4 * x + 4 * t, diff = t - x;
        int64_t sum2 = sum + diff + 3 * x + 3 * t, diff2 = t - sum;
        int64_t want = sum2 + (int8_t)x + 3 * diff2 + (int64_t)(4 * d + d) + x;
        if (entry(x, d) != want) return 1;
    }
    return 0;
}
"#;

#[test]
fn fast_calls_between_objects_agree_on_the_convention() {
    use keel_codegen::Target;
    let objects = |target| {
        [REMOTE, REMOTE_CALLER].map(|source| {
            let m = keel_ir::parse(source).unwrap();
            keel_ir::verify_module(&m).unwrap();
            let text = keel_codegen::compile(&m, target).unwrap();
            keel_asm::assemble_source_for(target, &text).unwrap()
        })
    };
    let [callee, caller] = objects(Target::X86_64LinuxGnu);
    keel_test_support::native_program!("fast-calls-between-objects")
        .file("callee.o", callee)
        .file("caller.o", caller)
        .file("oracle.c", REMOTE_ORACLE)
        .link(["-O2", "oracle.c", "caller.o", "callee.o"])
        .check();
    if !cfg!(all(target_arch = "aarch64", target_os = "macos")) {
        return;
    }
    let dir = keel_test_support::TempDir::new("fast-calls-between-objects");
    let [callee, caller] = objects(Target::Aarch64AppleDarwin);
    std::fs::write(dir.join("callee.o"), callee).unwrap();
    std::fs::write(dir.join("caller.o"), caller).unwrap();
    std::fs::write(dir.join("oracle.c"), REMOTE_ORACLE).unwrap();
    let built = std::process::Command::new("clang")
        .current_dir(dir.path())
        .args(["-O2", "oracle.c", "caller.o", "callee.o", "-o", "program"])
        .status()
        .unwrap();
    assert!(built.success());
    let run = std::process::Command::new(dir.join("program"))
        .status()
        .unwrap();
    assert!(run.success(), "{run}");
}
