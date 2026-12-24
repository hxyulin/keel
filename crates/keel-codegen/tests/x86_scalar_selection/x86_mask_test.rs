//! Literal masks, zero tests and allocation-visible leaves.
use crate::codegen::{Case, EMPTY};
use keel_asm_ir::x86::{CpuLevel, Features, Register};
use keel_codegen::{
    CodegenGoal, CodegenPipeline, EmissionOptions, InstructionSelector, Request, SelectionTier,
    regalloc::{AllocationTier, Constraint, OperandKind, Pools, ValuePart},
    select::{Selection, Target},
};
const ONE: Pools = Pools {
    caller_saved: &[7],
    ..EMPTY
};
const MASKS: [i32; 7] = [0, -1, i32::MIN, 0x55555555, -1431655766, 15, 0x12345678];
fn source(name: &str, mask: i32, cc: &str, consumer: &str, live: bool) -> String {
    let tail = match consumer {
        "bool" => "v6 = uext.i32 v5\n jump block3(v6)".to_string(),
        "select" => "v6 = select v5, v1, v2\n jump block3(v6)".to_string(),
        "branch" => "brif v5, block1, block2\nblock1:\n jump block3(v1)\nblock2:\n jump block3(v2)"
            .to_string(),
        _ => unreachable!(),
    };
    format!(
        "func @{name}(i32, i32, i32) -> i32 cc(c) {{
block0(v0: i32, v1: i32, v2: i32):
 v3 = iconst.i32 {mask}
 v4 = and v0, v3
 v9 = iconst.i32 0
 v5 = icmp.{cc} v4, v9
 {tail}
block3(v7: i32):
 {}
}}\n",
        if live {
            "v8 = xor v7, v0\n return v8"
        } else {
            "return v7"
        }
    )
}

#[test]
fn loop_mask_stays_live_through_the_branch_and_its_edge_arguments() {
    let source = "func @shift_until_high(i64) -> i64 cc(c) {
block0(v0: i64):
 jump block1(v0)
block1(v1: i64):
 v2 = iconst.i64 -9187201950435737472
 v3 = and v1, v2
 brif v3, block3(v1), block2
block2:
 v4 = iadd v1, v1
 brif v4, block1(v4), block3(v4)
block3(v5: i64):
 return v5
}";
    let emit =
        |src, tier, pools| compile(src, &SelectionTier::Full, tier, pools, Features::default());
    let registers = &keel_codegen::x86_64::REGISTERS;
    let (plain, _) = emit(source, AllocationTier::Full, registers);
    assert!(plain.contains("\tand\t"), "{plain}");
    // An extra block on the backedge makes the loop too large to hoist.
    let longer = source.replace("block2:", "block2:\n jump block4\nblock4:");
    let (text, _) = emit(&longer, AllocationTier::Bounded, registers);
    assert!(text.contains("\tand\t"), "{text}");

    for (name, pools) in [("registers", registers), ("spills", &EMPTY)] {
        let (text, object) = emit(source, AllocationTier::Bounded, pools);
        let (entry, body) = text.split_once(".Lshift_until_high_block1:").unwrap();
        assert!(!body.contains("\tand\t"), "{text}");
        assert!(body.contains("\ttest\t"), "{text}");
        if !pools.caller_saved.is_empty() {
            assert!(entry.contains("\tmovabs\t"), "{text}");
            assert!(!body.contains("\tmovabs\t"), "{text}");
        }
        keel_test_support::native_program!(format!("loop-mask-{name}"))
            .file("shift.o", object)
            .file(
                "oracle.c",
                r#"
#include <stdint.h>
uint64_t shift_until_high(uint64_t);
int main(void) {
    if (shift_until_high(0) != 0) return 1;
    for (int i = 0; i < 64; ++i) {
        uint64_t x = UINT64_C(1) << i;
        if (shift_until_high(x) != (x << (7 - i % 8))) return 2;
    }
    return shift_until_high(UINT64_MAX) != UINT64_MAX;
}
"#,
            )
            .link(["oracle.c", "shift.o"])
            .check();
    }
}

#[test]
fn a_memory_mask_inside_one_byte_tests_only_that_byte() {
    let mut source = String::new();
    let mut oracle = String::from("#include <stdint.h>\n#include <string.h>\n");
    let mut checks = String::new();
    let mut expected = Vec::new();
    for bits in [16u32, 32, 64] {
        // The last mask spans two bytes, and 64-bit masks are signed 32-bit.
        for byte in 0..bits.min(32) / 8 {
            for (kind, mask) in [("one", 0x20u64 << (8 * byte)), ("two", 0x180 << (8 * byte))] {
                if mask >= 1 << (bits.min(32) - 1) {
                    continue;
                }
                let name = format!("test{bits}_{byte}_{kind}");
                source += &format!(
                    "func @{name}(ptr) -> i32 cc(c) {{
block0(v0: ptr):
 v1 = iconst.i64 24
 v2 = ptradd v0, v1
 v3 = load.i{bits} v2
 v4 = iconst.i{bits} {mask}
 v5 = and v3, v4
 brif v5, block1, block2
block1:
 v6 = iconst.i32 1
 return v6
block2:
 v7 = iconst.i32 0
 return v7
}}\n"
                );
                expected.push((name.clone(), kind == "one", 24 + byte));
                oracle += &format!("int {name}(const void *);\n");
                checks += &format!(
                    "for (int i = 0; i < 64; ++i) {{ uint64_t x = UINT64_C(1) << i; memcpy(b + 24, &x, 8); \
if ({name}(b) != ((x & UINT64_C({mask})) != 0)) return 1; }}\n"
                );
            }
        }
    }
    let (text, object) = compile(
        &source,
        &SelectionTier::Full,
        AllocationTier::Full,
        &keel_codegen::x86_64::REGISTERS,
        Features::default(),
    );
    for (name, one, offset) in expected {
        let body = text.split_once(&format!("\n\"{name}\":")).unwrap().1;
        let test = body.lines().find(|l| l.starts_with("\ttest\t")).unwrap();
        let byte = test.contains("byte ptr") && test.contains(&format!(" + {offset}], 32"));
        assert_eq!(byte, one, "{name}: {test}");
    }
    keel_test_support::native_program!("mask-test-bytes")
        .file("tests.o", object)
        .file(
            "oracle.c",
            format!("{oracle}int main(void) {{ unsigned char b[40] = {{0}};\n{checks}return 0; }}"),
        )
        .link(["oracle.c", "tests.o"])
        .check();
}

#[test]
fn byte_matches_keep_the_load_width_and_branch_arguments() {
    let source = "func @matches(ptr, i64, i64, i64) -> i64 cc(c) {
block0(v0: ptr, v1: i64, v2: i64, v3: i64):
 v4 = iconst.i64 72340172838076673
 v5 = iconst.i64 -9187201950435737472
 jump block1
block1:
 v6 = load.i64 align 1 v0
 v7 = xor v1, v6
 v8 = bnot v7
 v9 = isub v7, v4
 v10 = and v9, v8
 v11 = and v10, v5
 brif v11, block2(v2), block2(v3)
block2(v12: i64):
 return v12
}";
    let emit = |src: &str, pools: &Pools, no_sse| {
        let mut module = keel_ir::parse(src).unwrap();
        module.functions[0].attrs.x86_no_sse = no_sse;
        compile_module(
            &module,
            &SelectionTier::Full,
            AllocationTier::Bounded,
            pools,
            Features::for_level(CpuLevel::V1),
        )
    };
    let registers = &keel_codegen::x86_64::REGISTERS;
    for (name, pools) in [("registers", registers), ("spills", &EMPTY)] {
        let (text, object) = emit(source, pools, false);
        assert!(
            text.contains("\tpcmpeqb\t") && text.contains("\tpmovmskb\t"),
            "{text}"
        );
        keel_test_support::native_program!(format!("match-bytes-{name}"))
            .file("match.o", object)
            .file(
                "main.c",
                r#"
#include <stdint.h>
#include <sys/mman.h>
#include <unistd.h>
extern uint64_t matches(const unsigned char *, uint64_t, uint64_t, uint64_t);
int main(void) {
    long n = sysconf(_SC_PAGESIZE);
    if (n < 8) return 1;
    unsigned char *m = mmap(0, 2*n, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANONYMOUS, -1, 0);
    if (m == MAP_FAILED || mprotect(m+n, n, PROT_NONE)) return 2;
    unsigned char *p = m+n-8;
    const uint64_t word = UINT64_C(0x80ff7f000201fe03);
    for (int lane = -1; lane < 8; ++lane) {
        for (int i = 0; i < 8; ++i)
            p[i] = (word >> (8*i)) ^ (i == lane ? 0 : 1);
        if (matches(p, word, 42, 19) != (lane >= 0 ? 42 : 19)) return 3;
    }
    return 0;
}
"#,
            )
            .link(["main.c", "match.o"])
            .check();
    }
    assert!(!emit(source, registers, true).0.contains("pcmpeqb"));
    let loop_body = source
        .replace("block2(v3)", "block1")
        .replace(
            "v8 = bnot v7\n v9 = isub v7, v4",
            "v9 = isub v7, v4\n v8 = bnot v7",
        )
        .replace("and v9, v8", "and v8, v9");
    let (text, _) = emit(&loop_body, registers, false);
    assert!(
        text.contains(".p2align\t5\n.Lmatches_block1:") && text.contains("\tpcmpeqb\t"),
        "{text}"
    );
    for other in [
        source.replace("block2(v2)", "block2(v7)"),
        source.replace("block2(v3)", "block2(v11)"),
        source.replace("72340172838076673", "72340172838076672"),
        source.replace("-9187201950435737472", "-9187201950435737471"),
        source.replace("load.i64 align", "load.i64 volatile align"),
    ] {
        assert!(
            !emit(&other, registers, false).0.contains("pcmpeqb"),
            "{other}"
        );
    }
}

#[test]
fn a_word_scan_reuses_the_needle_and_preserves_the_first_matching_word() {
    let source = "func @scan(ptr, i64, i64) -> i64 cc(c) {
block0(v0: ptr, v1: i64, v2: i64):
 v3 = iconst.i64 72340172838076673
 v4 = iconst.i64 -9187201950435737472
 jump block1(v0, v2)
block1(v5: ptr, v6: i64):
 v7 = load.i64 align 1 v5
 v8 = xor v1, v7
 v9 = bnot v8
 v10 = isub v8, v3
 v11 = and v10, v9
 v12 = and v11, v4
 brif v12, block3, block2
block2:
 v13 = iconst.i64 8
 v14 = ptradd v5, v13
 v15 = isub v6, v13
 v16 = icmp.uge v15, v13
 brif v16, block1(v14, v15), block4
block3:
 v19 = ptrtoint.i64 v5
 v20 = isub v19, v6
 return v20
block4:
 v18 = iconst.i64 0
 return v18
}";
    let emit = |src| {
        compile(
            src,
            &SelectionTier::Full,
            AllocationTier::Bounded,
            &keel_codegen::x86_64::REGISTERS,
            Features::for_level(CpuLevel::V1),
        )
    };
    let (text, object) = emit(source);
    let (entry, body) = text.split_once(".p2align\t5").unwrap();
    assert!(
        entry.contains("\tmovq\txmm13,") && body.contains("\tpcmpeqb\txmm0, xmm13"),
        "{text}"
    );
    // Eight fixed offsets, followed by the original single-word loop.
    assert_eq!(body.matches("\tpcmpeqb\t").count(), 9, "{text}");
    let mixed = source
        .replace("ptr, i64, i64)", "ptr, i64, i64, f64)")
        .replace("v2: i64):", "v2: i64, v17: f64):");
    let (fallback, _) = emit(&mixed);
    assert!(
        fallback
            .split_once(".p2align\t5")
            .unwrap()
            .1
            .contains("\tmovq\txmm13,"),
        "{fallback}"
    );
    // A countdown that placement joins to its own latch puts the exit of the
    // scan out of line. The grouped loop then jumps there.
    let far = source
        .replace("block1(v14, v15), block4", "block1(v14, v15), block4(v4)")
        .replace(
            "block4:\n v18 = iconst.i64 0\n return v18",
            "block4(v21: i64):
 brif v21, block5, block6
block5:
 v22 = iconst.i64 57
 v23 = ushr v21, v22
 jump block4(v23)
block6:
 v18 = iconst.i64 0
 return v18",
        );
    let module = keel_ir::parse(&far).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let mut emission = EmissionOptions::default();
    emission.place_blocks = true;
    let target = keel_codegen::Target::X86_64LinuxGnu;
    let request = Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Bounded,
        },
    )
    .emission(emission);
    let placed = request.text(&module).unwrap();
    assert_eq!(placed.matches("\tpcmpeqb\t").count(), 9, "{placed}");
    assert!(
        placed.contains("\tjae\t\".Lscan_block1\"\n\tjmp\t"),
        "{placed}"
    );
    let far_object = keel_asm::assemble_source_for(target, &placed).unwrap();
    for object in [object, far_object] {
        keel_test_support::native_program!("scan-words")
            .file("scan.o", object)
            .file(
                "main.c",
                r#"
#include <stdint.h>
#include <sys/mman.h>
#include <unistd.h>
extern uint64_t scan(const unsigned char *, uint64_t, uint64_t);
int main(void) {
    long n = sysconf(_SC_PAGESIZE);
    if (n < 144) return 1;
    unsigned char *m = mmap(0, 2*n, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANONYMOUS, -1, 0);
    if (m == MAP_FAILED || mprotect(m+n, n, PROT_NONE)) return 2;
    uint64_t word = UINT64_C(0x80ff7f000201fe03);
    // Include a partial final word, exact groups, and a second group plus a tail.
    int lengths[] = {8, 32, 63, 64, 72, 128, 143};
    for (unsigned t = 0; t < sizeof lengths / sizeof lengths[0]; ++t) {
        int len = lengths[t];
        unsigned char *p = m+n-len;
        for (int i = 0; i < len; ++i)
            p[i] = (word >> (8*(i%8))) ^ 1;
        if (scan(p, word, len) != 0) return 3;
        // Vary the matching lane and leave later matches in place to check order.
        for (int off = (len/8-1)*8; off >= 0; off -= 8) {
            p[off + (off/8)%8] ^= 1;
            if (scan(p, word, len) != (uintptr_t)(p+off) - (len-off)) return 4;
        }
    }
    // A match in the first word must prevent even the second load.
    unsigned char *last = m+n-8;
    last[0] = (unsigned char)word;
    if (scan(last, word, 64) != (uintptr_t)last - 64) return 5;
    return 0;
}
"#,
            )
            .link(["main.c", "scan.o"])
            .check();
    }
}

#[test]
fn size_tests_use_the_narrowest_exact_width() {
    use keel_test_support::native_program;

    let masks: [(&str, i64, Option<u16>); 5] = [
        ("byte_mask", 255, Some(8)),
        ("short_mask", 512, Some(16)),
        ("unsigned_mask", 0x8000_0000, Some(32)),
        ("negative_mask", -97, Some(64)),
        ("wide_mask", 1 << 45, None),
    ];
    let mut source = String::new();
    for (name, mask, _) in masks {
        source.push_str(&format!(
            "func @{name}(i64) -> i32 cc(c) {{
block0(v0: i64):
    v1 = iconst.i64 {mask}
    v2 = and v0, v1
    v3 = iconst.i64 0
    v4 = icmp.ne v2, v3
    v5 = uext.i32 v4
    return v5
}}
"
        ));
    }
    let module = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let target = keel_codegen::Target::X86_64LinuxGnu;
    let mut options = EmissionOptions::default();
    options.goal = CodegenGoal::Size;
    let request = Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Compact,
        },
    )
    .emission(options);
    let text = request.text(&module).unwrap();
    let object =
        keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap();
    assert_eq!(
        object,
        keel_asm::assemble_source_for(target, &text).unwrap()
    );
    for (name, _, width) in masks {
        let (_, body) = text.split_once(&format!("\"{name}\":")).unwrap();
        let (body, _) = body.split_once(".size").unwrap();
        let test_width = body.lines().find_map(|line| {
            let (reg, imm) = line.trim_start().strip_prefix("test")?.split_once(',')?;
            imm.trim().parse::<i64>().ok()?;
            Some(Register::parse(reg.trim())?.width)
        });
        assert_eq!(test_width, width, "{body}");
        let has_and = body
            .lines()
            .any(|line| line.trim_start().starts_with("and"));
        assert_eq!(has_and, width.is_none(), "{body}");
    }
    native_program!("size-mask-width")
        .file("masks.o", object)
        .file(
            "oracle.c",
            r#"
#include <stdint.h>
int byte_mask(uint64_t), short_mask(uint64_t), unsigned_mask(uint64_t);
int negative_mask(uint64_t), wide_mask(uint64_t);
int main(void) {
    for (unsigned bit = 0; bit < 64; ++bit) {
        uint64_t x = UINT64_C(1) << bit;
        if (byte_mask(x) != !!(x & 255) ||
            short_mask(x) != !!(x & 512) ||
            unsigned_mask(x) != !!(x & UINT64_C(0x80000000)) ||
            negative_mask(x) != !!(x & (uint64_t)-97) ||
            wide_mask(x) != !!(x & (UINT64_C(1) << 45))) return 1;
    }
    return 0;
}
"#,
        )
        .link(["oracle.c", "masks.o"])
        .check();
}

#[test]
fn tests_a_branch_or_select_mask_and_preserves_the_source() {
    use keel_test_support::native_program;

    let source = "\
func @mask_branch(i64, i64, i64) -> i64 cc(c) {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 512
    v4 = and v0, v3
    brif v4, block1(v1, v0), block1(v2, v0)
block1(v5: i64, v6: i64):
    v7 = isub v5, v6
    return v7
}";
    let select = "\
func @mask_branch(i64, i64, i64) -> i64 cc(c) {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 512
    v4 = and v0, v3
    v5 = select v4, v1, v2
    v6 = isub v5, v0
    return v6
}";
    let module = keel_ir::parse(source).unwrap();
    let select = keel_ir::parse(select).unwrap();
    let shared = keel_ir::parse(&source.replace("block1(v1, v0)", "block1(v1, v4)")).unwrap();
    let cold = keel_ir::parse(&source.replace("cc(c) {", "cc(c) cold {")).unwrap();
    keel_ir::verify_module(&module).unwrap();
    keel_ir::verify_module(&shared).unwrap();
    let target = keel_codegen::Target::X86_64LinuxGnu;
    let mut options = EmissionOptions::default();
    options.goal = CodegenGoal::Size;
    let request = Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Compact,
        },
    );
    let speed = request.text(&module).unwrap();
    assert!(!speed.contains("\tand\t"), "{speed}");
    // An imm16 would stall the instruction decoder.
    assert!(tests(&speed)[0].starts_with("\ttest\te"), "{speed}");
    let request = request.emission(options);
    assert!(request.text(&shared).unwrap().contains("\tand\t"));
    assert!(!request.text(&cold).unwrap().contains("\tand\t"));
    for (module, pools, label) in [
        (
            &module,
            &keel_codegen::x86_64::REGISTERS,
            "branch-mask-register",
        ),
        (&module, &EMPTY, "branch-mask-spilled"),
        (
            &select,
            &keel_codegen::x86_64::REGISTERS,
            "select-mask-register",
        ),
        (&select, &EMPTY, "select-mask-spilled"),
    ] {
        let request = request.pools(pools);
        let text = request.text(module).unwrap();
        assert!(!text.contains("\tand\t"), "{text}");
        let test = tests(&text);
        assert_eq!(test.len(), 1, "{text}");
        let (reg, imm) = test[0]
            .trim_start()
            .strip_prefix("test\t")
            .unwrap()
            .split_once(", ")
            .unwrap();
        assert_eq!(Register::parse(reg).unwrap().width, 16, "{text}");
        assert_eq!(imm, "512", "{text}");
        let object =
            keel_asm::assemble_program_for(target, &request.program(module).unwrap()).unwrap();
        assert_eq!(
            object,
            keel_asm::assemble_source_for(target, &text).unwrap()
        );
        native_program!(label)
            .file("mask.o", object)
            .file(
                "oracle.c",
                r#"
#include <stdint.h>
uint64_t mask_branch(uint64_t, uint64_t, uint64_t);
int main(void) {
    for (unsigned bit = 0; bit < 64; ++bit) {
        uint64_t x = UINT64_C(1) << bit;
        if (mask_branch(x, 35, 71) != (bit == 9 ? 35 : 71) - x) return 1;
    }
    return 0;
}
"#,
            )
            .link(["oracle.c", "mask.o"])
            .check();
    }
}

#[test]
fn size_branch_tests_only_the_masked_byte_of_an_indexed_load() {
    let source = "\
func @mask_load(ptr, i64) -> i64 cc(c) {
block0(v0: ptr, v1: i64):
    v2 = iconst.i64 3
    v3 = shl v1, v2
    v4 = ptradd v0, v3
    v5 = load.i64 v4
    v6 = iconst.i64 512
    v7 = and v5, v6
    brif v7, block1, block2
block1:
    return v1
block2:
    v8 = iconst.i64 7
    return v8
}";
    let target = keel_codegen::Target::X86_64LinuxGnu;
    let mut options = EmissionOptions::default();
    options.goal = CodegenGoal::Size;
    let request = Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Compact,
        },
    )
    .emission(options);
    let module = keel_ir::parse(source).unwrap();
    let text = request.text(&module).unwrap();
    let test = text
        .lines()
        .find(|line| line.starts_with("\ttest\t"))
        .unwrap();
    assert!(
        test.contains("byte ptr") && test.contains(" * 8 + 1], 2"),
        "{text}"
    );
    let object =
        keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap();
    assert_eq!(
        object,
        keel_asm::assemble_source_for(target, &text).unwrap()
    );
    for body in [
        source.replace("load.i64 v4", "load.i64 volatile v4"),
        source.replace("iconst.i64 512", "iconst.i64 2147483648"),
        source.replace("v6 = iconst", "store v1, v0\n    v6 = iconst"),
    ] {
        let module = keel_ir::parse(&body).unwrap();
        let text = request.text(&module).unwrap();
        assert_eq!(tests(&text).len(), 1, "{text}");
        assert!(text.contains("qword ptr"), "{text}");
        assert!(!text.contains("\ttest\tqword ptr"), "{text}");
    }
}

fn compile(
    src: &str,
    s: &dyn InstructionSelector,
    a: AllocationTier,
    pools: &Pools,
    features: Features,
) -> (String, Vec<u8>) {
    let m = keel_ir::parse(src).unwrap();
    compile_module(&m, s, a, pools, features)
}
fn compile_module(
    m: &keel_ir::Module,
    s: &dyn InstructionSelector,
    a: AllocationTier,
    pools: &Pools,
    features: Features,
) -> (String, Vec<u8>) {
    keel_ir::verify_module(m).unwrap();
    let out = Case::x86(m)
        .selector(s)
        .allocator(&a)
        .pools(pools)
        .features(features)
        .chunks()
        .no_text_fallback()
        .within_features()
        .compile();
    (out.text, out.object)
}
fn tests(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|l| {
            l.starts_with("\ttest\t")
                && !l.contains("ptr")
                && l.rsplit_once(", ")
                    .is_some_and(|(_, rhs)| rhs.parse::<i64>().is_ok())
        })
        .collect()
}
#[test]
fn masked_xor_preserves_zero_extension_across_an_independent_shift() {
    let source = "func @mix(ptr, i64) -> i64 cc(c) {
block0(v0: ptr, v1: i64):
 v2 = load.i8 v0
 v3 = uext.i64 v2
 v4 = xor v1, v3
 v5 = iconst.i64 8
 v6 = ushr v1, v5
 v7 = iconst.i64 255
 v8 = and v4, v7
 v9 = xor v6, v8
 return v9
}";
    let (text, object) = compile(
        source,
        &SelectionTier::Full,
        AllocationTier::Bounded,
        &keel_codegen::x86_64::REGISTERS,
        Features::for_level(CpuLevel::V1),
    );
    let xor_width = text.lines().find_map(|line| {
        let (reg, _) = line.trim_start().strip_prefix("xor")?.split_once(',')?;
        Some(Register::parse(reg.trim())?.width)
    });
    assert_eq!(xor_width, Some(8), "{text}");
    assert!(!text.contains("\tand\t"), "{text}");
    keel_test_support::native_program!("masked-xor")
        .file("mix.o", object)
        .file(
            "main.c",
            r#"
#include <stdint.h>
extern uint64_t mix(const uint8_t *, uint64_t);
int main(void) {
    const uint64_t inputs[] = {0, 255, 256, UINT64_MAX, UINT64_C(0x8000000000000080)};
    const uint8_t bytes[] = {0, 1, 127, 128, 255};
    for (unsigned i = 0; i < sizeof inputs / sizeof *inputs; i++)
        for (unsigned j = 0; j < sizeof bytes; j++) {
            uint64_t x = inputs[i];
            if (mix(&bytes[j], x) != ((x >> 8) ^ (uint8_t)(x ^ bytes[j]))) return 1;
        }
    return 0;
}
"#,
        )
        .link(["main.c", "mix.o"])
        .check();
}

#[test]
fn masks_consumers_live_sources_and_all_pipelines() {
    for mask in MASKS {
        for cc in ["eq", "ne"] {
            for consumer in ["bool", "branch", "select"] {
                for live in [false, true] {
                    let src = source("f", mask, cc, consumer, live);
                    for (s, a, pools) in crate::codegen::matrix(
                        &[SelectionTier::Trees, SelectionTier::Full],
                        &[&EMPTY, &ONE, &keel_codegen::x86_64::REGISTERS],
                    ) {
                        for level in [CpuLevel::V1, CpuLevel::V2, CpuLevel::V3] {
                            let (text, _) = compile(&src, &s, a, pools, Features::for_level(level));
                            assert_eq!(tests(&text).len(), 1, "{s:?} {a:?}: {text}");
                            assert!(!text.contains("\tand\t"), "{text}");
                            let test = tests(&text)[0];
                            let register = test["\ttest\t".len()..].split(',').next().unwrap();
                            let width = if (0..256).contains(&mask) { 8 } else { 32 };
                            assert_eq!(Register::parse(register).unwrap().width, width, "{test}");
                            if consumer == "select" {
                                assert!(text.contains("\tcmov"), "{text}");
                            }
                            if consumer != "bool" {
                                assert!(!text.contains("\tset"), "{text}");
                            }
                        }
                    }
                }
            }
        }
    }
}
struct Constrained(bool);
impl InstructionSelector for Constrained {
    fn name(&self) -> &'static str {
        "mask-constraint-negative"
    }
    fn select(
        &self,
        f: &keel_ir::Function,
        _: Target,
        _: &dyn Fn(&keel_ir::InstData) -> Vec<keel_ir::Value>,
    ) -> Selection {
        let mut plan = Selection::default();
        let inst = f
            .layout_insts()
            .map(|(_, i)| i)
            .find(|&i| {
                if self.0 {
                    matches!(f.inst_data(i), keel_ir::InstData::Icmp { .. })
                } else {
                    matches!(
                        f.inst_data(i),
                        keel_ir::InstData::Binary {
                            op: keel_ir::BinaryOp::And,
                            ..
                        }
                    )
                }
            })
            .unwrap();
        plan.set_constraint(
            inst,
            ValuePart::low(f.first_result(inst)),
            OperandKind::Def,
            Constraint::Any,
        );
        plan
    }
}
#[test]
fn exclusions_keep_and_and_no_immediate_test() {
    let src = source("f", 15, "ne", "bool", false);
    let negatives = [
        src.replace("icmp.ne v4, v9", "icmp.ne v4, v3"),
        src.replace("icmp.ne v4, v9", "icmp.ne v9, v4"),
        src.replace("icmp.ne", "icmp.slt"),
        src.replace("icmp.ne", "icmp.sle"),
        src.replace("icmp.ne", "icmp.sgt"),
        src.replace("icmp.ne", "icmp.sge"),
        src.replace("icmp.ne", "icmp.ult"),
        src.replace("icmp.ne", "icmp.ule"),
        src.replace("icmp.ne", "icmp.uge"),
        src.replace("icmp.ne", "icmp.ugt"),
        src.replace("and v0, v3", "and v0, v1"),
        src.replace("i32", "i64")
            .replace("iconst.i64 15", "iconst.i64 68719476736"),
        src.replace("v6 = uext.i32 v5", "v10 = uext.i32 v5\n v6 = xor v10, v4"),
        src.replace("v9 = iconst", "v11 = iadd v1, v2\n v9 = iconst"),
        src.replace("v9 = iconst", "fence seq_cst\n v9 = iconst"),
        src.replace("v9 = iconst", "intrinsic x86_pause()\n v9 = iconst"),
        src.replace(
            "v9 = iconst",
            "v11 = intrinsic x86_rflags_read()\n v9 = iconst",
        ),
        src.replace("block0(", "ss0 = stack_slot 4, align 4\nblock0(")
            .replace("v3 = iconst", "v12 = stack_addr ss0\n v3 = iconst")
            .replace("v9 = iconst", "store v0, v12\n v9 = iconst"),
        src.replace("block0(", "ss0 = stack_slot 4, align 4\nblock0(")
            .replace("v3 = iconst", "v12 = stack_addr ss0\n v3 = iconst")
            .replace("v9 = iconst", "v11 = load.i32 v12\n v9 = iconst"),
        format!(
            "decl @barrier()\n{}",
            src.replace("v9 = iconst", "call @barrier()\n v9 = iconst")
        ),
        src.replace("v9 = iconst", "jump block4\nblock4:\n v9 = iconst"),
    ];
    for src in negatives {
        for s in [
            SelectionTier::Baseline,
            SelectionTier::Trees,
            SelectionTier::Full,
        ] {
            let (text, _) = compile(
                &src,
                &s,
                AllocationTier::Full,
                &EMPTY,
                Features::for_level(CpuLevel::V1),
            );
            assert!(text.contains("\tand\t"), "{text}");
            assert!(tests(&text).is_empty(), "{text}");
        }
    }
    for s in [Constrained(false), Constrained(true)] {
        let (text, _) = compile(
            &src,
            &s,
            AllocationTier::Full,
            &EMPTY,
            Features::for_level(CpuLevel::V1),
        );
        assert!(text.contains("\tand\t"), "{text}");
        assert!(tests(&text).is_empty(), "{text}");
    }
    // Source locations/debug variables conservatively retain materialization.
    let src = format!(
        "file f0 = \"mask.c\"\n{}",
        src.replace("and v0, v3", "and v0, v3 !f0:2:1")
    );
    let (text, _) = compile(
        &src,
        &SelectionTier::Full,
        AllocationTier::Full,
        &EMPTY,
        Features::for_level(CpuLevel::V1),
    );
    assert!(tests(&text).is_empty(), "{text}");
}
#[test]
fn commuted_mask_and_shared_condition_keep_exact_register_recipe() {
    let src = source("f", 15, "eq", "select", true)
        .replace("and v0, v3", "and v3, v0")
        .replace(
            "v6 = select v5, v1, v2",
            "v6 = select v5, v1, v2\n v10 = uext.i32 v5",
        )
        .replace("v8 = xor v7, v0", "v11 = xor v7, v10\n v8 = xor v11, v0");
    for a in [AllocationTier::Fast, AllocationTier::Full] {
        let (text, _) = compile(
            &src,
            &SelectionTier::Full,
            a,
            &EMPTY,
            Features::for_level(CpuLevel::V1),
        );
        assert_eq!(tests(&text).len(), 1, "{text}");
        assert!(text.contains("\tsete\t"), "{text}");
    }
}

fn signed_byte_source(name: &str, cc: &str, consumer: &str) -> String {
    source(name, i32::MIN, cc, consumer, true)
        .replace("(i32, i32, i32)", "(ptr, i32, i32)")
        .replace("v0: i32", "v0: ptr")
        .replace(
            "v3 = iconst",
            "v20 = load.i8 align 1 v0\n v21 = sext.i32 v20\n v3 = iconst",
        )
        .replace("and v0, v3", "and v21, v3")
        .replace("xor v7, v0", "xor v7, v21")
}

#[test]
fn signed_byte_cover_and_mask_test_compose_at_all_roots() {
    for consumer in ["bool", "branch", "select"] {
        let src = signed_byte_source("f", "eq", consumer);
        for (s, a, pools) in crate::codegen::matrix(
            &[SelectionTier::Trees, SelectionTier::Full],
            &[&EMPTY, &ONE, &keel_codegen::x86_64::REGISTERS],
        ) {
            let (text, _) = compile(&src, &s, a, pools, Features::for_level(CpuLevel::V1));
            assert_eq!(tests(&text).len(), 1, "{text}");
            assert!(!text.contains("\tand\t"), "{text}");
            assert_eq!(
                text.lines()
                    .filter(|l| l.starts_with("\tmovsx\t") && l.contains("byte ptr"))
                    .count(),
                1,
                "{text}"
            );
        }
    }
}

// Real SSA aliases differ from two operands assigned the same physical register.
fn alias_source(m: &mut keel_ir::Module) {
    for f in &mut m.functions {
        let Some((inst, value)) = f.layout_insts().find_map(|(_, i)| {
            matches!(
                f.inst_data(i),
                keel_ir::InstData::Iconst { imm: 314159, .. }
            )
            .then(|| (i, f.first_result(i)))
        }) else {
            continue;
        };
        let source = f.block_params(f.entry_block().unwrap())[0];
        f.replace_all_uses(value, source);
        f.remove_inst(inst);
    }
}

#[test]
fn resolved_source_aliases_transfer_to_each_allocation_root() {
    for consumer in ["bool", "branch", "select"] {
        let src = source("f", i32::MIN, "eq", consumer, true)
            .replace("v3 = iconst", "v20 = iconst.i32 314159\n v3 = iconst")
            .replace("and v0, v3", "and v3, v20");
        let mut m = keel_ir::parse(&src).unwrap();
        alias_source(&mut m);
        for (s, a, pools) in crate::codegen::matrix(
            &[SelectionTier::Trees, SelectionTier::Full],
            &[&EMPTY, &ONE, &keel_codegen::x86_64::REGISTERS],
        ) {
            let (text, _) = compile_module(&m, &s, a, pools, Features::for_level(CpuLevel::V1));
            assert_eq!(tests(&text).len(), 1, "{text}");
            assert!(!text.contains("\tand\t"), "{text}");
            assert_eq!(text.contains("\tset"), consumer == "bool", "{text}");
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn native_gcc_clang_oracles_calls_aliases_and_guarded_exact_loads() {
    use std::{fs, process::Command};
    let dir = std::path::PathBuf::from(format!(
        "/tmp/keel-mask-pilot3-native-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let mut ir = String::from("decl @clobber()\n");
    let mut c = String::from(
        r#"
#define _GNU_SOURCE
#include <stdint.h>
#include <stdlib.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <sys/resource.h>
#include <sys/prctl.h>
#include <signal.h>
#include <unistd.h>
#include <assert.h>
__attribute__((noinline)) void clobber(void) {
 __asm__ volatile("mov $85, %%eax; mov $85, %%ecx; mov $85, %%edx; mov $85, %%esi; mov $85, %%edi; mov $85, %%r8d; mov $85, %%r9d; mov $85, %%r10d; mov $85, %%r11d" ::: "rax","rcx","rdx","rsi","rdi","r8","r9","r10","r11","cc","memory");
}
static uint32_t state=0x87654321;
static uint32_t random32(void) { state ^= state<<13; state ^= state>>17; state ^= state<<5; return state; }
"#,
    );
    let mut checks = String::new();
    for (mi, mask) in MASKS.into_iter().enumerate() {
        for cc in ["eq", "ne"] {
            for consumer in ["bool", "branch", "select"] {
                for live in [false, true] {
                    let name = format!("f_{mi}_{cc}_{consumer}_{}", u8::from(live));
                    ir += &source(&name, mask, cc, consumer, live)
                        .replace("v3 = iconst", "call @clobber()\n v3 = iconst");
                    c += &format!("extern uint32_t {name}(uint32_t,uint32_t,uint32_t);\n");
                    checks += &format!(
                        "{{ uint32_t b=((x & UINT32_C({})) {} 0); uint32_t e={}; {} assert({name}(x,y,z)==e); }}\n",
                        mask as u32,
                        if cc == "eq" { "==" } else { "!=" },
                        if consumer == "bool" { "b" } else { "b?y:z" },
                        if live { "e ^= x;" } else { "" }
                    );
                }
            }
        }
    }
    for consumer in ["bool", "branch", "select"] {
        let name = format!("resolved_alias_{consumer}");
        ir += &source(&name, i32::MIN, "eq", consumer, true)
            .replace("v3 = iconst", "v20 = iconst.i32 314159\n v3 = iconst")
            .replace("and v0, v3", "and v3, v20");
        c += &format!("extern uint32_t {name}(uint32_t,uint32_t,uint32_t);\n");
        checks += &format!(
            "assert({name}(x,y,z)==(({} )^x));\n",
            if consumer == "bool" {
                "!(x&UINT32_C(0x80000000))"
            } else {
                "(x&UINT32_C(0x80000000))?z:y"
            }
        );
    }
    for cc in ["eq", "ne"] {
        for consumer in ["bool", "branch", "select"] {
            let name = format!("combined_{cc}_{consumer}");
            ir += &signed_byte_source(&name, cc, consumer);
            c += &format!("extern uint32_t {name}(void*,uint32_t,uint32_t);\n");
            checks += &format!(
                "{{ int8_t byte=(int8_t)x; uint32_t sx=(uint32_t)(int32_t)byte; uint32_t b=((sx&UINT32_C(0x80000000)) {} 0); assert({name}(&byte,y,z)==(({})^sx)); }}\n",
                if cc == "eq" { "==" } else { "!=" },
                if consumer == "bool" { "b" } else { "b?y:z" }
            );
        }
    }
    for (name, kernel, expected) in [
        (
            "alias_arm",
            source("alias_arm", 15, "ne", "select", true)
                .replace("select v5, v1, v2", "select v5, v0, v2"),
            "((b?x:z)^x)",
        ),
        (
            "shared_cond",
            source("shared_cond", 15, "ne", "select", true)
                .replace(
                    "v6 = select v5, v1, v2",
                    "v6 = select v5, v1, v2\n v10 = uext.i32 v5",
                )
                .replace("v8 = xor v7, v0", "v11 = xor v7, v10\n v8 = xor v11, v0"),
            "((b?y:z)^b^x)",
        ),
        (
            "capture_call",
            source("capture_call", 15, "ne", "select", true)
                .replace("v6 = select", "call @clobber()\n v6 = select"),
            "((b?y:z)^x)",
        ),
    ] {
        ir += &kernel;
        c += &format!("extern uint32_t {name}(uint32_t,uint32_t,uint32_t);\n");
        checks += &format!("{{ uint32_t b=!!(x&15); assert({name}(x,y,z)=={expected}); }}\n");
    }
    for (tag, ty, ext, width) in [
        ("byte", "i8", "uext.i32", 1),
        ("signed_byte", "i8", "sext.i32", 1),
        ("word", "i16", "uext.i32", 2),
        ("dword", "i32", "", 4),
    ] {
        ir += &format!(
            "func @mem_{tag}(ptr,ptr,ptr) -> i32 cc(c) {{
block0(v0:ptr,v1:ptr,v2:ptr):
 v3 = iconst.i32 1
 store volatile v3, v2
 v4 = load.{ty} align 1 v0
 {}
 call @clobber()
 v6 = iconst.i32 -1431655766
 v7 = and {}, v6
 v8 = iconst.i32 0
 v9 = icmp.ne v7, v8
 v10 = uext.i32 v9
 store align 1 {}, v1
 v11 = iconst.i32 2
 store volatile v11, v2
 v12 = xor v10, {}
 return v12
}}\n",
            if ext.is_empty() {
                String::new()
            } else {
                format!("v5 = {ext} v4")
            },
            if ext.is_empty() { "v4" } else { "v5" },
            if ext.is_empty() { "v4" } else { "v5" },
            if ext.is_empty() { "v4" } else { "v5" }
        );
        c += &format!("extern uint32_t mem_{tag}(void*,void*,void*);\n");
        checks += &format!(
            r#"{{ unsigned char buf[24], out[24]; uint32_t marker=0, v=0, got; memset(buf,0x5b,sizeof buf); memset(out,0xa7,sizeof out); memcpy(buf+5,&x,{width}); memcpy(&v,buf+5,{width}); {} assert(mem_{tag}(buf+5,out+3,&marker)==(v ^ !!(v & UINT32_C(0xaaaaaaaa)))); memcpy(&got,out+3,4); assert(got==v && marker==2); for(unsigned j=0;j<24;j++) if(j<3||j>=7) assert(out[j]==0xa7); marker=0; assert(mem_{tag}(buf+5,buf+5,&marker)==(v ^ !!(v & UINT32_C(0xaaaaaaaa)))); }}
"#,
            if tag == "signed_byte" {
                "v=(uint32_t)(int32_t)(int8_t)v;"
            } else {
                ""
            }
        );
    }
    // RLIMIT_CORE does not stop a core_pattern pipe such as Ubuntu's apport,
    // which takes about a second per deliberate fault. Non-dumpable processes
    // skip it.
    c += "int main(void) { struct rlimit lim={0,0}; assert(!setrlimit(RLIMIT_CORE,&lim)); assert(!prctl(PR_SET_DUMPABLE,0)); uint32_t edge[]={0,1,0x7fffffff,0x80000000,0xffffffff,0x55555555,0xaaaaaaaa}; for(unsigned i=0;i<263;i++){uint32_t x=i<7?edge[i]:random32(),y=random32(),z=random32();\n";
    c += &checks;
    c += "}\nlong n=sysconf(_SC_PAGESIZE); unsigned char *m=mmap(0,3*n,PROT_NONE,MAP_SHARED|MAP_ANONYMOUS,-1,0); assert(m!=MAP_FAILED); assert(!mprotect(m+n,n,PROT_READ|PROT_WRITE)); uint32_t *marker=mmap(0,n,PROT_READ|PROT_WRITE,MAP_SHARED|MAP_ANONYMOUS,-1,0); assert(marker!=MAP_FAILED);\n";
    for (tag, width) in [("byte", 1), ("signed_byte", 1), ("word", 2), ("dword", 4)] {
        c += &format!(
            r#"for(unsigned edge=0;edge<4;edge++) {{ unsigned char *p=edge==0?m+n:edge==1?m+2*n-{width}:edge==2?m+n-1:m+2*n-{width}+1; *marker=0; uint32_t out=0;
if(edge<2) {{ memset(p,0x83,{width}); mem_{tag}(p,&out,marker); assert(*marker==2); }} else {{ pid_t pid=fork(); assert(pid>=0); if(!pid) {{ mem_{tag}(p,&out,marker); _exit(0); }} int s; assert(waitpid(pid,&s,0)==pid); assert(WIFSIGNALED(s)&&WTERMSIG(s)==SIGSEGV); assert(*marker==1); }} }}
"#
        );
    }
    c += "assert(!munmap(m,3*n)); assert(!munmap(marker,n)); return 0; }\n";
    fs::write(dir.join("oracle.c"), &c).unwrap();
    for cc in ["gcc", "clang"] {
        let out = Command::new(cc)
            .args(["-O2", "-c"])
            .arg(dir.join("oracle.c"))
            .arg("-o")
            .arg(dir.join(format!("{cc}.o")))
            .output()
            .unwrap();
        assert!(out.status.success(), "{cc}: {out:?}");
    }
    let mut module = keel_ir::parse(&ir).unwrap();
    alias_source(&mut module);
    fs::write(dir.join("kernels.ir"), module.to_string()).unwrap();
    for s in [SelectionTier::Trees, SelectionTier::Full] {
        for a in [AllocationTier::Fast, AllocationTier::Full] {
            for (pi, pools) in [&EMPTY, &ONE, &keel_codegen::x86_64::REGISTERS]
                .into_iter()
                .enumerate()
            {
                for level in [CpuLevel::V1, CpuLevel::V2, CpuLevel::V3] {
                    let (text, obj) =
                        compile_module(&module, &s, a, pools, Features::for_level(level));
                    assert_eq!(tests(&text).len(), 100, "{text}");
                    let tag = format!("{s:?}-{a:?}-{pi}-{level:?}");
                    fs::write(dir.join(format!("{tag}.o")), obj).unwrap();
                    fs::write(dir.join(format!("{tag}.s")), text).unwrap();
                    for cc in ["gcc", "clang"] {
                        let out = Command::new(cc)
                            .arg(dir.join(format!("{cc}.o")))
                            .arg(dir.join(format!("{tag}.o")))
                            .arg("-o")
                            .arg(dir.join("oracle"))
                            .output()
                            .unwrap();
                        assert!(out.status.success(), "{tag} {cc}: {out:?}");
                        let out = Command::new(dir.join("oracle")).output().unwrap();
                        assert!(out.status.success(), "{tag} {cc}: {out:?}");
                    }
                }
            }
        }
    }
}

#[test]
fn aliased_select_arm_nonadjacent_consumer_and_constant_source() {
    for src in [
        source("f", 15, "ne", "select", true).replace("select v5, v1, v2", "select v5, v0, v2"),
        source("f", 15, "eq", "select", true)
            .replace("v6 = select", "v11 = iadd v1, v2\n v6 = select"),
        source("f", 15, "eq", "branch", false)
            .replace(
                "v3 = iconst.i32 15",
                "v11 = iconst.i32 0\n v3 = iconst.i32 15",
            )
            .replace("and v0, v3", "and v11, v3")
            .replace("icmp.eq v4, v9", "icmp.eq v4, v11"),
    ] {
        for (s, a, pools) in crate::codegen::matrix(
            &[SelectionTier::Trees, SelectionTier::Full],
            &[&EMPTY, &ONE, &keel_codegen::x86_64::REGISTERS],
        ) {
            let (text, _) = compile(&src, &s, a, pools, Features::for_level(CpuLevel::V1));
            assert_eq!(tests(&text).len(), 1, "{text}");
        }
    }
    for (ty, mask) in [("i8", 15), ("i8", -128), ("i16", 15), ("i16", -32768)] {
        let src = source("f", mask, "eq", "bool", false).replace("i32", ty);
        let src = if ty == "i8" {
            src.replace("v6 = uext.i8 v5\n jump block3(v6)", "jump block3(v5)")
        } else {
            src
        };
        let src = src
            .replace(&format!("-> {ty}"), "-> i32")
            .replace("return v7", "v12 = uext.i32 v7\n return v12");
        let (text, _) = compile(
            &src,
            &SelectionTier::Full,
            AllocationTier::Full,
            &EMPTY,
            Features::for_level(CpuLevel::V1),
        );
        let unsigned = if ty == "i8" {
            mask & 0xff
        } else {
            mask & 0xffff
        };
        assert_eq!(tests(&text).len(), 1, "{text}");
        assert!(
            tests(&text)[0].ends_with(&format!(", {unsigned}")),
            "{text}"
        );
        assert!(!text.contains("\tand\t"), "{text}");
    }
    // AArch64 uses its own equality-only TST cover for the same source.
    let m = keel_ir::parse(&source("arm", 15, "ne", "bool", true)).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let text = keel_codegen::aarch64::compile(&m).unwrap();
    assert!(text.contains("\ttst\t"), "{text}");
    assert!(!text.contains("\tand\t"), "{text}");
}
