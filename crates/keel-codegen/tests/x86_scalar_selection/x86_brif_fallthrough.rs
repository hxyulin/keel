//! Branch inversion must skip only edges whose copies are all no-ops.
use crate::codegen::{Case, EMPTY as SPILLED};
use keel_codegen::{
    CodegenPipeline, SelectionTier,
    regalloc::{Allocation, AllocationInput, AllocationTier, Loc, Pools, RegisterAllocator},
};

fn source(ty: &str, edges: bool, same: bool) -> String {
    let (setup, yes, no, params, result) = if edges {
        (
            format!("v2 = iconst.{ty} 37\n v3 = iconst.{ty} 91"),
            "(v2)",
            "(v3)",
            format!("(v4: {ty})"),
            "v4",
        )
    } else {
        (String::new(), "", "", String::new(), "v1")
    };
    // RPO puts block2 (the false edge) directly after block0.
    format!(
        "func @f({ty}, {ty}, ptr) -> {ty}{} {{
block0(v0: {ty}, v1: {ty}, v5: ptr):
 {setup}
 brif v0, block1{yes}, {}{no}
block1{params}:
 store {result}, v5
 return {result}
{} }}",
        if matches!(ty, "i8" | "i16") {
            " uext"
        } else {
            ""
        },
        if same { "block1" } else { "block2" },
        if same {
            String::new()
        } else {
            format!(
                "block2{}:\n store {}, v5\n return {}\n",
                if edges {
                    format!("(v6: {ty})")
                } else {
                    String::new()
                },
                if edges { "v6" } else { "v0" },
                if edges { "v6" } else { "v0" }
            )
        }
    )
}

fn compile(
    src: &str,
    tier: SelectionTier,
    alloc: &dyn RegisterAllocator,
    pools: &Pools,
) -> (String, Vec<u8>) {
    let module = crate::codegen::parse(src);
    let out = Case::x86(&module)
        .selector(&tier)
        .allocator(alloc)
        .pools(pools)
        .no_text_fallback()
        .compile();
    (out.text, out.object)
}

/// Force actual edge transfers instead of relying on an allocator to leave
/// parameters in different locations from their incoming values.
struct DistinctParameterHomes<'a>(&'a dyn RegisterAllocator);
impl RegisterAllocator for DistinctParameterHomes<'_> {
    fn name(&self) -> &'static str {
        "test-distinct-parameter-homes"
    }
    fn allocate(&self, input: &AllocationInput<'_>) -> Allocation {
        use keel_ir::EntityRef;
        let mut alloc = self.0.allocate(input);
        // Start from the allocator's base homes, before optional region repair.
        alloc.edits = Default::default();
        for block in input.func.blocks().skip(1) {
            for &param in input.func.block_params(block) {
                alloc.locs[0][param.index()] = Some(Loc::Stack(alloc.spill_slots));
                alloc.spill_slots += 1;
                if input.func.value_type(param) == keel_ir::Type::I128 {
                    alloc.locs[1][param.index()] = Some(Loc::Stack(alloc.spill_slots));
                    alloc.spill_slots += 1;
                }
            }
        }
        alloc
    }
}

fn matrix(mut f: impl FnMut(SelectionTier, AllocationTier, &Pools)) {
    for (tier, alloc, pools) in crate::codegen::matrix(
        &crate::codegen::SELECTIONS,
        &[&SPILLED, &keel_codegen::x86_64::REGISTERS],
    ) {
        f(tier, alloc, pools);
    }
}

#[test]
fn false_fallthrough_has_one_inverted_branch_for_every_truth_width() {
    for ty in ["i8", "i16", "i32", "i64", "i128"] {
        matrix(|tier, alloc, pools| {
            let (text, _) = compile(&source(ty, false, false), tier, &alloc, pools);
            assert!(
                text.lines()
                    .any(|l| l.contains("\tjne\t") && l.contains("block1")),
                "{text}"
            );
            assert!(
                !text.contains("\tjmp\t"),
                "redundant fallthrough jump: {text}"
            );
            assert!(!text.contains("_else:"), "{text}");
        });
    }
}

#[test]
fn real_edge_copies_keep_landing_pads_including_wide_spills_and_same_target() {
    for ty in ["i8", "i64", "i128"] {
        for same in [false, true] {
            matrix(|tier, alloc, pools| {
                let (text, _) = compile(
                    &source(ty, true, same),
                    tier,
                    &DistinctParameterHomes(&alloc),
                    pools,
                );
                // Both edges pass different constants, including when they
                // share a target: neither may silently take the other's copy.
                assert!(text.contains("_else:"), "{text}");
                // The edge whose block comes next goes last.
                let skip = if same { "\tjne\t" } else { "\tje\t" };
                assert!(text.contains(skip), "{text}");
                assert!(text.contains("\tjmp\t"), "{text}");
            });
        }
    }
}

#[test]
fn fused_compare_and_materialized_condition_preserve_polarity() {
    for cc in [
        "eq", "ne", "slt", "sle", "sgt", "sge", "ult", "ule", "ugt", "uge",
    ] {
        for materialized in [false, true] {
            let src = format!(
                "func @f(i64, i64, ptr) -> i8 uext {{
block0(v0: i64, v1: i64, v5: ptr):
 v2 = icmp.{cc} v0, v1
 brif v2, block1, block2
block1:
 {} v3 = iconst.i8 37
 return v3
block2:
 v4 = iconst.i8 91
 return v4
}}",
                if materialized { "store v2, v5\n" } else { "" }
            );
            matrix(|tier, alloc, pools| {
                let (text, _) = compile(&src, tier, &alloc, pools);
                assert!(!text.contains("\tjmp\t"), "{text}");
                if materialized {
                    assert!(text.contains("\tjne\t"), "{text}");
                }
            });
        }
    }
}

#[test]
fn delayed_compare_reads_live_inputs_after_zeroing_an_edge_argument() {
    let source = "func @delayed(i64, i64) -> i64 cc(c) {
block0(v0: i64, v1: i64):
 v2 = icmp.ult v0, v1
 v3 = iconst.i64 0
 brif v2, block1(v3), block1(v0)
block1(v4: i64):
 return v4
}";
    let emit = |src, pools| compile(src, SelectionTier::Full, &AllocationTier::Bounded, pools);
    let (text, object) = emit(source, &keel_codegen::x86_64::REGISTERS);
    let (spilled, _) = emit(source, &SPILLED);
    for asm in [&text, &spilled] {
        assert!(!asm.contains("\tset"), "{asm}");
        let after_xor = asm.split_once("\txor\t").unwrap().1;
        assert!(after_xor.contains("\tcmp\t"), "{asm}");
    }

    // A folded load must still read memory at the original comparison.
    let memory = source
        .replace("i64, i64)", "i64, i64, ptr)")
        .replace("v1: i64)", "v1: i64, v6: ptr)")
        .replace(
            "v2 = icmp.ult v0, v1",
            "v7 = load.i64 v6\n v2 = icmp.ult v0, v7",
        );
    let (text, _) = emit(&memory, &keel_codegen::x86_64::REGISTERS);
    assert!(
        text.lines()
            .any(|line| line.contains("\tcmp\t") && line.contains("qword ptr")),
        "{text}"
    );
    assert!(text.contains("\tsetb\t"), "{text}");

    keel_test_support::native_program!("x86-delayed-branch")
        .file("branch.o", object)
        .file(
            "oracle.c",
            r#"
#include <stdint.h>
uint64_t delayed(uint64_t, uint64_t);
int main(void) {
    const uint64_t values[] = {0, 1, UINT64_C(1) << 63, UINT64_MAX};
    for (unsigned i = 0; i < 4; ++i)
        for (unsigned j = 0; j < 4; ++j) {
            uint64_t x = values[i], y = values[j];
            if (delayed(x, y) != (x < y ? 0 : x)) return 1;
        }
    return 0;
}
"#,
        )
        .link(["oracle.c", "branch.o"])
        .check();
}

#[test]
fn floating_compare_flags_keep_ordered_and_unordered_polarity() {
    for cc in ["eq", "ne", "lt", "le", "gt", "ge", "ord", "uno"] {
        let src = format!(
            "func @f(f64, f64) -> i64 {{
block0(v0: f64, v1: f64):
 v2 = fcmp.{cc} v0, v1
 brif v2, block1, block2
block1:
 v3 = iconst.i64 37
 return v3
block2:
 v4 = iconst.i64 91
 return v4
}}"
        );
        matrix(|tier, alloc, pools| {
            let (text, _) = compile(&src, tier, &alloc, pools);
            assert!(!text.contains("\tjmp\t"), "{text}");
            assert!(text.contains("\tucomisd\t"), "{text}");
        });
    }
}

#[test]
fn no_op_block_arguments_allow_inversion_and_inline_asm_defines_its_flags() {
    let src = "func @f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
 brif v0, block1(v0), block2
block1(v2: i64):
 return v2
block2:
 return v0
}";
    // A single-predecessor parameter is an alias under the default allocator.
    matrix(|tier, alloc, pools| {
        let (text, _) = compile(src, tier, &alloc, pools);
        assert!(!text.contains("\tjmp\t"), "{text}");
    });
    let src = src.replace(
        "return v2",
        "v3 = asm \"cmpq $0,%q1; sete %b0\", \"=r,r,~{cc}\"(v2) -> i8\n v4 = uext.i64 v3\n return v4",
    );
    let module = keel_ir::parse(&src).unwrap();
    keel_ir::verify_module(&module).unwrap();
    // The asm defines its own flags instead of observing the compiler's
    // branch TEST. Explicit user fragments are allowed on both object routes.
    matrix(|tier, alloc, pools| {
        let pipeline = CodegenPipeline {
            selector: &tier,
            allocator: &alloc,
        };
        let text = keel_codegen::x86_64::compile_with_pipeline(&module, pools, &pipeline).unwrap();
        let program =
            keel_codegen::x86_64::compile_program_with_pipeline(&module, pools, &pipeline).unwrap();
        assert!(text.contains("cmpq $0,"));
        assert!(text.contains("sete %"));
        assert_eq!(
            keel_asm::x86::assemble_program_object(&program).unwrap(),
            keel_asm::x86::assemble_object(&text).unwrap()
        );
    });
}

#[test]
fn false_edge_copies_run_inline_but_true_edge_copies_prevent_inversion() {
    let src = "func @f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
 brif v0, block1, block2(v1)
block1:
 return v0
block2(v2: i64):
 return v2
}";
    matrix(|tier, alloc, pools| {
        let (text, _) = compile(src, tier, &DistinctParameterHomes(&alloc), pools);
        assert!(text.contains("\tjne\t"), "{text}");
        assert!(!text.contains("_else:"), "{text}");
        assert!(!text.contains("\tjmp\t"), "{text}");
        let reversed = src.replace("block1, block2(v1)", "block2(v1), block1");
        let (text, _) = compile(&reversed, tier, &DistinctParameterHomes(&alloc), pools);
        // The distinct target home requires a real true-edge copy; jumping
        // straight to the return would skip that transfer.
        assert!(text.contains("\tje\t"), "{text}");
        assert!(text.contains("\tjmp\t"), "{text}");
    });
}

/// The true successor is next, so the false edge is not a fallthrough, and
/// only the false edge carries a copy.
const FALSE_EDGE_COPY_NOT_NEXT: &str = "func @false_copy(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
 v2 = iconst.i64 91
 brif v0, block1, block2(v2)
block1:
 v3 = iadd v0, v1
 jump block2(v3)
block2(v4: i64):
 return v4
}";

#[test]
fn copy_free_true_edge_branches_directly_when_the_false_edge_is_not_next() {
    matrix(|tier, alloc, pools| {
        let (text, _) = compile(
            FALSE_EDGE_COPY_NOT_NEXT,
            tier,
            &DistinctParameterHomes(&alloc),
            pools,
        );
        assert!(
            text.lines()
                .any(|l| l.contains("\tjne\t") && l.contains("block1")),
            "{text}"
        );
        assert!(!text.contains("_else:"), "{text}");
        // One jump from the false edge to its join; block1 falls through.
        assert_eq!(text.matches("\tjmp\t").count(), 1, "{text}");
    });
}

#[test]
fn same_target_with_different_arguments_skips_only_the_false_copy() {
    let src = "func @f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
 brif v0, block1(v0), block1(v1)
block1(v2: i64):
 return v2
}";
    matrix(|tier, alloc, pools| {
        let (text, _) = compile(src, tier, &alloc, pools);
        assert!(text.contains("\tjne\t"), "{text}");
        assert!(!text.contains("\tjmp\t"), "{text}");
        assert!(!text.contains("_else:"), "{text}");
    });
}

#[test]
fn trap_stays_on_its_original_edge() {
    let src = "func @f(i64) -> i64 {
block0(v0: i64):
 brif v0, block1, block2
block1:
 trap
block2:
 return v0
}";
    matrix(|tier, alloc, pools| {
        let (text, _) = compile(src, tier, &alloc, pools);
        assert!(
            text.lines()
                .any(|l| l.contains("\tjne\t") && l.contains("block1")),
            "{text}"
        );
        assert!(text.contains("\tud2"), "{text}");
        assert!(!text.contains("\tjmp\t"), "{text}");
    });
}

#[test]
fn allocator_only_edge_transfers_are_not_lost_or_moved_to_the_other_edge() {
    use keel_codegen::regalloc::{Allocation, AllocationInput, Loc, RegisterAllocator};
    struct EdgeTransfer {
        successor: usize,
        noop: bool,
    }
    impl RegisterAllocator for EdgeTransfer {
        fn name(&self) -> &'static str {
            "test-edge-transfer"
        }
        fn allocate(&self, input: &AllocationInput<'_>) -> Allocation {
            let mut alloc = AllocationTier::Full.allocate(input);
            let slot = Loc::Stack(alloc.spill_slots);
            alloc.spill_slots += 1;
            let block = input.func.entry_block().unwrap();
            let inst = *input.func.block_insts(block).last().unwrap();
            let src = alloc.locs[0][1].unwrap();
            alloc
                .edits
                .edge_mut(inst, self.successor)
                .push((if self.noop { src } else { slot }, src));
            alloc
        }
    }
    let module = keel_ir::parse(&source("i64", false, false)).unwrap();
    for successor in [0, 1] {
        for noop in [false, true] {
            let pipeline = CodegenPipeline {
                selector: &SelectionTier::Full,
                allocator: &EdgeTransfer { successor, noop },
            };
            let text =
                keel_codegen::x86_64::compile_with_pipeline(&module, &SPILLED, &pipeline).unwrap();
            let program =
                keel_codegen::x86_64::compile_program_with_pipeline(&module, &SPILLED, &pipeline)
                    .unwrap();
            assert_eq!(
                keel_asm::x86::assemble_program_object(&program).unwrap(),
                keel_asm::x86::assemble_object(&text).unwrap()
            );
            assert_eq!(text.contains("\tjmp\t"), successor == 0 && !noop, "{text}");
            assert_eq!(text.contains("\tjne\t"), successor == 1 || noop, "{text}");
            assert!(!text.contains("_else:"), "{text}");
            #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
            {
                use std::{fs, process::Command};
                let dir = keel_test_support::TempDir::new("edge-transfer");
                fs::write(
                    dir.join("test.o"),
                    keel_asm::x86::assemble_program_object(&program).unwrap(),
                )
                .unwrap();
                fs::write(dir.join("oracle.c"), "#include <stdint.h>\n#include <assert.h>\nextern uint64_t f(uint64_t,uint64_t,uint64_t*);\nint main(void){uint64_t v[]={0,1,~(uint64_t)0,1ULL<<63};for(int i=0;i<4;i++)for(int j=0;j<4;j++){uint64_t out=17,want=v[i]?v[j]:v[i];assert(f(v[i],v[j],&out)==want);assert(out==want);}}\n").unwrap();
                assert!(
                    Command::new("clang")
                        .args(["-O2"])
                        .arg(dir.join("oracle.c"))
                        .arg(dir.join("test.o"))
                        .arg("-o")
                        .arg(dir.join("run"))
                        .status()
                        .unwrap()
                        .success()
                );
                assert!(Command::new(dir.join("run")).status().unwrap().success());
            }
        }
    }
}

#[cfg_attr(
    not(any(
        all(target_arch = "x86_64", target_os = "linux"),
        all(target_arch = "aarch64", target_os = "macos")
    )),
    ignore = "requires Linux x86-64 or macOS ARM64"
)]
#[test]
fn native_both_outcomes_and_edge_stores_match_independent_c_oracle() {
    use std::{fs, process::Command};
    let mut src = String::new();
    let mut c = String::from("#include <stdint.h>\n#include <assert.h>\n");
    let mut checks = String::new();
    for (ty, cty) in [
        ("i8", "uint8_t"),
        ("i16", "uint16_t"),
        ("i32", "uint32_t"),
        ("i64", "uint64_t"),
        ("i128", "__uint128_t"),
    ] {
        for edges in [false, true] {
            for same in [false, true] {
                let name = format!("f{ty}_{}_{}", edges as u8, same as u8);
                src += &source(ty, edges, same).replace("@f(", &format!("@{name}("));
                c += &format!("extern {cty} {name}({cty}, {cty}, {cty}*);\n");
                checks += &format!(
                    "{{ {cty} out=0, x=({cty})values[i], y=({cty})values[j]; {cty} want={}; assert({name}(x,y,&out)==want); assert(out==want); }}\n",
                    if edges {
                        "x ? 37 : 91"
                    } else if same {
                        "y"
                    } else {
                        "x ? y : x"
                    }
                );
            }
        }
    }
    // Execute each integer condition both fused and materialized, including
    // negative/signed boundaries from the shared bit-pattern corpus.
    for (cc, expression) in [
        ("eq", "x==y"),
        ("ne", "x!=y"),
        ("slt", "(int64_t)x<(int64_t)y"),
        ("sle", "(int64_t)x<=(int64_t)y"),
        ("sgt", "(int64_t)x>(int64_t)y"),
        ("sge", "(int64_t)x>=(int64_t)y"),
        ("ult", "x<y"),
        ("ule", "x<=y"),
        ("ugt", "x>y"),
        ("uge", "x>=y"),
    ] {
        for materialized in [false, true] {
            let name = format!("cmp_{cc}_{}", materialized as u8);
            src += &format!(
                "func @{name}(i64, i64, ptr) -> i8 uext {{
block0(v0: i64, v1: i64, v5: ptr):
 v2 = icmp.{cc} v0, v1
 brif v2, block1, block2
block1:
 {} v3 = iconst.i8 37
 return v3
block2:
 v4 = iconst.i8 91
 return v4
}}",
                if materialized { "store v2, v5\n" } else { "" }
            );
            c += &format!("extern uint8_t {name}(uint64_t,uint64_t,uint8_t*);\n");
            checks += &format!(
                "{{uint64_t x=values[i],y=values[j];uint8_t stored=77;int yes=({expression});assert({name}(x,y,&stored)==(yes?37:91));assert(stored==({}? (yes?1:77):77));}}\n",
                materialized as u8
            );
        }
    }
    src += "func @alias_noop(i64) -> i64 {
block0(v0: i64):
 brif v0, block1(v0), block2
block1(v1: i64):
 return v1
block2:
 return v0
}";
    c += "extern uint64_t alias_noop(uint64_t);\n";
    checks += "assert(alias_noop((uint64_t)values[i])==(uint64_t)values[i]);\n";
    src += FALSE_EDGE_COPY_NOT_NEXT;
    c += "extern uint64_t false_copy(uint64_t,uint64_t);\n";
    checks += "{ uint64_t x=values[i], y=values[j]; assert(false_copy(x,y)==(x ? x + y : 91)); }\n";
    src += "func @same_noop(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
 brif v0, block1(v0), block1(v1)
block1(v2: i64):
 return v2
}";
    c += "extern uint64_t same_noop(uint64_t,uint64_t);\n";
    checks += "{ uint64_t x=values[i], y=values[j]; assert(same_noop(x,y)==(x ? x : y)); }\n";
    src += "func @guarded_load(i64, ptr) -> i64 {
block0(v0: i64, v1: ptr):
 brif v0, block1, block2
block1:
 v2 = load.i64 v1
 return v2
block2:
 v3 = iconst.i64 91
 return v3
}";
    c += "extern uint64_t guarded_load(uint64_t,uint64_t*);\n";
    checks +=
        "{ uint64_t x=values[i]; assert(guarded_load(0,0)==91); assert(guarded_load(1,&x)==x); }\n";
    c += &format!(
        "int main(void) {{ __uint128_t values[]={{0,1,255,256,65536,((__uint128_t)1)<<64,~(__uint128_t)0}}; for(int i=0;i<7;i++) for(int j=0;j<7;j++) {{ {checks} }} }}"
    );
    let dir = keel_test_support::TempDir::new("x86-brif");
    fs::write(dir.join("oracle.c"), c).unwrap();
    // The oracle is immutable; compile it once and link each image.
    assert!(
        Command::new("cc")
            .args(["-O2", "-c"])
            .arg(dir.join("oracle.c"))
            .arg("-o")
            .arg(dir.join("oracle.o"))
            .status()
            .unwrap()
            .success()
    );
    matrix(|tier, alloc, pools| {
        for force_copies in [false, true] {
            let pinned = DistinctParameterHomes(&alloc);
            let allocator: &dyn RegisterAllocator = if force_copies { &pinned } else { &alloc };
            // Execute on the host only. On ARM this validates the shared IR
            // fixtures and independent oracle; it makes no x86 execution claim.
            let object = if cfg!(target_arch = "x86_64") {
                compile(&src, tier, allocator, pools).1
            } else {
                let module = keel_ir::parse(&src).unwrap();
                keel_ir::verify_module(&module).unwrap();
                let pipeline = CodegenPipeline {
                    selector: &tier,
                    allocator,
                };
                let pools = if pools.caller_saved.is_empty() {
                    &SPILLED
                } else {
                    &keel_codegen::aarch64::REGISTERS
                };
                let program =
                    keel_codegen::aarch64::compile_program_with_pipeline(&module, pools, &pipeline)
                        .unwrap();
                keel_asm::assemble_program_object(&program, keel_asm::TargetFeatures::default())
                    .unwrap()
            };
            fs::write(dir.join("test.o"), object).unwrap();
            assert!(
                Command::new("cc")
                    .arg(dir.join("oracle.o"))
                    .arg(dir.join("test.o"))
                    .arg("-o")
                    .arg(dir.join("test"))
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(Command::new(dir.join("test")).status().unwrap().success());
        }
    });
}

#[test]
fn range_checks_return_the_first_failing_pointer_without_reading_ahead() {
    // A run of decimal digits terminated by a non-digit.
    let src = "func @digits(ptr) cc(c) {
block0(v0: ptr):
 v35 = load.ptr v0
 jump block1(v35)
block1(v1: ptr):
 v2 = load.i8 v1
 v3 = uext.i32 v2
 v4 = iconst.i32 48
 v5 = isub v3, v4
 v6 = iconst.i32 10
 v7 = icmp.ult v5, v6
 brif v7, block2, block6(v1)
block2:
 v8 = iconst.i64 1
 v9 = ptradd v1, v8
 v10 = load.i8 v9
 v11 = uext.i32 v10
 v12 = iconst.i32 48
 v13 = isub v11, v12
 v14 = iconst.i32 10
 v15 = icmp.ult v13, v14
 brif v15, block3, block6(v9)
block3:
 v16 = iconst.i64 1
 v17 = ptradd v9, v16
 v18 = load.i8 v17
 v19 = uext.i32 v18
 v20 = iconst.i32 48
 v21 = isub v19, v20
 v22 = iconst.i32 10
 v23 = icmp.ult v21, v22
 brif v23, block4, block6(v17)
block4:
 v24 = iconst.i64 1
 v25 = ptradd v17, v24
 v26 = load.i8 v25
 v27 = uext.i32 v26
 v28 = iconst.i32 48
 v29 = isub v27, v28
 v30 = iconst.i32 10
 v31 = icmp.ult v29, v30
 brif v31, block5, block6(v25)
block6(v34: ptr):
 store v34, v0
 return
block5:
 v32 = iconst.i64 1
 v33 = ptradd v25, v32
 jump block1(v33)
}";
    let (text, object) = compile(
        src,
        SelectionTier::Full,
        &AllocationTier::Bounded,
        &keel_codegen::x86_64::REGISTERS,
    );
    assert!(text.contains(" + 3]") && text.contains(", 4\n"), "{text}");
    keel_test_support::native_program!("x86-range-checks")
        .file("digits.o", object)
        .file(
            "main.c",
            r#"
#include <sys/mman.h>
#include <unistd.h>
extern void digits(unsigned char **);
int main(void) {
    long n = sysconf(_SC_PAGESIZE);
    if (n < 16) return 1;
    unsigned char *m = mmap(0, 2*n, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANONYMOUS, -1, 0);
    if (m == MAP_FAILED || mprotect(m+n, n, PROT_NONE)) return 2;
    unsigned char *end = m+n-1;
    for (int i = 0; i < 8; ++i) {
        unsigned char *p = end-i;
        for (int j = 0; j < i; ++j) p[j] = j%2 ? '0' : '9';
        for (int b = 0; b < 256; ++b) {
            if (b >= '0' && b <= '9') continue;
            *end = b;
            unsigned char *q = p;
            digits(&q);
            if (q != end) return 3;
        }
    }
    return 0;
}
"#,
        )
        .link(["main.c", "digits.o"])
        .check();
}
