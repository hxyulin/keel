//! Size emission preserves the SysV ABI and agrees across assembly transports.
use keel_codegen::{
    CodegenGoal, CodegenPipeline, EmissionOptions, SelectionTier, Target, regalloc::AllocationTier,
};
use object::{Object, ObjectSection, ObjectSymbol};

const SOURCE: &str = r#"
decl @side(i64) -> i64
func @leaf(i64) -> i64 {
block0(v0:i64):
 v1 = iconst.i64 3
 v2 = iadd v0, v1
 return v2
}
func @call_only(i64) -> i64 {
block0(v0:i64):
 v1 = call @side(v0)
 return v1
}
func @choose(i64, i64) -> i64 {
block0(v0:i64, v1:i64):
 v2 = call @side(v0)
 brif v2, block1, block2
block1:
 v3 = iadd v0, v2
 return v3
block2:
 v4 = isub v1, v2
 return v4
}
func @word_loop(ptr, ptr) -> i64 {
block0(v0:ptr, v1:ptr):
 jump block1
block1:
 v2 = load.i64 v0
 v3 = load.i64 v1
 v4 = xor v2, v3
 brif v4, block1, block2(v4)
block2(v5:i64):
 return v5
}
"#;

fn options(goal: CodegenGoal) -> EmissionOptions {
    let mut options = EmissionOptions::default();
    options.goal = goal;
    options
}

fn function<'a>(text: &'a str, name: &str) -> &'a str {
    text.split_once(&format!("\"{name}\":\n"))
        .unwrap()
        .1
        .split_once(&format!(".L{name}_end:"))
        .unwrap()
        .0
}

#[test]
fn size_branches_on_a_single_use_call_result_in_rax() {
    let module = keel_ir::parse(
        "decl @status() -> i32
        func @nonzero() -> i32 {
        block0:
            v0 = call @status()
            brif v0, block1, block2
        block1:
            v1 = iconst.i32 1
            return v1
        block2:
            v2 = iconst.i32 2
            return v2
        }
        func @less() -> i32 {
        block0:
            v0 = iconst.i32 4
            v1 = call @status()
            v2 = icmp.slt v1, v0
            brif v2, block1, block2
        block1:
            v3 = iconst.i32 1
            return v3
        block2:
            v4 = iconst.i32 2
            return v4
        }
        func @live() -> i32 {
        block0:
            v0 = call @status()
            brif v0, block1, block2
        block1:
            return v0
        block2:
            v1 = iconst.i32 2
            return v1
        }",
    )
    .unwrap();
    let request = keel_codegen::Request::new(
        Target::X86_64LinuxGnu,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Compact,
        },
    )
    .emission(options(CodegenGoal::Size));
    let assembly = request.text(&module).unwrap();
    assert!(function(&assembly, "nonzero").contains("\ttest\teax, eax"));
    assert!(function(&assembly, "less").contains("\tcmp\teax, 4"));
    assert!(!function(&assembly, "live").contains("\ttest\teax, eax"));
}

#[test]
fn size_calls_keep_variadic_counts_indirect_targets_and_live_inputs() {
    let module = keel_ir::parse(
        r#"
decl @read_va(i32, ...) -> i32
decl @clobber_third(i64, i64) -> i64
func @send_integer(i32, i32) -> i32 {
block0(v0: i32, v1: i32):
    v2 = call @read_va(v0, v1)
    return v2
}
func @send_double(ptr, i32, f64) -> i32 {
block0(v0: ptr, v1: i32, v2: f64):
    v3 = call_indirect v0(v1, v2) : (i32, ...) -> i32
    return v3
}
func @live_third(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = call @clobber_third(v0, v1)
    v4 = iadd v3, v2
    return v4
}
"#,
    )
    .unwrap();
    let target = Target::X86_64LinuxGnu;
    let request = keel_codegen::Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Compact,
        },
    )
    .emission(options(CodegenGoal::Size));
    let text = request.text(&module).unwrap();
    assert!(function(&text, "send_integer").contains("\txor\teax, eax"));
    let indirect = function(&text, "send_double");
    assert!(
        indirect.contains("\tmov\tal, 1") && indirect.contains("\tcall\tr10"),
        "{indirect}"
    );
    let bytes = keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap();
    assert_eq!(bytes, keel_asm::assemble_source_for(target, &text).unwrap());

    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        keel_test_support::native_program!("x86-size-typed-call-registers")
            .file("calls.o", bytes)
            .file(
                "oracle.c",
                r#"
#include <stdarg.h>
#include <stdint.h>
typedef int (*variadic)(int, ...);
int send_integer(int, int), send_double(variadic, int, double);
uint64_t live_third(uint64_t, uint64_t, uint64_t);
int read_va(int kind, ...) {
    va_list args;
    va_start(args, kind);
    int result = kind ? (int)(va_arg(args, double) * 2) : va_arg(args, int);
    va_end(args);
    return result;
}
uint64_t clobber_third(uint64_t a, uint64_t b) {
    __asm__ volatile("xor %%edx, %%edx" ::: "rdx", "cc");
    return a + b;
}
int main(void) {
    if (send_integer(0, -393) != -393) return 1;
    if (send_double(read_va, 1, -8.5) != -17) return 2;
    uint64_t third = UINT64_C(0xfedcba9876543210);
    return live_third(11, 27, third) != third + 38;
}
"#,
            )
            .link(["oracle.c", "calls.o"])
            .check();
    }
}

#[test]
fn size_omits_only_proven_conversion_and_division_checks() {
    let module = keel_ir::parse(
        r#"
func @guarded(f64) -> i64 {
block0(v0: f64):
    v1 = fconst.f64 9.223372036854776e18
    v2 = fcmp.lt v0, v1
    brif v2, block1, block2
block1:
    v3 = fptosi.i64 v0
    return v3
block2:
    v4 = iconst.i64 99
    return v4
}
func @inclusive(f64) -> i64 {
block0(v0: f64):
    v1 = fconst.f64 9.223372036854776e18
    v2 = fcmp.le v0, v1
    brif v2, block1, block2
block1:
    v3 = fptosi.i64 v0
    return v3
block2:
    v4 = iconst.i64 99
    return v4
}
func @odd(i32, i32) -> i32 {
block0(v0: i32, v1: i32):
    v2 = iconst.i32 1
    v3 = or v1, v2
    v4 = srem v0, v3
    return v4
}
func @positive(i32, i32) -> i32 {
block0(v0: i32, v1: i32):
    v2 = iconst.i32 1
    v3 = shl v2, v1
    v4 = isub v3, v2
    v5 = or v4, v2
    v6 = srem v0, v5
    return v6
}
"#,
    )
    .unwrap();
    let target = Target::X86_64LinuxGnu;
    let request = keel_codegen::Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Compact,
        },
    )
    .emission(options(CodegenGoal::Size));
    let text = request.text(&module).unwrap();
    let guarded = function(&text, "guarded");
    assert!(
        guarded.contains("\tcvttsd2si\t") && !guarded.contains("\tcmov"),
        "{guarded}"
    );
    assert!(function(&text, "inclusive").contains("\tcmov"));
    assert!(function(&text, "odd").contains("_divide"));
    assert!(!function(&text, "odd").contains("_trap"));
    assert!(!function(&text, "positive").contains("_divide"));
    assert!(!function(&text, "positive").contains("_trap"));

    let bytes = keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap();
    assert_eq!(bytes, keel_asm::assemble_source_for(target, &text).unwrap());
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        keel_test_support::native_program!("x86-size-numeric-checks")
            .file("numeric.o", bytes)
            .file(
                "oracle.c",
                r#"
#include <math.h>
#include <stdint.h>
int64_t guarded(double), inclusive(double);
int32_t odd(int32_t, int32_t), positive(int32_t, uint32_t);
int main(void) {
    if (guarded(-INFINITY) != INT64_MIN || guarded(-0x1p63) != INT64_MIN)
        return 1;
    if (guarded(0x1.fffffffffffffp62) != (INT64_MAX - 1023) || guarded(-3.75) != -3)
        return 2;
    if (guarded(NAN) != 99 || guarded(0x1p63) != 99 || inclusive(0x1p63) != INT64_MAX)
        return 3;
    if (odd(INT32_MIN, -2) != 0 || odd(37, 8) != 1)
        return 4;
    for (uint32_t shift = 0; shift < 64; ++shift) {
        int32_t divisor = ((UINT32_C(1) << (shift & 31)) - 1) | 1;
        if (positive(INT32_MIN, shift) != INT32_MIN % divisor)
            return 5;
    }
    return 0;
}
"#,
            )
            .link(["oracle.c", "numeric.o"])
            .check();
    }
}

#[test]
fn size_reserves_r10_when_lowering_uses_it_as_scratch() {
    use keel_codegen::regalloc::CallSiteAllocator;

    let source = "decl @sink(i64, i64, i64, i64, i64, i64, i64, i64) -> i64
        func @caller(ptr) -> i64 {
        block0(v0: ptr):
            v1 = load.i64 v0
            v2 = iconst.i64 8
            v3 = ptradd v0, v2
            v4 = load.i64 v3
            v5 = iconst.i64 16
            v6 = ptradd v0, v5
            v7 = load.i64 v6
            v8 = iconst.i64 24
            v9 = ptradd v0, v8
            v10 = load.i64 v9
            v11 = iconst.i64 32
            v12 = ptradd v0, v11
            v13 = load.i64 v12
            v14 = iconst.i64 40
            v15 = ptradd v0, v14
            v16 = load.i64 v15
            v17 = iconst.i64 48
            v18 = ptradd v0, v17
            v19 = load.i64 v18
            v20 = iconst.i64 56
            v21 = ptradd v0, v20
            v22 = load.i64 v21
            v23 = call @sink(v1, v4, v7, v10, v13, v16, v19, v22)
            return v23
        }";
    let allocator = CallSiteAllocator {
        base: AllocationTier::Compact,
    };
    let request = keel_codegen::Request::new(
        Target::X86_64LinuxGnu,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &allocator,
        },
    )
    .emission(options(CodegenGoal::Size));
    let assembly = |source| request.text(&keel_ir::parse(source).unwrap()).unwrap();
    let plain = assembly(source);
    let caller = function(&plain, "caller");
    let load_to_r10 = "\tmov\tr10, qword ptr";
    assert!(caller.contains(load_to_r10), "{caller}");

    let with_atomic = source
        .replace(
            "func @caller(ptr) -> i64",
            "func @caller(ptr, ptr, i128) -> i64 target_features(\"cx16\")",
        )
        .replace("block0(v0: ptr)", "block0(v0: ptr, v24: ptr, v25: i128)")
        .replace(
            "v23 = call",
            "v26 = atomic_rmw.xor relaxed v24, v25\n            v23 = call",
        );
    let atomic = assembly(&with_atomic);
    let caller = function(&atomic, "caller");
    assert!(caller.contains("cmpxchg16b"));
    assert!(!caller.contains(load_to_r10), "{caller}");
}

#[test]
fn size_outlines_register_setup_across_functions() {
    use std::fmt::Write;

    let mut source = String::from("decl @callee(i64, i64) -> i64 cc(c)\n");
    for i in 0..8 {
        writeln!(
            source,
            "func @caller{i}() -> i64 cc(c) frame_pointer {{
block0:
 v0 = iconst.i64 4294967297
 v1 = iconst.i64 8589934595
 v2 = call @callee(v0,v1)
 v3 = iconst.i64 {i}
 v4 = iadd v2,v3
 return v4
}}"
        )
        .unwrap();
    }
    let module = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let target = Target::X86_64LinuxGnu;
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Compact,
    };
    let request = keel_codegen::Request::new(target, pipeline).emission(options(CodegenGoal::Size));
    let text = request.text(&module).unwrap();
    assert_eq!(
        text.matches("\tcall\t\".Lkeel_call_setup_0\"").count(),
        8,
        "{text}"
    );
    assert!(text.contains("\tjmp\t\"callee\"@PLT"), "{text}");
    let program = request.program(&module).unwrap();
    let bytes = keel_asm::assemble_program_for(target, &program).unwrap();
    assert_eq!(bytes, keel_asm::assemble_source_for(target, &text).unwrap());
    let mut chunks = keel_asm_ir::Program::new();
    request
        .program_chunks(&module, &mut |part| chunks.append(part))
        .unwrap();
    assert_eq!(
        bytes,
        keel_asm::assemble_program_for(target, &chunks).unwrap()
    );
    let mut options = options(CodegenGoal::Size);
    options.function_sections = true;
    let isolated = request.emission(options).text(&module).unwrap();
    assert_eq!(isolated.matches("\tcall\t\"callee\"@PLT").count(), 8);
    keel_test_support::native_program!("x86-call-setup")
        .file("setup.o", bytes)
        .file(
            "oracle.c",
            r#"
#include <stdint.h>
uint64_t caller0(void), caller7(void);
uint64_t callee(uint64_t a, uint64_t b) {
    if (a != 4294967297ULL || b != 8589934595ULL) return 0;
    return 19;
}
int main(void) { return caller0() != 19 || caller7() != 26; }
"#,
        )
        .link(["oracle.c", "setup.o"])
        .check();
}

#[test]
fn size_uses_short_register_unit_adjustments() {
    let source = r#"
func @up(i64) -> i64 cc(c) {
block0(v0:i64):
 v1 = iconst.i64 1
 v2 = iadd v0,v1
 return v2
}

func @down(i64) -> i64 cc(c) {
block0(v0:i64):
 v1 = iconst.i64 1
 v2 = isub v0,v1
 return v2
}
"#;
    let module = keel_ir::parse(source).unwrap();
    let request = keel_codegen::Request::new(
        Target::X86_64LinuxGnu,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Compact,
        },
    )
    .emission(options(CodegenGoal::Size));
    let assembly = request.text(&module).unwrap();
    // An uncoalesced ADD may already be a single LEA. Test the shorter
    // in-place encoding on the instruction selected after allocation.
    assert!(
        function(&assembly, "up").contains("\tinc\t")
            || function(&assembly, "up").contains("\tlea\t"),
        "{assembly}"
    );
    assert!(
        function(&assembly, "down").contains("\tdec\t"),
        "{assembly}"
    );
    assert_eq!(
        keel_asm::assemble_program_for(Target::X86_64LinuxGnu, &request.program(&module).unwrap())
            .unwrap(),
        keel_asm::assemble_source_for(Target::X86_64LinuxGnu, &assembly).unwrap(),
    );
}

#[test]
fn size_tests_registers_against_zero_without_flags_observers() {
    let source = "
func @is_negative(i64) -> i8 uext {
block0(v0: i64):
 v1 = iconst.i64 0
 v2 = icmp.slt v0, v1
 return v2
}
";
    let request = keel_codegen::Request::new(
        Target::X86_64LinuxGnu,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Compact,
        },
    )
    .emission(options(CodegenGoal::Size));
    let module = keel_ir::parse(source).unwrap();
    let assembly = request.text(&module).unwrap();
    assert!(function(&assembly, "is_negative").contains("\ttest\t"));
    assert_eq!(
        keel_asm::assemble_program_for(Target::X86_64LinuxGnu, &request.program(&module).unwrap())
            .unwrap(),
        keel_asm::assemble_source_for(Target::X86_64LinuxGnu, &assembly).unwrap(),
    );

    let observer = source.replace("return v2", "v3 = intrinsic x86_rflags_read()\n return v2");
    let module = keel_ir::parse(&observer).unwrap();
    let assembly = request.text(&module).unwrap();
    assert!(function(&assembly, "is_negative").contains("\tcmp\t"));
}

#[test]
fn size_uses_zero_extension_for_byte_and_word_masks() {
    let request = keel_codegen::Request::new(
        Target::X86_64LinuxGnu,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Compact,
        },
    )
    .emission(options(CodegenGoal::Size));
    for (ty, mask) in [("i32", 255), ("i64", 65535)] {
        let source = format!(
            "func @low({ty}) -> {ty} {{
block0(v0: {ty}):
    v1 = iconst.{ty} {mask}
    v2 = and v0, v1
    return v2
}}"
        );
        let module = keel_ir::parse(&source).unwrap();
        let assembly = request.text(&module).unwrap();
        assert!(
            function(&assembly, "low").contains("\tmovzx\t"),
            "{assembly}"
        );

        let observer = source.replace("return v2", "v3 = intrinsic x86_rflags_read()\n return v2");
        let module = keel_ir::parse(&observer).unwrap();
        let assembly = request.text(&module).unwrap();
        assert!(function(&assembly, "low").contains("\tand\t"), "{assembly}");
    }
}

#[test]
fn size_uses_signed_bytes_for_equivalent_i32_immediates() {
    use keel_asm_ir::{Item, x86::Opcode};

    let module = keel_ir::parse(
        "func @short(i32) -> i8 uext {
        block0(v0: i32):
            v1 = iconst.i32 -128
            v2 = icmp.eq v0, v1
            return v2
        }
        func @wide(i32) -> i8 uext {
        block0(v0: i32):
            v1 = iconst.i32 -129
            v2 = icmp.eq v0, v1
            return v2
        }",
    )
    .unwrap();
    let request = keel_codegen::Request::new(
        Target::X86_64LinuxGnu,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Compact,
        },
    )
    .emission(options(CodegenGoal::Size));
    let program = request.program(&module).unwrap();
    let compare_sizes: Vec<_> = program
        .items
        .iter()
        .filter_map(|item| match item {
            Item::X86Instruction(i) if i.opcode == Opcode::Cmp => {
                keel_asm::x86::instruction_size(i).unwrap()
            }
            _ => None,
        })
        .collect();
    let [short, wide] = compare_sizes.as_slice() else {
        panic!("expected both integer comparisons");
    };
    assert!(*short <= 4, "{compare_sizes:?}");
    assert!(*wide >= 5, "{compare_sizes:?}");
}

#[test]
fn size_uses_bsf_alone_on_a_nonzero_edge() {
    let module = keel_ir::parse(
        r#"
func @guarded(i64) -> i64 cc(c) {
block0(v0:i64):
 v1 = iconst.i64 0
 v2 = icmp.eq v0, v1
 brif v2, block2, block1
block1:
 v3 = ctz v0
 return v3
block2:
 return v1
}
func @unguarded(i64) -> i64 cc(c) {
block0(v0:i64):
 brif v0, block1, block1
block1:
 v1 = ctz v0
 return v1
}
"#,
    )
    .unwrap();
    let target = Target::X86_64LinuxGnu;
    let request = keel_codegen::Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Compact,
        },
    )
    .emission(options(CodegenGoal::Size));
    let assembly = request.text(&module).unwrap();
    let guarded = function(&assembly, "guarded");
    assert!(
        guarded.contains("\tbsf\t") && !guarded.contains("\tcmove\t"),
        "{guarded}"
    );
    let unguarded = function(&assembly, "unguarded");
    assert!(
        unguarded.contains("\tbsf\t") && unguarded.contains("\tcmove\t"),
        "{unguarded}"
    );
    assert_eq!(
        keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap(),
        keel_asm::assemble_source_for(target, &assembly).unwrap(),
    );
}

#[test]
fn size_fuses_register_compare_across_lifetimes_and_keeps_memory_compare_in_place() {
    let source = r#"
func @lifetime_cmp(i64, i64) -> i64 cc(c) {
 ss0 = stack_slot 8, align 8
block0(v0: i64, v1: i64):
 v2 = stack_addr ss0
 intrinsic lifetime_start(v2)
 v3 = icmp.ult v0, v1
 intrinsic lifetime_end(v2)
 brif v3, block1(v1, v0), block1(v0, v1)
block1(v4: i64, v5: i64):
 v6 = isub v5, v4
 return v6
}
"#;
    let memory = source
        .replace("@lifetime_cmp(", "@lifetime_mem_cmp(")
        .replace(
            "v3 = icmp.ult v0, v1",
            "store v1, v2\n v7 = load.i64 v2\n v3 = icmp.ult v0, v7",
        );
    let narrow = source
        .replace("@lifetime_cmp(", "@lifetime_narrow_cmp(")
        .replace("i64", "i32");
    let framed = narrow
        .replace("@lifetime_narrow_cmp(", "@lifetime_framed_cmp(")
        .replace("cc(c) {", "cc(c) frame_pointer {");
    let module = keel_ir::parse(&format!("{source}\n{memory}\n{narrow}\n{framed}")).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let target = Target::X86_64LinuxGnu;
    let request = keel_codegen::Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Full,
        },
    );
    let speed = request.text(&module).unwrap();
    assert!(
        function(&speed, "lifetime_cmp").contains("\tset"),
        "{speed}"
    );

    let request = request.emission(options(CodegenGoal::Size));
    let text = request.text(&module).unwrap();
    let register = function(&text, "lifetime_cmp");
    assert!(register.contains("\tcmp\t"), "{register}");
    assert!(!register.contains("\tset"), "{register}");
    let memory = function(&text, "lifetime_mem_cmp");
    assert!(
        memory
            .lines()
            .any(|line| line.contains("\tcmp\t") && line.contains("qword ptr")),
        "{memory}"
    );
    assert!(memory.contains("\tset"), "{memory}");
    assert!(
        function(&text, "lifetime_narrow_cmp").contains("\tset"),
        "{text}"
    );
    assert!(
        !function(&text, "lifetime_framed_cmp").contains("\tset"),
        "{text}"
    );
    let object =
        keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap();
    assert_eq!(
        object,
        keel_asm::assemble_source_for(target, &text).unwrap()
    );
    keel_test_support::native_program!("x86-compare-lifetime")
        .file("cmp.o", object)
        .file(
            "oracle.c",
            r#"
#include <stdint.h>
uint64_t lifetime_cmp(uint64_t, uint64_t);
uint64_t lifetime_mem_cmp(uint64_t, uint64_t);
uint32_t lifetime_framed_cmp(uint32_t, uint32_t);
int main(void) {
    const uint64_t values[] = {0, 1, 19, UINT64_C(1) << 63, UINT64_MAX};
    for (unsigned i = 0; i < sizeof(values) / sizeof(*values); ++i)
        for (unsigned j = 0; j < sizeof(values) / sizeof(*values); ++j) {
            uint64_t a = values[i], b = values[j];
            uint64_t want = a < b ? a - b : b - a;
            if (lifetime_cmp(a, b) != want || lifetime_mem_cmp(a, b) != want) return 1;
            uint32_t x = a, y = b;
            if (lifetime_framed_cmp(x, y) != (x < y ? x - y : y - x)) return 2;
        }
    return 0;
}
"#,
        )
        .link(["oracle.c", "cmp.o"])
        .check();
}

#[test]
fn size_uses_short_tests_for_small_switches_with_shared_edges() {
    let module = keel_ir::parse(
        r#"
func @grouped_switch(i32) -> i64 cc(c) {
block0(v0: i32):
 v1 = iconst.i64 41
 v2 = iconst.i64 57
 v3 = iconst.i64 89
 jump block1(v0, v1)
block1(v4: i32, v5: i64):
 switch v4, block3(v5), [3: block2, 2: block3(v2), 1: block3(v2), 0: block3(v5)]
block2:
 v6 = iconst.i32 4
 jump block1(v6, v3)
block3(v7: i64):
 return v7
}
func @distinct_edges(i32) -> i64 cc(c) {
block0(v0: i32):
 v1 = iconst.i64 41
 v2 = iconst.i64 57
 v3 = iconst.i64 89
 v4 = iconst.i64 97
 jump block1(v0, v1)
block1(v5: i32, v6: i64):
 switch v5, block3(v6), [3: block2, 2: block3(v4), 1: block3(v2), 0: block3(v6)]
block2:
 v7 = iconst.i32 4
 jump block1(v7, v3)
block3(v8: i64):
 return v8
}
func @acyclic_switch(i32) -> i64 cc(c) {
block0(v0: i32):
 v1 = iconst.i64 41
 v2 = iconst.i64 57
 v3 = iconst.i64 89
 switch v0, block1(v1), [3: block1(v3), 2: block1(v2), 1: block1(v2), 0: block1(v1)]
block1(v4: i64):
 return v4
}
"#,
    )
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    let target = Target::X86_64LinuxGnu;
    let request = keel_codegen::Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Compact,
        },
    );
    let speed = request.text(&module).unwrap();
    assert!(function(&speed, "grouped_switch").contains("\tjmp\trax"));
    let request = request.emission(options(CodegenGoal::Size));
    let text = request.text(&module).unwrap();
    let grouped = function(&text, "grouped_switch");
    assert!(!grouped.contains("\tjmp\trax"), "{grouped}");
    assert!(grouped.contains("\tjbe\t"), "{grouped}");
    assert!(
        function(&text, "distinct_edges").contains("\tjmp\trax"),
        "{text}"
    );
    assert!(
        function(&text, "acyclic_switch").contains("\tjmp\trax"),
        "{text}"
    );
    let object =
        keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap();
    assert_eq!(
        object,
        keel_asm::assemble_source_for(target, &text).unwrap()
    );
    keel_test_support::native_program!("x86-grouped-switch")
        .file("switch.o", object)
        .file(
            "oracle.c",
            r#"
#include <stdint.h>
uint64_t grouped_switch(uint32_t);
uint64_t distinct_edges(uint32_t);
int main(void) {
    const uint32_t inputs[] = {0, 1, 2, 3, 4, 127, UINT32_MAX};
    const uint64_t want[] = {41, 57, 57, 89, 41, 41, 41};
    for (unsigned i = 0; i < sizeof(inputs) / sizeof(*inputs); ++i) {
        if (grouped_switch(inputs[i]) != want[i]) return 1;
        if (distinct_edges(inputs[i]) != (i == 2 ? 97 : want[i])) return 2;
    }
    return 0;
}
"#,
        )
        .link(["oracle.c", "switch.o"])
        .check();
}

#[test]
fn smaller_layout_frames_and_shared_returns_preserve_transport_parity() {
    let module = keel_ir::parse(SOURCE).unwrap();
    keel_ir::verify_module(&module).unwrap();
    for selection in [
        SelectionTier::Baseline,
        SelectionTier::Trees,
        SelectionTier::Full,
    ] {
        for allocation in [AllocationTier::Fast, AllocationTier::Full] {
            let pipeline = CodegenPipeline {
                selector: &selection,
                allocator: &allocation,
            };
            let mut objects = Vec::new();
            for goal in [CodegenGoal::Speed, CodegenGoal::Size] {
                let text = keel_codegen::Request::new(Target::X86_64LinuxGnu, pipeline)
                    .emission(options(goal))
                    .text(&module)
                    .unwrap();
                let program = keel_codegen::Request::new(Target::X86_64LinuxGnu, pipeline)
                    .emission(options(goal))
                    .program(&module)
                    .unwrap();
                let bytes = keel_asm::x86::assemble_program_object(&program).unwrap();
                assert_eq!(bytes, keel_asm::x86::assemble_object(&text).unwrap());
                let mut chunks = keel_asm_ir::Program::new();
                keel_codegen::Request::new(Target::X86_64LinuxGnu, pipeline)
                    .emission(options(goal))
                    .program_chunks(&module, &mut |p| chunks.append(p))
                    .unwrap();
                assert_eq!(
                    bytes,
                    keel_asm::x86::assemble_program_object(&chunks).unwrap()
                );
                if goal == CodegenGoal::Size {
                    assert!(!text.contains(".p2align\t4"), "{text}");
                    assert!(!text.contains(".p2align\t5"), "{text}");
                    assert!(!function(&text, "leaf").contains("rbp"), "{text}");
                    let call = function(&text, "call_only");
                    assert!(!call.contains("rbp"), "{text}");
                    assert!(
                        call.contains("push\trax") && call.contains("pop\tr10"),
                        "{text}"
                    );
                    assert!(
                        call.contains(".cfi_def_cfa_offset 16")
                            && call.contains(".cfi_def_cfa_offset 8"),
                        "{text}"
                    );
                    let shared = function(&text, "choose");
                    assert_eq!(shared.matches("\tret\n").count(), 1, "{text}");
                    assert!(shared.contains(".Lchoose_return"), "{text}");
                } else {
                    // Speed keeps a leaf's frame only without tree selection.
                    assert_eq!(
                        function(&text, "leaf").contains("push\trbp"),
                        selection == SelectionTier::Baseline,
                        "{text}"
                    );
                    assert!(text.contains(".p2align\t5"), "{text}");
                    assert_eq!(
                        text,
                        keel_codegen::compile_with_pipeline(
                            &module,
                            Target::X86_64LinuxGnu,
                            &pipeline,
                        )
                        .unwrap()
                    );
                }
                objects.push(bytes);
            }
            let code_size = |bytes: &[u8]| {
                object::File::parse(bytes)
                    .unwrap()
                    .section_by_name(".text")
                    .unwrap()
                    .size()
            };
            assert!(code_size(&objects[1]) < code_size(&objects[0]));
        }
    }
}

#[test]
fn size_forwards_adjacent_integer_call_results_in_abi_order() {
    let source = r#"
decl @single() -> i64 cc(c)

func @pair() -> (i64, i64) cc(fast) local {
block0:
 v0 = iconst.i64 10
 v1 = iconst.i64 20
 return v0, v1
}

func @fast_single() -> i64 cc(fast) local {
block0:
 v0 = call @single()
 return v0
}

func @c_pair() -> (i64, i64) cc(c) {
block0:
 v0, v1 = call @pair()
 return v0, v1
}

func @swapped_pair() -> (i64, i64) cc(c) {
block0:
 v0, v1 = call @pair()
 return v1, v0
}
"#;
    let module = crate::codegen::parse(source);
    let request = keel_codegen::Request::new(
        Target::X86_64LinuxGnu,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Compact,
        },
    )
    .emission(options(CodegenGoal::Size));
    let text = request.text(&module).unwrap();
    let return_sequence = |name| function(&text, name).split_once("\tcall\t").unwrap().1;
    for name in ["fast_single", "c_pair"] {
        assert!(!return_sequence(name).contains("\tmov\t"), "{text}");
    }
    assert!(
        return_sequence("swapped_pair").contains("\tmov\t"),
        "{text}"
    );
}

#[test]
fn size_addresses_stack_fields_without_materializing_their_base() {
    let source = r#"
func @field(i64) -> i64 cc(c) {
 ss0 = stack_slot 16, align 8
block0(v0: i64):
 v1 = stack_addr ss0
 v2 = iconst.i64 8
 v3 = ptradd v1, v2
 store volatile v0, v3
 v4 = stack_addr ss0
 v5 = ptradd v4, v2
 v6 = load.i64 volatile v5
 return v6
}
"#;
    let module = crate::codegen::parse(source);
    let request = keel_codegen::Request::new(
        Target::X86_64LinuxGnu,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Compact,
        },
    )
    .emission(options(CodegenGoal::Size));
    let text = request.text(&module).unwrap();
    let body = function(&text, "field");
    assert!(!body.contains("\tlea\t"), "{text}");
    assert_eq!(body.matches("qword ptr [rbp + -8]").count(), 2, "{text}");
}

#[test]
fn explicit_alignment_and_stack_observers_keep_their_contracts() {
    let mut module = keel_ir::parse(SOURCE).unwrap();
    module.functions[0].attrs.align = Some(64);
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Full,
    };
    let program = keel_codegen::Request::new(Target::X86_64LinuxGnu, pipeline)
        .emission(options(CodegenGoal::Size))
        .program(&module)
        .unwrap();
    let bytes = keel_asm::x86::assemble_program_object(&program).unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    assert_eq!(file.section_by_name(".text").unwrap().align(), 64);
    assert_eq!(
        file.symbols()
            .find(|s| s.name().ok() == Some("leaf"))
            .unwrap()
            .address()
            % 64,
        0
    );
    for source in [
        "func @observe() -> ptr {\nblock0:\n v0 = intrinsic frame_address()\n return v0\n}\n",
        "func @observe(i64, i64, i64, i64, i64, i64, i64) -> i64 {\nblock0(v0:i64, v1:i64, v2:i64, v3:i64, v4:i64, v5:i64, v6:i64):\n return v6\n}\n",
    ] {
        let module = keel_ir::parse(source).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let text = keel_codegen::Request::new(Target::X86_64LinuxGnu, pipeline)
            .emission(options(CodegenGoal::Size))
            .text(&module)
            .unwrap();
        assert!(text.contains("push\trbp"), "{text}");
    }
}

#[test]
fn sharing_saves_bytes_even_when_returns_need_near_jumps() {
    // Put calls before both returns, so the earlier return crosses more than
    // 127 bytes regardless of the allocator's block order.
    let mut source = SOURCE.to_owned();
    for (block, start) in [("block1", 100), ("block2", 300)] {
        let calls: String = (start..start + 64)
            .map(|i| format!(" v{i} = call @side(v0)\n"))
            .collect();
        source = source.replacen(&format!("{block}:\n"), &format!("{block}:\n{calls}"), 1);
    }
    let module = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Full,
    };
    let mut sizes = Vec::new();
    for goal in [CodegenGoal::Speed, CodegenGoal::Size] {
        let text = keel_codegen::Request::new(Target::X86_64LinuxGnu, pipeline)
            .emission(options(goal))
            .text(&module)
            .unwrap();
        let bytes = keel_asm::x86::assemble_object(&text).unwrap();
        let file = object::File::parse(bytes.as_slice()).unwrap();
        let symbol = file
            .symbols()
            .find(|s| s.name().ok() == Some("choose"))
            .unwrap();
        sizes.push(symbol.size());
        if goal == CodegenGoal::Size {
            let section = file
                .section_by_index(symbol.section_index().unwrap())
                .unwrap();
            let body =
                &section.data().unwrap()[symbol.address() as usize..][..symbol.size() as usize];
            assert!(
                body.contains(&0xe9),
                "expected a near jump to the shared return"
            );
            assert_eq!(function(&text, "choose").matches("\tret\n").count(), 1);
        }
    }
    assert!(
        sizes[1] < sizes[0],
        "near jump sharing grew the function: {sizes:?}"
    );
}

struct RbxOnly;
impl keel_codegen::regalloc::RegisterAllocator for RbxOnly {
    fn name(&self) -> &'static str {
        "rbx-only-size-test"
    }
    fn allocate(
        &self,
        input: &keel_codegen::regalloc::AllocationInput<'_>,
    ) -> keel_codegen::regalloc::Allocation {
        let pools = keel_codegen::regalloc::Pools {
            caller_saved: &[],
            callee_saved: &[3],
            float_caller_saved: &[],
            float_callee_saved: &[],
        };
        AllocationTier::Full.allocate(&keel_codegen::regalloc::AllocationInput {
            func: input.func,
            pools: &pools,
            selection: input.selection,
            is_call: input.is_call,
            returns_twice: input.returns_twice,
        })
    }
}

#[test]
fn register_only_leaf_drops_unused_call_alignment_padding() {
    let module = keel_ir::parse("func @padding_leaf(i64) -> i64 {\nblock0(v0:i64):\n v1 = iconst.i64 3\n v2 = iadd v0, v1\n return v2\n}\n").unwrap();
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &RbxOnly,
    };
    for goal in [CodegenGoal::Speed, CodegenGoal::Size] {
        let text = keel_codegen::Request::new(Target::X86_64LinuxGnu, pipeline)
            .emission(options(goal))
            .text(&module)
            .unwrap();
        assert!(text.contains("push\trbx"), "{text}");
        assert_eq!(
            text.contains("sub\trsp, 8"),
            goal == CodegenGoal::Speed,
            "{text}"
        );
        let program = keel_codegen::Request::new(Target::X86_64LinuxGnu, pipeline)
            .emission(options(goal))
            .program(&module)
            .unwrap();
        let bytes = keel_asm::x86::assemble_program_object(&program).unwrap();
        assert_eq!(bytes, keel_asm::x86::assemble_object(&text).unwrap());
    }
}

#[test]
fn spilled_load_base_is_reused_until_a_variable_shift_clobbers_it() {
    struct StackOnly;
    impl keel_codegen::regalloc::RegisterAllocator for StackOnly {
        fn name(&self) -> &'static str {
            "stack-only-size-test"
        }

        fn allocate(
            &self,
            input: &keel_codegen::regalloc::AllocationInput<'_>,
        ) -> keel_codegen::regalloc::Allocation {
            use keel_codegen::regalloc::Pools;
            AllocationTier::Full.allocate(&keel_codegen::regalloc::AllocationInput {
                pools: &Pools {
                    caller_saved: &[],
                    callee_saved: &[],
                    float_caller_saved: &[],
                    float_callee_saved: &[],
                },
                ..*input
            })
        }
    }
    let module = crate::codegen::parse(
        r#"
func @spilled_base(ptr, i32) -> i32 cc(c) {
block0(v0: ptr, v1: i32):
    v2 = load.i32 v0
    v3 = iconst.i64 4
    v4 = ptradd v0, v3
    v5 = load.i32 v4
    v6 = shl v2, v1
    v7 = iconst.i64 8
    v8 = ptradd v0, v7
    v9 = load.i32 v8
    v10 = iconst.i64 12
    v11 = ptradd v0, v10
    v12 = load.i32 v11
    v13 = iadd v5, v6
    v14 = iadd v9, v12
    v15 = iadd v13, v14
    return v15
}
"#,
    );
    let request = keel_codegen::Request::new(
        Target::X86_64LinuxGnu,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &StackOnly,
        },
    )
    .emission(options(CodegenGoal::Size));
    let text = request.text(&module).unwrap();
    let body = function(&text, "spilled_base");
    let before_and_after = body.split_once(", cl").expect("a variable shift");
    // The base is still in its argument register, so neither half reloads it.
    assert!(!body.contains("mov\trcx, qword ptr"), "{body}");
    assert_eq!(
        before_and_after.0.matches("dword ptr [rdi").count(),
        2,
        "{body}"
    );
    assert_eq!(
        before_and_after.1.matches("mov\trcx, rdi").count(),
        1,
        "{body}"
    );
    assert_eq!(
        before_and_after.1.matches("dword ptr [rcx").count(),
        2,
        "{body}"
    );
    keel_test_support::native_program!("x86-size-spilled-load-base")
        .file("optimized.s", text)
        .file(
            "driver.c",
            r#"
unsigned spilled_base(const unsigned *, unsigned);
int main(void) {
    unsigned a[] = {5, 11, 23, 41};
    for (unsigned i = 0; i < 32; ++i)
        if (spilled_base(a, i) != (a[0] << i) + a[1] + a[2] + a[3]) return 1;
    return 0;
}
"#,
        )
        .link(["optimized.s", "driver.c"])
        .check();
}

#[test]
fn size_compares_memory_at_the_load_width_only_when_the_constant_fits() {
    let source = r#"
func @tag(ptr) -> i8 uext cc(c) {
block0(v0: ptr):
    v1 = load.i8 v0
    v2 = uext.i32 v1
    v3 = iconst.i32 255
    v4 = icmp.eq v2, v3
    return v4
}
"#;
    let overflow = source
        .replace("@tag(", "@overflow(")
        .replace(" 255", " 256");
    let volatile = source
        .replace("@tag(", "@ordered(")
        .replace("load.i8", "load.i8 volatile");
    let module = crate::codegen::parse(&format!("{source}\n{overflow}\n{volatile}"));
    let request = keel_codegen::Request::new(
        Target::X86_64LinuxGnu,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Full,
        },
    )
    .emission(options(CodegenGoal::Size));
    let text = request.text(&module).unwrap();
    assert!(function(&text, "tag").contains("cmp\tbyte ptr "), "{text}");
    for name in ["overflow", "ordered"] {
        assert!(function(&text, name).contains("movzx\t"), "{text}");
    }
    assert_eq!(
        keel_asm::x86::assemble_object(&text).unwrap(),
        keel_asm::x86::assemble_program_object(&request.program(&module).unwrap()).unwrap(),
    );
}

#[test]
fn size_reads_a_null_base_that_the_memory_compare_also_takes_as_its_immediate() {
    let source = r#"
func @is_null(i64) -> i8 uext cc(c) {
block0(v0: i64):
    v1 = iconst.i64 0
    v2 = inttoptr.ptr v1
    v3 = iconst.i64 3
    v4 = shl v0, v3
    v5 = ptradd v2, v4
    v6 = load.ptr v5
    v7 = icmp.eq v6, v2
    return v7
}
"#;
    let module = crate::codegen::parse(source);
    let request = keel_codegen::Request::new(
        Target::X86_64LinuxGnu,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Full,
        },
    )
    .emission(options(CodegenGoal::Size));
    let text = request.text(&module).unwrap();
    let body = function(&text, "is_null");
    assert!(body.contains("cmp\tqword ptr ["), "{text}");
    // The compare's base register is the null pointer, built by `xor`.
    assert!(body.contains("\txor\t"), "{text}");
}

#[test]
fn size_increments_only_ordinary_same_address_memory() {
    let source = r#"
func @increment(ptr, ptr) {
block0(v0: ptr, v1: ptr):
    v2 = load.i16 trap_ub v0
    v3 = iconst.i16 1
    v4 = iadd v2, v3
    store trap_ub v4, v0
    return
}
"#;
    let other = source
        .replace("increment(", "other(")
        .replace("store trap_ub v4, v0", "store trap_ub v4, v1");
    let volatile = source
        .replace("increment(", "volatile_inc(")
        .replace("trap_ub", "volatile");
    let trapping = source
        .replace("increment(", "trapping(")
        .replace(" trap_ub", "");
    let module = crate::codegen::parse(&format!("{source}\n{other}\n{volatile}\n{trapping}"));
    let target = Target::X86_64LinuxGnu;
    let request = keel_codegen::Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Full,
        },
    )
    .emission(options(CodegenGoal::Size));
    let text = request.text(&module).unwrap();
    assert!(
        function(&text, "increment").contains("\tinc\tword ptr "),
        "{text}"
    );
    for name in ["other", "volatile_inc", "trapping"] {
        assert!(
            !function(&text, name).contains("\tinc\tword ptr "),
            "{text}"
        );
    }
    let object =
        keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap();
    assert_eq!(
        object,
        keel_asm::assemble_source_for(target, &text).unwrap()
    );
}

#[test]
fn size_folds_memory_updates_and_branches_with_the_exact_width_flags() {
    check_memory_updates(CodegenGoal::Size, AllocationTier::Compact);
}

#[test]
fn speed_folds_memory_updates_across_independent_counter_arithmetic() {
    check_memory_updates(CodegenGoal::Speed, AllocationTier::Bounded);
}

fn check_memory_updates(goal: CodegenGoal, allocator: AllocationTier) {
    let old_nonzero = r#"
func @old_nonzero(ptr) -> i32 cc(c) {
block0(v0: ptr):
    v1 = load.i16 trap_ub v0
    v2 = iconst.i16 1
    v3 = isub v1, v2
    store trap_ub v3, v0
    v4 = iconst.i16 0
    v5 = icmp.ne v1, v4
    brif v5, block1, block2
block1:
    v6 = iconst.i32 91
    return v6
block2:
    v7 = iconst.i32 27
    return v7
}
"#;
    let new_zero = old_nonzero
        .replace("old_nonzero", "new_zero")
        .replace("icmp.ne v1", "icmp.eq v3");
    let old_live = old_nonzero
        .replace("old_nonzero", "old_live")
        .replace("v6 = iconst.i32 91", "v6 = uext.i32 v1");
    let volatile = old_nonzero
        .replace("old_nonzero", "old_volatile")
        .replace("trap_ub", "volatile");
    let trapping = old_nonzero
        .replace("old_nonzero", "old_trapping")
        .replace(" trap_ub", "");
    let pointer = r#"
func @advance(ptr) cc(c) {
block0(v0: ptr):
    v1 = load.ptr trap_ub v0
    v2 = iconst.i64 16
    v3 = ptradd v1, v2
    store trap_ub v3, v0
    return
}
"#;
    // The counter shares the literal, but neither the load nor the sum.
    let counter = r#"
func @counter(ptr, i32) -> i32 cc(c) {
block0(v0: ptr, v1: i32):
    v2 = load.i32 trap_ub v0
    v3 = iconst.i32 1
    v4 = iadd v2, v3
    v5 = iadd v1, v3
    store trap_ub v4, v0
    return v5
}
"#;
    let intervening = counter
        .replace("@counter", "@intervening")
        .replace("v5 = iadd", "store trap_ub v1, v0\n    v5 = iadd");
    // The branch follows an instruction without a result.
    let stored = r#"
func @stored(ptr, ptr, i32) -> i32 cc(c) {
block0(v0: ptr, v1: ptr, v2: i32):
    v3 = load.i32 trap_ub v0
    v4 = iconst.i32 1
    v5 = iadd v3, v4
    store trap_ub v5, v0
    store trap_ub v2, v1
    brif v2, block1, block2
block1:
    return v5
block2:
    return v3
}
"#;
    let module = crate::codegen::parse(&format!(
        "{old_nonzero}\n{new_zero}\n{old_live}\n{volatile}\n{trapping}\n{pointer}\n{counter}\n{intervening}\n{stored}"
    ));
    let target = Target::X86_64LinuxGnu;
    let request = keel_codegen::Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &allocator,
        },
    )
    .emission(options(goal));
    let text = request.text(&module).unwrap();
    if goal == CodegenGoal::Speed {
        let counter = function(&text, "counter");
        assert!(counter.contains("\tinc\tdword ptr "), "{counter}");
    }
    let intervening = function(&text, "intervening");
    assert!(!intervening.contains("\tinc\tdword ptr "), "{intervening}");
    let old = function(&text, "old_nonzero");
    assert!(old.contains("\tsub\tword ptr "), "{old}");
    assert!(old.contains("\tjb\t") || old.contains("\tjae\t"), "{old}");
    let new = function(&text, "new_zero");
    assert!(new.contains("\tdec\tword ptr "), "{new}");
    assert!(new.contains("\tje\t") || new.contains("\tjne\t"), "{new}");
    let pointer = function(&text, "advance");
    assert!(
        pointer.contains("\tadd\tqword ptr ") && pointer.contains(", 16"),
        "{pointer}"
    );
    for name in ["old_live", "old_volatile", "old_trapping"] {
        assert!(
            !function(&text, name).contains("\tsub\tword ptr "),
            "{text}"
        );
    }
    let bytes = keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap();
    assert_eq!(bytes, keel_asm::assemble_source_for(target, &text).unwrap());
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        keel_test_support::native_program!(format!("x86-{goal:?}-memory-updates"))
            .file("updates.o", bytes)
            .file(
                "oracle.c",
                r#"
#include <stdint.h>
int old_nonzero(uint16_t *), new_zero(uint16_t *), old_live(uint16_t *);
int old_volatile(uint16_t *), old_trapping(uint16_t *);
void advance(char **);
uint32_t counter(uint32_t *, uint32_t), intervening(uint32_t *, uint32_t);
uint32_t stored(uint32_t *, uint32_t *, uint32_t);
int main(void) {
    uint16_t cases[] = {0, 1, 2, 0x8000, 0xffff};
    for (unsigned i = 0; i < sizeof(cases) / sizeof(cases[0]); ++i) {
        uint16_t before = cases[i], after = before - 1;
        uint16_t mem = before;
        int expected = before ? 91 : 27;
        if (old_nonzero(&mem) != expected || mem != after) return 1;
        mem = before;
        if (new_zero(&mem) != (after ? 27 : 91) || mem != after) return 2;
        mem = before;
        if (old_live(&mem) != (before ? before : 27) || mem != after) return 3;
        mem = before;
        if (old_volatile(&mem) != expected || mem != after) return 4;
        mem = before;
        if (old_trapping(&mem) != expected || mem != after) return 5;
    }
    uint32_t n = UINT32_MAX;
    if (counter(&n, 42) != 43 || n != 0) return 6;
    if (intervening(&n, 99) != 100 || n != 1) return 7;
    uint32_t copy = 5;
    if (stored(&n, &copy, 0) != 1 || n != 2 || copy != 0) return 8;
    if (stored(&n, &copy, 9) != 3 || n != 3 || copy != 9) return 9;
    char bytes[32];
    char *p = bytes;
    advance(&p);
    return p != bytes + 16;
}
"#,
            )
            .link(["oracle.c", "updates.o"])
            .check();
    }
}

#[test]
fn size_scalar_leaf_preserves_mixed_width_spills_and_cyclic_edge_copies() {
    use std::fmt::Write;

    let mut source = String::from(
        "func @mix(ptr, i64, i64, i32) -> i64 cc(c) {\n\
         block0(v0: ptr, v1: i64, v2: i64, v3: i32):\n",
    );
    let loads = 20;
    let first_word = 6;
    for i in 0..loads {
        let offset = 4 + 3 * i;
        writeln!(
            source,
            "    v{offset} = iconst.i64 {}\n    v{} = ptradd v0, v{offset}\n    v{} = load.i32 volatile v{}",
            4 * i,
            offset + 1,
            offset + 2,
            offset + 1,
        )
        .unwrap();
    }
    let mut next = 4 + 3 * loads;
    writeln!(
        source,
        "    jump block1(v1, v2, v3)\n\
         block1(v{next}: i64, v{}: i64, v{}: i32):\n\
         v{} = iconst.i32 1\n\
         v{} = isub v{}, v{}\n\
         brif v{}, block1(v{}, v{next}, v{}), block2\n\
         block2:\n\
         v{} = isub v{next}, v{}",
        next + 1,
        next + 2,
        next + 3,
        next + 4,
        next + 2,
        next + 3,
        next + 2,
        next + 1,
        next + 4,
        next + 5,
        next + 1,
    )
    .unwrap();
    let difference = next + 5;
    next += 6;
    let mut sum = first_word;
    for i in 1..loads {
        writeln!(source, "    v{next} = iadd v{sum}, v{}", first_word + 3 * i).unwrap();
        sum = next;
        next += 1;
    }
    writeln!(
        source,
        "    v{next} = uext.i64 v{sum}\n    v{} = iadd v{difference}, v{next}\n    return v{}\n}}",
        next + 1,
        next + 1,
    )
    .unwrap();

    let module = crate::codegen::parse(&source);
    let target = Target::X86_64LinuxGnu;
    let request = keel_codegen::Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Compact,
        },
    )
    .emission(options(CodegenGoal::Size));
    let text = request.text(&module).unwrap();
    assert!(
        text.lines().any(|line| {
            line.contains("\tadd\t")
                && (line.contains("dword ptr [rsp") || line.contains("dword ptr [rbp"))
        }),
        "{text}"
    );
    let bytes = keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap();
    assert_eq!(bytes, keel_asm::assemble_source_for(target, &text).unwrap());

    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        keel_test_support::native_program!("x86-size-scalar-spills")
            .file("mix.o", bytes)
            .file(
                "oracle.c",
                r#"
#include <stdint.h>
uint64_t mix(const uint32_t *, uint64_t, uint64_t, uint32_t);
int main(void) {
    uint32_t data[20];
    uint32_t sum = 0;
    for (unsigned i = 0; i < 20; ++i) {
        data[i] = UINT32_C(0xf1000001) + i * 97;
        sum += data[i];
    }
    uint64_t a = UINT64_C(0xfedcba9876543210);
    uint64_t b = UINT64_C(0x1122334455667788);
    for (unsigned n = 0; n < 10; ++n) {
        uint64_t expected = (n & 1 ? b - a : a - b) + sum;
        if (mix(data, a, b, n) != expected) return 1;
    }
    return 0;
}
"#,
            )
            .link(["oracle.c", "mix.o"])
            .check();
    }
}
