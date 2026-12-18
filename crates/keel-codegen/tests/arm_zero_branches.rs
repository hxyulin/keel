//! Ordinary integer truth tests, deliberately separate from compare fusion.
#[allow(dead_code)]
#[path = "common/codegen.rs"]
mod codegen;
#[allow(dead_code)]
#[path = "common/native_oracle.rs"]
mod native_oracle;

use codegen::{Case, EMPTY as SPILLED};
use keel_codegen::{
    SelectionTier,
    regalloc::{AllocationTier, Pools},
};

fn source(bits: u32, reverse: bool, edges: bool) -> String {
    let (yes, no) = if reverse {
        ("block2", "block1")
    } else {
        ("block1", "block2")
    };
    let (setup, yes_args, no_args, param1, param2, ret1, ret2) = if edges {
        (
            "v1 = iconst.i64 37\n v2 = iconst.i64 91\n",
            "(v1)",
            "(v2)",
            "(v3: i64)",
            "(v4: i64)",
            "return v3",
            "return v4",
        )
    } else {
        (
            "",
            "",
            "",
            "",
            "",
            "v3 = iconst.i64 37\n return v3",
            "v4 = iconst.i64 91\n return v4",
        )
    };
    format!(
        "func @f(i{bits}) -> i64 {{\nblock0(v0: i{bits}):\n {setup} brif v0, {yes}{yes_args}, {no}{no_args}\nblock1{param1}:\n {ret1}\nblock2{param2}:\n {ret2}\n}}\n"
    )
}

fn compile_module(
    module: &keel_ir::Module,
    tier: SelectionTier,
    allocation: AllocationTier,
    pools: &Pools,
) -> (String, Vec<u8>) {
    keel_ir::verify_module(module).unwrap();
    let mut case = Case::aarch64(module)
        .selector(&tier)
        .allocator(&allocation)
        .pools(pools);
    if !module.functions.iter().any(|func| {
        func.layout_insts()
            .any(|(_, i)| matches!(func.inst_data(i), keel_ir::InstData::InlineAsm { .. }))
    }) {
        case = case.no_text_fallback();
    }
    let out = case.compile();
    (out.text, out.object)
}

fn compile(
    src: &str,
    tier: SelectionTier,
    allocation: AllocationTier,
    pools: &Pools,
) -> (String, Vec<u8>) {
    compile_module(&keel_ir::parse(src).unwrap(), tier, allocation, pools)
}

#[test]
fn size_bit_branches_keep_sign_mask_and_edge_semantics() {
    use keel_codegen::{CodegenGoal, CodegenPipeline, EmissionOptions, Request, Target};
    let mut ir = String::new();
    for (name, bits, test) in [
        ("sign8", 8, "v90 = iconst.i8 0\n v91 = icmp.sge v0, v90"),
        ("sign32", 32, "v90 = iconst.i32 0\n v91 = icmp.slt v0, v90"),
        (
            "reverse64",
            64,
            "v90 = iconst.i64 -1\n v91 = icmp.sge v90, v0",
        ),
        (
            "mask64",
            64,
            "v90 = iconst.i64 -9223372036854775808\n v91 = and v0, v90",
        ),
        (
            "mask32",
            32,
            "v90 = iconst.i32 -2147483648\n v92 = and v0, v90\n v93 = iconst.i32 0\n v91 = icmp.eq v92, v93",
        ),
        ("multi", 32, "v90 = iconst.i32 3\n v91 = and v0, v90"),
    ] {
        ir.push_str(
            &source(bits, false, true)
                .replace("@f(", &format!("@{name}("))
                .replace("brif v0,", &format!("{test}\n brif v91,")),
        );
    }
    let module = keel_ir::parse(&ir).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let mut emission = EmissionOptions::default();
    emission.goal = CodegenGoal::Size;
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Compact,
    };
    let oracle = native_oracle::PreparedOracle::new(
        "arm-size-bits",
        "#include <stdint.h>
        uint64_t sign8(int8_t), sign32(int32_t), reverse64(int64_t);
        uint64_t mask64(uint64_t), mask32(uint32_t), multi(uint32_t);
        int main(void) {
            const uint64_t values[]={0,1,2,3,4,127,128,255,0x7fffffff,0x80000000,
                0xffffffff,INT64_MAX,UINT64_C(0x8000000000000000),UINT64_MAX};
            for (unsigned i=0;i<sizeof(values)/sizeof(*values);i++) {
                uint64_t x=values[i];
                if (sign8((int8_t)x)!=((int8_t)x>=0?37:91)
                    || sign32((int32_t)x)!=((int32_t)x<0?37:91)
                    || reverse64((int64_t)x)!=((int64_t)x<=-1?37:91)
                    || mask64(x)!=((x>>63)?37:91)
                    || mask32((uint32_t)x)!=((x&(UINT64_C(1)<<31))?91:37)
                    || multi((uint32_t)x)!=((x&3)?37:91))
                    return 1;
            }
            return 0;
        }",
        &["-O2"],
    );
    for pools in [&SPILLED, &keel_codegen::aarch64::REGISTERS] {
        let request = Request::new(Target::Aarch64AppleDarwin, pipeline)
            .emission(emission)
            .pools(pools);
        let text = request.text(&module).unwrap();
        assert_eq!(
            text.matches("\ttbz\t").count() + text.matches("\ttbnz\t").count(),
            5,
            "{text}"
        );
        let program = request.program(&module).unwrap();
        let object =
            keel_asm::assemble_program_object(&program, keel_asm::TargetFeatures::default())
                .unwrap();
        assert_eq!(object, keel_asm::assemble_object(&text).unwrap());
        oracle.run(&object, "bit branches with parallel edge copies");
    }
    let elf = Request::new(Target::Aarch64LinuxGnu, pipeline).emission(emission);
    let program = elf.program(&module).unwrap();
    assert_eq!(
        keel_asm::assemble_elf_program_object(&program, keel_asm::TargetFeatures::default())
            .unwrap(),
        keel_asm::assemble_elf_object(&elf.text(&module).unwrap()).unwrap()
    );
}

#[test]
fn full_width_truth_edges_and_spills_use_register_branches_in_all_tiers() {
    for bits in [32, 64] {
        for reverse in [false, true] {
            for edges in [false, true] {
                for (tier, allocation, pools) in codegen::matrix(
                    &[
                        SelectionTier::Baseline,
                        SelectionTier::Trees,
                        SelectionTier::Full,
                    ],
                    &[&SPILLED, &keel_codegen::aarch64::REGISTERS],
                ) {
                    let (text, _) = compile(&source(bits, reverse, edges), tier, allocation, pools);
                    let width = if bits == 32 { 'w' } else { 'x' };
                    let landing = text.contains("_else:");
                    assert!(
                        text.contains(&format!(
                            "\t{}\t{width}",
                            if landing { "cbz" } else { "cbnz" }
                        )),
                        "{text}"
                    );
                    assert!(!text.contains("\tcmp\t"), "{text}");
                    assert!(!text.contains("\tb.eq\t"), "{text}");
                    if landing {
                        assert!(edges, "landing pad without edge arguments: {text}");
                    } else {
                        let target = if reverse { "block2" } else { "block1" };
                        assert!(
                            text.lines()
                                .any(|l| { l.contains("\tcbnz\t") && l.ends_with(target) }),
                            "{text}"
                        );
                        assert!(
                            !text.contains("\tb\tLf_block"),
                            "redundant fallthrough jump: {text}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn narrow_and_wide_truth_tests_keep_mask_and_pair_semantics() {
    for (bits, instruction) in [(8, "\ttst\tw"), (16, "\ttst\tw"), (128, "\torr\tx")] {
        let (text, _) = compile(
            &source(bits, false, false),
            SelectionTier::Full,
            AllocationTier::Full,
            &SPILLED,
        );
        assert!(text.contains(instruction), "{text}");
        assert!(!text.contains("\tcbz\t"), "{text}");
        assert!(text.contains("\tb.ne\t"), "{text}");
    }
    // The IR has no i1 type, and floating truth is invalid rather than
    // bit-testing -0.0. Floating comparisons remain on their existing path.
    assert!(keel_ir::parse(&source(1, false, false)).is_err());
    let module = keel_ir::parse(&source(32, false, false).replace("i32", "f32")).unwrap();
    assert!(keel_ir::verify_module(&module).is_err());
}

#[test]
fn fused_comparisons_set_flags_and_clean_narrow_values_do_not() {
    for (ty, op) in [("i32", "icmp.eq"), ("i64", "icmp.slt"), ("f64", "fcmp.ne")] {
        let src = format!(
            "func @f({ty}, {ty}) -> i64 {{\nblock0(v0: {ty}, v1: {ty}):\n v2 = {op} v0, v1\n brif v2, block1, block2\nblock1:\n v3 = iconst.i64 37\n return v3\nblock2:\n v4 = iconst.i64 91\n return v4\n}}"
        );
        let (text, _) = compile(&src, SelectionTier::Full, AllocationTier::Full, &SPILLED);
        assert!(!text.contains("\tcbz\t"), "{text}");
        assert!(
            text.contains(if ty == "f64" { "\tfcmp\t" } else { "\tcmp\t" }),
            "{text}"
        );
    }
    // An extra use prevents compare fusion. CSET and LDRB clear the bits above
    // the i8 that CBZ also reads; an i8 sum does not.
    for (value, clean) in [
        ("icmp.eq v0, v1", true),
        ("load.i8 v2", true),
        ("iadd v3, v3", false),
    ] {
        let src = format!(
            "func @f(i32, i32, ptr, i8) -> i8 uext {{\nblock0(v0: i32, v1: i32, v2: ptr, v3: i8):\n v4 = {value}\n brif v4, block1, block2\nblock1:\n return v4\nblock2:\n v5 = iconst.i8 3\n return v5\n}}"
        );
        let (text, _) = compile(&src, SelectionTier::Full, AllocationTier::Full, &SPILLED);
        assert_eq!(text.contains("\tcbnz\tw"), clean, "{text}");
        assert_eq!(text.contains("\ttst\t"), !clean, "{text}");
    }
}

#[test]
fn successor_inline_assembly_keeps_old_flags_even_without_cc_clobber() {
    for clobber in ["", ",~{cc}"] {
        let src = source(32, false, false).replace(
            "v3 = iconst.i64 37",
            &format!("v5 = asm \"cset %w0, eq\", \"=r{clobber}\"() -> i32\n v3 = uext.i64 v5"),
        );
        let (text, _) = compile(&src, SelectionTier::Full, AllocationTier::Full, &SPILLED);
        assert!(text.contains("\tcmp\tw"), "{text}");
        assert!(text.contains("\tb.ne\t"), "{text}");
        assert!(!text.contains("\tcbz\t"), "{text}");
    }
}

#[test]
fn inline_numeric_branches_keep_compound_and_always_semantics() {
    let source = "func @compound() -> i64 {\nblock0:\n v0 = asm \"mov %0, #9\\ncmp xzr, xzr\\n; keel-inline-boundary\\nb.ne 1f; mov %0, #7\\n1:\", \"={x0}\"() -> i64\n return v0\n}\nfunc @always() -> i64 {\nblock0:\n v0 = asm \"mov %0, #9\\nb.al 1f\\nmov %0, #7\\n1:\", \"={x0}\"() -> i64\n return v0\n}\n";
    let module = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let target = keel_codegen::Target::Aarch64AppleDarwin;
    let text = keel_codegen::compile(&module, target).unwrap();
    let program = keel_codegen::compile_program(&module, target).unwrap();
    for branch in ["b.ne 1f; mov x0, #7", "b.al 1f"] {
        assert!(text.contains(branch), "{text}");
        assert!(
            program
                .items
                .iter()
                .any(|item| matches!(item, keel_asm_ir::Item::Text(body) if body.contains(branch))),
            "structured output lost {branch}"
        );
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        // Keel's Mach-O assembler does not accept numeric inline labels yet.
        // Clang assembles this opaque template. Darwin treats ';' as a comment.
        let dir = keel_test_support::TempDir::new("inline-numeric-branches");
        std::fs::write(dir.join("test.s"), text).unwrap();
        let output = std::process::Command::new("clang")
            .arg("-c")
            .arg(dir.join("test.s"))
            .arg("-o")
            .arg(dir.join("test.o"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let oracle = native_oracle::PreparedOracle::new(
            "inline-numeric-branches",
            "extern unsigned long compound(void), always(void); int main(void) { return compound() != 9 || always() != 9; }",
            &["-O2"],
        );
        oracle.run(
            &std::fs::read(dir.join("test.o")).unwrap(),
            "inline numeric branch semantics",
        );
    }
}

#[test]
fn aliases_locations_and_call_result_use_the_original_truth_width() {
    let src = "file f0 = \"zero.keel\"\ndecl @poll() -> i32\nfunc @f() -> i64 {\nblock0:\n v0 = call @poll()\n v1 = iconst.i32 1\n brif v1, block1, block2 !f0:8:3\nblock1:\n v2 = iconst.i64 37\n return v2\nblock2:\n v3 = iconst.i64 91\n return v3\n}";
    let mut module = keel_ir::parse(src).unwrap();
    let func = &mut module.functions[0];
    let results: Vec<_> = func
        .layout_insts()
        .filter(|&(_, i)| {
            matches!(
                func.inst_data(i),
                keel_ir::InstData::Call { .. }
                    | keel_ir::InstData::Iconst {
                        ty: keel_ir::Type::I32,
                        ..
                    }
            )
        })
        .map(|(_, i)| func.inst_results(i)[0])
        .collect();
    func.replace_all_uses(results[1], results[0]);
    let (text, _) = compile_module(&module, SelectionTier::Full, AllocationTier::Full, &SPILLED);
    assert!(text.contains("\tbl\t_poll"), "{text}");
    assert!(text.contains("\tcbnz\tw"), "{text}");
    assert!(text.contains(".loc\t1 8 3"), "{text}");
    assert!(text.contains(".cfi_startproc"), "{text}");
    assert!(text.find("\tbl\t_poll").unwrap() < text.find("\tcbnz\tw").unwrap());
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn native_truth_values_match_independent_clang_oracle() {
    use std::{fs, process::Command};
    let mut src = String::new();
    for bits in [8, 16, 32, 64] {
        for reverse in [false, true] {
            for edges in [false, true] {
                src += &source(bits, reverse, edges).replace(
                    "@f(",
                    &format!("@f{bits}_{}_{}(", reverse as u8, edges as u8),
                );
            }
        }
    }
    let dir = keel_test_support::TempDir::new("arm-zero");
    fs::write(
        dir.join("oracle.c"),
        include_str!("fixtures/arm_zero_branches.c"),
    )
    .unwrap();
    for allocation in [AllocationTier::Fast, AllocationTier::Full] {
        for pools in [&SPILLED, &keel_codegen::aarch64::REGISTERS] {
            let (_, object) = compile(&src, SelectionTier::Full, allocation, pools);
            fs::write(dir.join("test.o"), object).unwrap();
            assert!(
                Command::new("clang")
                    .arg("-O2")
                    .arg(dir.join("oracle.c"))
                    .arg(dir.join("test.o"))
                    .arg("-o")
                    .arg(dir.join("test"))
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(Command::new(dir.join("test")).status().unwrap().success());
        }
    }
}

#[test]
fn moves_only_on_the_false_edge_need_no_landing_pad() {
    // The then-block comes next, since it also reaches the join, and its
    // edge needs no moves.
    let src = "func @f(i64, i64) -> i64 {\nblock0(v0: i64, v1: i64):\n v2 = iconst.i64 91\n brif v0, block1, block2(v2)\nblock1:\n v5 = iadd v1, v1\n jump block2(v5)\nblock2(v3: i64):\n v4 = iadd v3, v1\n return v4\n}";
    for pools in [&SPILLED, &keel_codegen::aarch64::REGISTERS] {
        // Trees retains the false-edge copies. Full may coalesce both
        // edges, in which case the branch directly skips the then-block.
        for tier in [SelectionTier::Trees, SelectionTier::Full] {
            let (text, _) = compile(src, tier, AllocationTier::Full, pools);
            assert!(!text.contains("_else:"), "{text}");
            let Some(branch) = text.find("\tcbnz\t") else {
                assert!(text.contains("\tcbz\t"), "{text}");
                assert!(!text.contains("\tb\tLf_block2\n"), "{text}");
                continue;
            };
            assert!(
                text[branch..]
                    .lines()
                    .next()
                    .unwrap()
                    .ends_with("Lf_block1"),
                "{text}"
            );
            assert!(text.contains("\tb\tLf_block2\n"), "{text}");
        }
    }
}

#[test]
fn overflow_branches_preserve_value_polarity_edges_and_spill_transport() {
    let mut source = String::new();
    let mut oracle = String::from("#include <assert.h>\n#include <stdint.h>\n");
    let mut checks = String::new();
    for bits in [32, 64] {
        for (op, builtin, signed) in [
            ("uadd", "add", false),
            ("usub", "sub", false),
            ("sadd", "add", true),
            ("ssub", "sub", true),
        ] {
            for inverted in [false, true] {
                let name = format!("{op}{bits}_{}", u8::from(inverted));
                let invert = if inverted {
                    "v4=iconst.i8 1\n v5=xor v3,v4\n"
                } else {
                    ""
                };
                let (condition, yes, no) = if inverted {
                    ("v5", "block1(v2)", "block2")
                } else {
                    ("v3", "block2", "block1(v2)")
                };
                let returned = if bits == 32 {
                    "v7=uext.i64 v6\n return v7"
                } else {
                    "return v6"
                };
                source.push_str(&format!("func @{name}(i{bits},i{bits}) -> i64 {{\nblock0(v0:i{bits},v1:i{bits}):\n v2,v3={op}_overflow v0,v1\n {invert} brif {condition},{yes},{no}\nblock1(v6:i{bits}):\n {returned}\nblock2:\n v8=iconst.i64 -1\n return v8\n}}\n"));
                oracle.push_str(&format!(
                    "extern uint64_t {name}(uint{bits}_t,uint{bits}_t);\n"
                ));
                let ty = if signed {
                    format!("int{bits}_t")
                } else {
                    format!("uint{bits}_t")
                };
                checks.push_str(&format!("{{ {ty} result; int overflow=__builtin_{builtin}_overflow(({ty})a,({ty})b,&result); assert({name}((uint{bits}_t)a,(uint{bits}_t)b)==(overflow?UINT64_MAX:(uint64_t)(uint{bits}_t)result)); }}\n"));
            }
        }
    }
    oracle.push_str(&format!("int main(void) {{ uint64_t values[]={{0,1,2,0x7fffffff,0x80000000,0xffffffff,0x7fffffffffffffffULL,0x8000000000000000ULL,UINT64_MAX}}; for(unsigned i=0;i<9;++i) for(unsigned j=0;j<9;++j){{ uint64_t a=values[i],b=values[j]; {checks} }} }}\n"));
    let prepared = native_oracle::PreparedOracle::new("overflow-branches", &oracle, &["-O2"]);
    for pools in [&keel_codegen::aarch64::REGISTERS, &SPILLED] {
        let (text, object) = compile(&source, SelectionTier::Full, AllocationTier::Full, pools);
        assert!(!text.contains("cset"), "{text}");
        assert!(!text.contains("eor"), "{text}");
        prepared.run(&object, "overflow branches");
    }
}

#[test]
fn add_carry_keeps_overflow_in_flags_across_spills() {
    let src = "func @rounded(i64,i64,i64) -> i64 {
block0(v0:i64,v1:i64,v2:i64):
 v3,v4 = uadd_overflow v0,v1
 v5 = uext.i64 v4
 v6 = iadd v2,v5
 return v6
}";
    let commuted = src
        .replace("@rounded", "@commuted")
        .replace("iadd v2,v5", "iadd v5,v2");
    let module = keel_ir::parse(&format!("{src}\n{commuted}")).unwrap();
    let oracle = native_oracle::PreparedOracle::new(
        "add-carry",
        r#"
#include <assert.h>
#include <stdint.h>
extern uint64_t rounded(uint64_t, uint64_t, uint64_t);
extern uint64_t commuted(uint64_t, uint64_t, uint64_t);
int main(void) {
    uint64_t inputs[] = {0, 1, UINT32_MAX, 1ULL << 63, UINT64_MAX};
    for (int i=0; i<5; ++i) for (int j=0; j<5; ++j) for (int k=0; k<5; ++k) {
        uint64_t a=inputs[i], b=inputs[j], high=inputs[k];
        uint64_t expected = high + (a > UINT64_MAX - b);
        assert(rounded(a,b,high) == expected);
        assert(commuted(a,b,high) == expected);
    }
}
"#,
        &["-O2"],
    );
    for pools in [&keel_codegen::aarch64::REGISTERS, &SPILLED] {
        let (text, object) =
            compile_module(&module, SelectionTier::Full, AllocationTier::Full, pools);
        assert_eq!(text.matches("\tadc\t").count(), 2, "{text}");
        assert!(!text.contains("cset"), "{text}");
        oracle.run(&object, "add carry");
    }
    for other in [
        src.replace("iadd v2,v5", "iadd v3,v5"),
        src.replace("iadd v2,v5", "iadd v5,v5"),
        src.replace(
            "return v6",
            "v7 = uext.i64 v4\n v8 = iadd v6,v7\n return v8",
        ),
        src.replace("uadd_overflow", "sadd_overflow"),
        src.replace(
            "return v6",
            "v7 = asm \"cset %0, hs\", \"=r\"() -> i64\n return v6",
        ),
    ] {
        let (text, _) = compile(&other, SelectionTier::Full, AllocationTier::Full, &SPILLED);
        assert!(!text.contains("\tadc\t"), "{text}");
    }
}

#[test]
fn overflow_flag_extra_users_and_intervening_work_keep_materialization() {
    for body in [
        "v4=uext.i64 v3\n brif v3,block1(v4),block1(v4)",
        "v4=iadd v2,v0\n brif v3,block1(v4),block1(v4)",
    ] {
        let src = format!(
            "func @f(i64,i64)->i64 {{\nblock0(v0:i64,v1:i64):\n v2,v3=uadd_overflow v0,v1\n {body}\nblock1(v5:i64):\n return v5\n}}"
        );
        let (text, _) = compile(
            &src,
            SelectionTier::Full,
            AllocationTier::Full,
            &keel_codegen::aarch64::REGISTERS,
        );
        assert!(text.contains("cset"), "{text}");
    }
}

fn masked_source(bits: u32, mask: i64, cc: &str, branch: bool, live: bool) -> String {
    let tail = if branch {
        "brif v4, block1, block2\nblock1:\n v5 = iconst.i64 37\n return v5\nblock2:\n v6 = iconst.i64 91\n return v6".to_string()
    } else if live {
        format!("v5 = uext.i{bits} v4\n v6 = xor v5, v2\n return v6")
    } else {
        "v5 = uext.i64 v4\n return v5".to_string()
    };
    let ret_bits = if live { bits } else { 64 };
    format!(
        "func @f(i{bits}) -> i{ret_bits} {{
block0(v0: i{bits}):
 v1 = iconst.i{bits} {mask}
 v2 = and v0, v1
 v3 = iconst.i{bits} 0
 v4 = icmp.{cc} v2, v3
 {tail}
}}"
    )
}

#[test]
fn masked_equality_tests_fuse_with_spills_and_native_execution() {
    for (bits, mask) in [(32, 128), (32, i32::MIN as i64), (64, i64::MIN + 1)] {
        for cc in ["eq", "ne"] {
            for branch in [false, true] {
                let src = masked_source(bits, mask, cc, branch, false);
                let expected = if cc == "eq" { "==" } else { "!=" };
                let result = if branch { "? 37 : 91" } else { "" };
                let oracle = native_oracle::PreparedOracle::new(
                    "masked-test",
                    &format!(
                        "#include <stdint.h>\nextern uint64_t f(uint{bits}_t);\nint main(void) {{\n uint{bits}_t m = (uint{bits}_t)UINT64_C({});\n uint{bits}_t values[] = {{0, 1, 127, 128, 255, (uint{bits}_t)-1, m, ~m}};\n for (unsigned i=0;i<8;i++) {{ uint{bits}_t x=values[i];\n if (f(x) != (((x & m) {expected} 0) {result})) return 1; }}\n return 0; }}",
                        mask as u64
                    ),
                    &["-O2"],
                );
                for (tier, alloc, pools) in codegen::matrix(
                    &[SelectionTier::Covers, SelectionTier::Full],
                    &[&SPILLED, &keel_codegen::aarch64::REGISTERS],
                ) {
                    let (text, object) = compile(&src, tier, alloc, pools);
                    // Tree selection branches on a single-bit mask directly.
                    let width_mask = u64::MAX >> (64 - bits);
                    let bit_test = tier == SelectionTier::Full
                        && branch
                        && (mask as u64 & width_mask).count_ones() == 1;
                    let test = if bit_test {
                        if cc == "eq" { "\ttbz\t" } else { "\ttbnz\t" }
                    } else {
                        "\ttst\t"
                    };
                    assert!(text.contains(test), "{text}");
                    assert!(!text.contains("\tand\t"), "{text}");
                    assert!(!text.contains("\tcmp\t"), "{text}");
                    oracle.run(&object, &text);
                }
            }
        }
    }
}

#[test]
fn masked_tests_preserve_live_results_signed_conditions_and_unencodable_masks() {
    for (bits, mask, cc, live) in [
        (32, 128, "eq", true),
        (64, 128, "slt", false),
        (64, 0x12345678, "ne", false),
    ] {
        let (text, _) = compile(
            &masked_source(bits, mask, cc, false, live),
            SelectionTier::Full,
            AllocationTier::Full,
            &keel_codegen::aarch64::REGISTERS,
        );
        assert!(text.contains("\tand\t"), "{text}");
        assert!(text.contains("\tcmp\t"), "{text}");
    }
}

#[test]
fn wide_compares_branch_on_the_flags_they_set() {
    let mut source = String::new();
    let mut declarations = String::new();
    let mut checks = String::new();
    for (cond, operator, signed) in [
        ("eq", "==", false),
        ("ne", "!=", false),
        ("slt", "<", true),
        ("sle", "<=", true),
        ("sgt", ">", true),
        ("sge", ">=", true),
        ("ult", "<", false),
        ("ule", "<=", false),
        ("ugt", ">", false),
        ("uge", ">=", false),
    ] {
        for (constant, setup, rhs) in [(false, "", "v1"), (true, "v2=iconst.i128 1\n ", "v2")] {
            let name = format!("{cond}_{}", u8::from(constant));
            // The values on the edges keep moves between the compare and the
            // branch targets.
            source.push_str(&format!("func @{name}(i128,i128) -> i64 {{\nblock0(v0:i128,v1:i128):\n v3=trunc.i64 v0\n v4=trunc.i64 v1\n {setup}v5=icmp.{cond} v0,{rhs}\n brif v5,block1(v3),block2(v4)\nblock1(v6:i64):\n v7=iconst.i64 5\n v8=xor v6,v7\n return v8\nblock2(v9:i64):\n return v9\n}}\n"));
            declarations.push_str(&format!("extern uint64_t {name}(u128,u128);\n"));
            let ty = if signed { "__int128" } else { "u128" };
            let rhs = if constant { "1" } else { "b" };
            checks.push_str(&format!("assert({name}(a,b)==((({ty})a {operator} ({ty}){rhs})?(uint64_t)a^5:(uint64_t)b));\n"));
        }
    }
    let oracle = format!(
        "#include <assert.h>\n#include <stdint.h>\ntypedef unsigned __int128 u128;\n{declarations}int main(void) {{ uint64_t v[]={{0,1,2,INT64_MAX,(uint64_t)INT64_MIN,UINT64_MAX}}; for(int i=0;i<1296;i++){{ u128 a=(u128)v[i%6]<<64|v[i/6%6], b=(u128)v[i/36%6]<<64|v[i/216]; {checks} }} }}\n"
    );
    let prepared = native_oracle::PreparedOracle::new("wide-branches", &oracle, &["-O2"]);
    for (tier, allocation, pools) in codegen::matrix(
        &[SelectionTier::Baseline, SelectionTier::Full],
        &[&SPILLED, &keel_codegen::aarch64::REGISTERS],
    ) {
        let (text, object) = compile(&source, tier, allocation, pools);
        if tier == SelectionTier::Full {
            assert!(!text.contains("\tcset\t"), "{text}");
        }
        prepared.run(&object, "wide compare branches");
    }
}

/// One flag, read by the branches of two blocks.
fn distant_source(name: &str, ty: &str, compare: &str, twice: bool) -> String {
    let again = if twice {
        "brif v4,block3,block4"
    } else {
        "jump block4"
    };
    format!(
        "func @{name}({ty},{ty}) -> i64 {{\nblock0(v0:{ty},v1:{ty}):\n v2=iconst.{ty} 0\n v3=iconst.{ty} 7\n v4={compare}\n v5=icmp.ult v1,v3\n brif v5,block1,block2\nblock1:\n v6=iconst.i64 1\n brif v4,block5(v6),block2\nblock2:\n {again}\nblock3:\n v7=iconst.i64 2\n jump block5(v7)\nblock4:\n v8=iconst.i64 4\n jump block5(v8)\nblock5(v9:i64):\n return v9\n}}\n"
    )
}

#[test]
fn branches_apart_from_their_compare_read_its_operand() {
    let mut source = String::new();
    let mut declarations = String::new();
    let mut checks = String::new();
    for (bits, ty) in [(8, "i8"), (16, "i16"), (32, "i32"), (64, "i64")] {
        for (cond, literal, operator, signed) in [
            ("eq", "v2", "==0", false),
            ("ne", "v2", "!=0", false),
            ("ugt", "v3", ">7", false),
            ("slt", "v3", "<7", true),
            ("slt", "v2", "<0", true),
        ] {
            for twice in [false, true] {
                let name = format!("{cond}{literal}_{ty}_{}", u8::from(twice));
                let compare = format!("icmp.{cond} v0,{literal}");
                let function = distant_source(&name, ty, &compare, twice);
                let (text, _) = compile(
                    &function,
                    SelectionTier::Full,
                    AllocationTier::Full,
                    &keel_codegen::aarch64::REGISTERS,
                );
                // Only tests in one instruction move to another block.
                let direct = literal == "v2" && (bits >= 32 || cond == "slt");
                assert_eq!(text.contains("\tcset\t"), !direct, "{text}");
                source.push_str(&function);
                let sign = if signed { "" } else { "u" };
                let other = if twice { "(t?2:4)" } else { "4" };
                declarations.push_str(&format!(
                    "extern uint64_t {name}(uint{bits}_t,uint{bits}_t);\n"
                ));
                checks.push_str(&format!("{{ int t=({sign}int{bits}_t)a{operator}; assert({name}((uint{bits}_t)a,(uint{bits}_t)b)==(((uint{bits}_t)b<7&&t)?1:{other})); }}\n"));
            }
        }
    }
    let oracle = format!(
        "#include <assert.h>\n#include <stdint.h>\n{declarations}int main(void) {{ uint64_t v[]={{0,1,6,7,8,127,128,255,256,32767,32768,65535,65536,INT32_MAX,2147483648u,UINT32_MAX,1ull<<32,INT64_MAX,(uint64_t)INT64_MIN,UINT64_MAX}}; for(int i=0;i<400;i++){{ uint64_t a=v[i%20],b=v[i/20]; {checks} }} }}\n"
    );
    let prepared = native_oracle::PreparedOracle::new("distant-branches", &oracle, &["-O2"]);
    for (tier, allocation, pools) in codegen::matrix(
        &[SelectionTier::Baseline, SelectionTier::Full],
        &[&SPILLED, &keel_codegen::aarch64::REGISTERS],
    ) {
        let (_, object) = compile(&source, tier, allocation, pools);
        prepared.run(&object, "distant compare branches");
    }
}

#[test]
fn a_call_between_a_compare_and_its_branch_needs_no_flag() {
    for (compare, test) in [
        ("icmp.ugt v0,v1", "\tcmp\t"),
        ("icmp.eq v0,v1", "\tcmp\t"),
        ("icmp.slt v0,v2", "\ttb"),
    ] {
        let source = format!(
            "decl @g(i64) -> i64\nfunc @f(i64) -> i64 {{\nblock0(v0:i64):\n v1=iconst.i64 7\n v2=iconst.i64 0\n v3={compare}\n v4=call @g(v0)\n brif v3,block1,block2\nblock1:\n v5=iconst.i64 1\n return v5\nblock2:\n return v4\n}}\n"
        );
        let (text, _) = compile(
            &source,
            SelectionTier::Full,
            AllocationTier::Full,
            &keel_codegen::aarch64::REGISTERS,
        );
        assert!(!text.contains("\tcset\t") && text.contains(test), "{text}");
    }
}

#[test]
fn flags_with_other_readers_and_register_compares_stay_flags() {
    for (compare, result) in [
        // Two registers would stay live in place of one flag.
        ("icmp.ne v0,v1", "v9"),
        // The return needs the flag as a value.
        ("icmp.ne v0,v2", "v10"),
    ] {
        let source = distant_source("f", "i64", compare, false).replace(
            "return v9",
            &format!("v11=uext.i64 v4\n v10=iadd v9,v11\n return {result}"),
        );
        let source = if result == "v9" {
            source.replace("v11=uext.i64 v4\n v10=iadd v9,v11\n ", "")
        } else {
            source
        };
        let (text, _) = compile(
            &source,
            SelectionTier::Full,
            AllocationTier::Full,
            &keel_codegen::aarch64::REGISTERS,
        );
        assert!(text.contains("\tcset\t"), "{text}");
    }
}

#[test]
fn arguments_that_the_caller_extended_are_not_extended_again() {
    use keel_codegen::Target;
    let source = |params: &str, names: &str, value: &str, cc: &str| {
        format!(
            "func @f({params}) -> i64 {cc} {{\nblock0({names}):\n v20=iconst.i8 200\n v21=icmp.ult {value},v20\n brif v21,block1,block2\nblock1:\n v22=iconst.i64 37\n return v22\nblock2:\n v23=iconst.i64 91\n return v23\n}}\n"
        )
    };
    let nine = "i64,i64,i64,i64,i64,i64,i64,i64,i8 uext";
    let names = "v0:i64,v1:i64,v2:i64,v3:i64,v4:i64,v5:i64,v6:i64,v7:i64,v8:i8";
    for (params, names, value, cc, target, extended) in [
        (
            "i8 uext",
            "v0:i8",
            "v0",
            "",
            Target::Aarch64AppleDarwin,
            true,
        ),
        (
            "f64,i8 uext",
            "v0:f64,v1:i8",
            "v1",
            "",
            Target::Aarch64AppleDarwin,
            true,
        ),
        // The caller widened by sign, or not at all.
        (
            "i8 sext",
            "v0:i8",
            "v0",
            "",
            Target::Aarch64AppleDarwin,
            false,
        ),
        ("i8", "v0:i8", "v0", "", Target::Aarch64AppleDarwin, false),
        (
            "i8",
            "v0:i8",
            "v0",
            "cc(fast) local",
            Target::Aarch64AppleDarwin,
            false,
        ),
        // The argument may arrive on the stack.
        (
            "i128,i8 uext",
            "v0:i128,v1:i8",
            "v1",
            "",
            Target::Aarch64AppleDarwin,
            false,
        ),
        (nine, names, "v8", "", Target::Aarch64AppleDarwin, false),
        // AAPCS64 leaves the extension to the callee.
        ("i8 uext", "v0:i8", "v0", "", Target::Aarch64LinuxGnu, false),
    ] {
        let module = keel_ir::parse(&source(params, names, value, cc)).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let text = keel_codegen::compile(&module, target).unwrap();
        assert_eq!(
            !text.contains("\tuxtb\t"),
            extended,
            "{params} {target:?}: {text}"
        );
    }
}

/// Apple's ABI makes a caller extend a narrow argument to 32 bits only, so a
/// 64-bit use still has to clear the upper half of the register.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn arguments_keep_no_bits_above_the_extension_of_the_caller() {
    use keel_codegen::{CodegenGoal, CodegenPipeline, EmissionOptions, Request, Target};
    let mut source = String::new();
    let (mut declarations, mut checks) = (String::new(), String::new());
    for bits in [8u32, 16] {
        source += &format!(
            "func @widen{bits}(i{bits} uext) -> i64 cc(c) {{
block0(v0: i{bits}):
 v1 = uext.i64 v0
 return v1
}}
func @add{bits}(i64, i{bits} uext) -> i64 cc(c) {{
block0(v0: i64, v1: i{bits}):
 v2 = uext.i64 v1
 v3 = iadd v0, v2
 return v3
}}
func @load{bits}(ptr, i{bits} uext) -> i8 uext cc(c) {{
block0(v0: ptr, v1: i{bits}):
 v2 = uext.i64 v1
 v3 = ptradd v0, v2
 v4 = load.i8 v3
 return v4
}}
func @twice{bits}(i{bits} uext) -> i64 cc(c) {{
block0(v0: i{bits}):
 v1 = uext.i64 v0
 v2 = uext.i64 v0
 v3 = call @add{bits}(v1, v0)
 v4 = imul v3, v2
 return v4
}}
"
        );
        declarations += &format!(
            "uint64_t widen{bits}(uint64_t), add{bits}(uint64_t, uint64_t), twice{bits}(uint64_t);
uint8_t load{bits}(const uint8_t *, uint64_t);\n"
        );
        checks += &format!(
            "    if (widen{bits}(dirty) != x || add{bits}(high, dirty) != high + x) return {bits};
    if (load{bits}(bytes, dirty) != bytes[x] || twice{bits}(dirty) != 2 * x * x) return {bits} + 1;\n"
        );
    }
    let program = format!(
        "#include <stdint.h>
{declarations}int main(void) {{
  static uint8_t bytes[256];
  for (int i = 0; i < 256; i++) bytes[i] = i * 7 + 3;
  for (uint64_t x = 0; x < 256; x += 5) {{
    uint64_t high = 0x9e3779b900000000 * (x + 1), dirty = high | x;
{checks}  }}
  return 0;
}}
"
    );
    let dir = keel_test_support::TempDir::new("dirty-narrow-arguments");
    let (c, object, exe) = (dir.join("test.c"), dir.join("test.o"), dir.join("test"));
    std::fs::write(&c, program).unwrap();
    let module = codegen::parse(&source);
    let bounded = keel_codegen::regalloc::CallSiteAllocator {
        base: AllocationTier::Bounded,
    };
    let compact = keel_codegen::regalloc::CallSiteAllocator {
        base: AllocationTier::Compact,
    };
    for selector in [SelectionTier::Baseline, SelectionTier::Full] {
        for (allocator, goal) in [
            (
                &AllocationTier::Fast as &dyn keel_codegen::regalloc::RegisterAllocator,
                CodegenGoal::Speed,
            ),
            (&AllocationTier::Bounded, CodegenGoal::Speed),
            (&bounded, CodegenGoal::Speed),
            (&compact, CodegenGoal::Size),
        ] {
            let mut emission = EmissionOptions::default();
            emission.goal = goal;
            let pipeline = CodegenPipeline {
                selector: &selector,
                allocator,
            };
            let request = Request::new(Target::Aarch64AppleDarwin, pipeline).emission(emission);
            let program = request.program(&module).unwrap();
            let code =
                keel_asm::assemble_program_for(Target::Aarch64AppleDarwin, &program).unwrap();
            std::fs::write(&object, code).unwrap();
            let mut clang = std::process::Command::new("clang");
            let build = clang.arg(&c).arg(&object).arg("-o").arg(&exe).status();
            assert!(build.unwrap().success());
            let run = std::process::Command::new(&exe).status().unwrap();
            let text = request.text(&module).unwrap();
            assert!(
                run.success(),
                "{selector:?} {} {goal:?}: {run}\n{text}",
                allocator.name()
            );
        }
    }
}
