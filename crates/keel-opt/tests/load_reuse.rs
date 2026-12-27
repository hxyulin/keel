#[path = "load_reuse/asm_memory_effects.rs"]
mod asm_memory_effects;
#[path = "load_reuse/lifetime.rs"]
mod lifetime;
#[path = "load_reuse/loops.rs"]
mod loops;

use keel_ir::{InstData, Module};

fn optimize(source: &str) -> Module {
    let mut m = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&m).unwrap();
    keel_opt::run_passes(&mut m, &["load-reuse"]).unwrap();
    m
}
fn loads(m: &Module) -> usize {
    m.functions[0]
        .layout_insts()
        .filter(|(_, i)| matches!(m.functions[0].inst_data(*i), InstData::Load { .. }))
        .count()
}
fn edge(middle: &str, ty: &str, second: &str) -> String {
    format!(
        "decl @effect(ptr)\nfunc @f(ptr, ptr, i64, i8) -> {ty} {{
block0(v0: ptr, v1: ptr, v2: i64, v3: i8):
 v4 = load.{ty} v0
 jump block1
block1:
 {middle}
 v5 = load.{ty} {second}
 return v5
}}"
    )
}

#[test]
fn successful_loads_reused_without_hoisting_and_with_exact_types() {
    for ty in ["i8", "i16", "i32", "i64", "i128", "f32", "f64", "ptr"] {
        let mut m = optimize(&edge("", ty, "v0"));
        assert_eq!(loads(&m), 1, "{ty}");
        assert!(!m.to_string().contains("return v1"));
        keel_opt::run_passes(&mut m, &["dce", "gcm"]).unwrap();
        assert_eq!(loads(&m), 1);
    }
    let src = edge("", "i64", "v0")
        .replace("v5 = load.i64", "v5 = load.i32")
        .replace("-> i64", "-> i32");
    assert_eq!(loads(&optimize(&src)), 2);
}

#[test]
fn register_neon_preserves_reads_but_neon_stores_and_memory_barriers_do_not() {
    let source = edge("v6 = neon_sqdmulh.i32x4(v4, v4)", "i32x4", "v0");
    let module = optimize(&source);
    assert_eq!(loads(&module), 1);
    assert!(module.to_string().contains("neon_sqdmulh"));
    for middle in ["neon_st1.i32x4(v0, v4)", r#"asm "", "~{memory}"()"#] {
        let module = optimize(&edge(middle, "i32x4", "v0"));
        assert_eq!(loads(&module), 2, "{module}");
    }
}

#[test]
fn stale_load_result_alias_cannot_supply_a_memory_fact() {
    let mut m = keel_ir::parse(&edge("", "i64", "v0")).unwrap();
    let f = &mut m.functions[0];
    let load = f
        .layout_insts()
        .find_map(|(_, i)| matches!(f.inst_data(i), InstData::Load { .. }).then_some(i))
        .unwrap();
    let entry = f.entry_block().unwrap();
    let unrelated = f.block_params(entry)[2];
    // The observable read remains in layout but its old result is redirected.
    // That unrelated value is not evidence of what memory contains.
    f.replace_all_uses(f.first_result(load), unrelated);
    keel_opt::run_passes(&mut m, &["load-reuse"]).unwrap();
    assert_eq!(loads(&m), 2);
    assert!(m.to_string().contains("return v5"));
}

#[test]
fn barriers_include_debugger_edits_and_lifetimes() {
    for middle in [
        "v8 = load.i64 volatile v0",
        "store volatile v2, v1",
        "v8 = atomic_load.i64 relaxed v0",
        "atomic_store relaxed v2, v0",
        "fence seq_cst",
        "call @effect(v0)",
        "asm \"\", \"~{memory}\"()",
        "intrinsic debugtrap()",
        "intrinsic stack_restore(v1)",
        "intrinsic memset(v0, v3, v2)",
    ] {
        assert_eq!(
            loads(&optimize(&edge(middle, "i64", "v0"))),
            if middle.contains("load.i64 volatile") {
                3
            } else {
                2
            },
            "{middle}"
        );
    }
}

#[test]
fn writes_use_aliases_and_circular_footprints() {
    for (offset, width, expected) in [
        ("8", "i64", 1),
        ("-8", "i64", 1),
        ("4", "i64", 2),
        ("-4", "i64", 2),
        ("-1", "i8", 1),
        ("0", "i8", 2),
        ("8", "i128", 1),
        ("-8", "i128", 2),
    ] {
        let src = format!(
            "func @f(ptr, {width}) -> i64 {{
block0(v0: ptr, v1: {width}):
 v2 = load.i64 v0
 jump block1
block1:
 v3 = iconst.i64 {offset}
 v4 = ptradd v0, v3
 store v1, v4
 v5 = load.i64 v0
 return v5
}}"
        );
        assert_eq!(loads(&optimize(&src)), expected, "{offset}/{width}");
    }
    for (store, expected) in [
        ("store v2, v1", 2),
        ("store v3, v0", 2),
        ("store v2, v0", 1),
    ] {
        assert_eq!(loads(&optimize(&edge(store, "i64", "v0"))), expected);
    }
}

#[test]
fn repeated_indexed_reads_require_the_same_base_and_index() {
    for (args, middle, expected) in [
        ("v0, v2", "", 1),
        ("v1, v2", "", 2),
        ("v0, v3", "", 2),
        // A different index can still point at the same byte.
        ("v0, v2", "v8 = ptradd v0, v3\n store v4, v8", 2),
    ] {
        let source = format!(
            "func @f(ptr, ptr, i64, i64, i8) -> i32 {{
block0(v0: ptr, v1: ptr, v2: i64, v3: i64, v4: i8):
 v5 = ptradd v0, v2
 v6 = load.i32 v5
 jump block1
block1:
 {middle}
 v7 = ptradd {args}
 v9 = load.i32 v7
 return v9
}}"
        );
        assert_eq!(loads(&optimize(&source)), expected, "{source}");
    }
}

#[test]
fn canonical_constant_paths_and_checked_overflow() {
    for (offset, expected) in [("-8", 1), ("9223372036854775807", 2)] {
        let src = format!(
            "func @f(ptr, i64) -> i64 {{
block0(v0: ptr, v1: i64):
 v2 = iconst.i64 8
 v3 = ptradd v0, v2
 v4 = iconst.i64 {offset}
 v5 = ptradd v3, v4
 v6 = load.i64 v0
 jump block1
block1:
 v7 = load.i64 v5
 return v7
}}"
        );
        assert_eq!(loads(&optimize(&src)), expected);
    }
    let src = edge(
        "v8 = iconst.i64 9223372036854775807\n v9 = ptradd v0, v8\n v10 = iconst.i64 1\n v11 = ptradd v9, v10\n store v2, v11",
        "i64",
        "v0",
    );
    assert_eq!(loads(&optimize(&src)), 2);
}

#[test]
fn siblings_and_merges_have_separate_states() {
    let m = optimize(
        "func @f(ptr, i64) -> i64 {
block0(v0: ptr, v1: i64):
 brif v1, block1, block2
block1:
 v2 = load.i64 v0
 jump block3
block2:
 v3 = load.i64 v0
 jump block3
block3:
 v4 = load.i64 v0
 return v4
}",
    );
    assert_eq!(loads(&m), 3);
    // A write on one sibling cannot contaminate the other sibling's snapshot.
    let m = optimize(
        "func @f(ptr, i64) -> i64 {
block0(v0: ptr, v1: i64):
 v2 = load.i64 v0
 brif v1, block1, block2
block1:
 store v1, v0
 v3 = load.i64 v0
 return v3
block2:
 v4 = load.i64 v0
 return v4
}",
    );
    assert_eq!(loads(&m), 1);
    assert!(m.to_string().contains("return v2"));
    assert!(m.to_string().contains("return v1"));
}

#[test]
fn block_arguments_are_not_assumed_equal_and_raw_aliases_resolve() {
    let m = optimize(
        "func @f(ptr) -> i64 {
block0(v0: ptr):
 v1 = load.i64 v0
 jump block1(v0)
block1(v2: ptr):
 v3 = load.i64 v2
 return v3
}",
    );
    assert_eq!(loads(&m), 2);
    let mut m = keel_ir::parse(&edge("", "i64", "v1")).unwrap();
    let f = &mut m.functions[0];
    let params = f.block_params(f.entry_block().unwrap()).to_vec();
    f.replace_all_uses(params[1], params[0]);
    keel_opt::run_passes(&mut m, &["load-reuse"]).unwrap();
    assert_eq!(loads(&m), 1);
}

#[test]
fn intervening_faulting_loads_stay_in_order_and_volatile_is_never_reused() {
    let m = optimize(&edge("v8 = load.i8 v1", "i64", "v0"));
    assert_eq!(loads(&m), 2);
    let text = m.to_string();
    assert!(text.find("load.i64").unwrap() < text.find("load.i8").unwrap());
    assert!(text.contains("return v4"));
    assert_eq!(loads(&optimize(&edge("", "i64", "volatile v0"))), 2);
    let src = edge("", "i64", "v0").replace("v4 = load.i64 v0", "v4 = load.i64 volatile v0");
    assert_eq!(loads(&optimize(&src)), 2);
}

#[test]
fn chain_and_fact_budgets_are_conservative() {
    let mut source =
        String::from("func @f(ptr) -> i64 {\nblock0(v0: ptr):\n v1 = load.i64 v0\n jump block1\n");
    for i in 1..10 {
        source += &format!("block{i}:\n jump block{}\n", i + 1);
    }
    source += "block10:\n v2 = load.i64 v0\n return v2\n}";
    assert_eq!(loads(&optimize(&source)), 2);
    let mut source = String::from("func @f(ptr) -> i64 {\nblock0(v0: ptr):\n v1 = load.i64 v0\n");
    for i in 0..128 {
        source += &format!(
            " v{} = iconst.i64 {}\n v{} = ptradd v0, v{}\n v{} = load.i64 v{}\n",
            3 * i + 2,
            (i + 1) * 8,
            3 * i + 3,
            3 * i + 2,
            3 * i + 4,
            3 * i + 3
        );
    }
    source += " jump block1\nblock1:\n v400 = load.i64 v0\n return v400\n}";
    assert_eq!(loads(&optimize(&source)), 130);
}

#[test]
fn full_only_default_admission() {
    for tier in [
        keel_opt::OptimizationTier::Fast,
        keel_opt::OptimizationTier::Full,
    ] {
        assert_eq!(
            tier.pipeline().contains(&"load-reuse"),
            tier == keel_opt::OptimizationTier::Full
        );
    }
}

#[test]
fn debugger_variable_homes_are_not_reused_across_blocks() {
    let m = optimize(
        "dtype dt0 = base \"long\" signed 8
func @f() -> i64 {
 ss0 = stack_slot 8, align 8
 dvar \"x\" dt0 ss0
block0:
 v0 = stack_addr ss0
 v1 = load.i64 v0
 jump block1
block1:
 v2 = load.i64 v0
 return v2
}",
    );
    assert_eq!(loads(&m), 2);
}

#[test]
fn debug_reuse_leaves_the_conditional_stop_in_the_final_ir() {
    // Reusing the two reads before instcombine turns the comparison into a
    // constant and deletes the source stop for the conditional.
    let m = keel_ir::parse(
        r#"file f0 = "f.c"
dtype dt0 = base "long" signed 8
decl @failed()
func @f(i64) -> i64 {
 ss0 = stack_slot 8, align 8
 dvar "t" dt0 ss0
block0(v0: i64):
 v1 = stack_addr ss0 !f0:4:6
 store notrap v0, v1 !f0:4:6
 v2 = load.i64 notrap v1 !f0:5:17
 v3 = load.i64 notrap v1 !f0:5:17
 v4 = icmp.ne v2, v3 !f0:5:17
 brif v4, block1, block2 !f0:5:17
block1:
 call @failed() !f0:6:8
 jump block2 !f0:6:8
block2:
 v5 = load.i64 notrap v1 !f0:7:1
 return v5 !f0:7:1
}"#,
    )
    .unwrap();
    use keel_opt::OptimizationTier::{Balanced, Full, Size};
    for tier in [Balanced, Full, Size] {
        let mut result = m.clone();
        keel_opt::optimize_with_tier(&mut result, tier).unwrap();
        keel_ir::verify_module(&result).unwrap();
        assert_eq!(loads(&result), 2, "{tier:?}");
        assert!(result.to_string().contains("brif"), "{tier:?}");
    }
}

#[test]
fn debugger_home_reuse_stops_at_source_and_memory_boundaries() {
    let point = "!f0:2:4 ds0";
    for (middle, next, expected) in [
        ("", point, 1),
        ("", "", 2),
        ("", "!f0:2:5 ds0", 2),
        ("", "!f0:3:4 ds0", 2),
        ("", "!f1:2:4 ds0", 2),
        ("", "!f0:2:4 ds1", 2),
        ("v4 = iconst.i64 1 !f0:3:4 ds0", point, 2),
        ("store v1, v0 !f0:2:4 ds0", point, 2),
        ("call @pure() !f0:2:4 ds0", point, 2),
        ("asm \"\", \"\"() !f0:2:4 ds0", point, 2),
        ("fence seq_cst !f0:2:4 ds0", point, 2),
        ("v4 = atomic_load.i64 relaxed v0 !f0:2:4 ds0", point, 2),
        ("intrinsic lifetime_start(v0) !f0:2:4 ds0", point, 2),
        ("intrinsic lifetime_end(v0) !f0:2:4 ds0", point, 2),
        ("intrinsic debugtrap() !f0:2:4 ds0", point, 2),
        ("v4 = load.i64 volatile v0 !f0:2:4 ds0", point, 3),
        ("jump block1 !f0:2:4 ds0\nblock1:", point, 2),
    ] {
        let mut m = optimize(&format!(
            r#"file f0 = "f.c"
file f1 = "f.h"
dtype dt0 = base "long" signed 8
decl @pure() contract(memory(argmem: none, other: none, inaccessible: none), nofree, nosync, nocallback)
func @f() -> i64 {{
 ss0 = stack_slot 8, align 8
 dscope ds0
 dscope ds1
 dvar "x" dt0 ss0
block0:
 v0 = stack_addr ss0
 v1 = load.i64 notrap v0 {point}
 v5 = imul v1, v1 {point}
 {middle}
 v2 = load.i64 notrap v0 {next}
 v6 = imul v2, v2 {next}
 v3 = iadd v5, v6 {next}
 return v3
}}"#
        ));
        keel_opt::run_passes(&mut m, &["debug-load-reuse"]).unwrap();
        keel_ir::verify_module(&m).unwrap();
        assert_eq!(loads(&m), expected, "{middle} then {next}");
        // This pass must not coalesce the products after home reuse.
        assert_eq!(m.to_string().matches("imul ").count(), 2);
    }
}

#[test]
fn stack_slots_are_told_apart_in_every_block() {
    // block1 computes the address of ss0 again, as it does after code motion.
    let reload = |ty: &str, middle: &str| {
        let m = optimize(&format!(
            "decl @effect(ptr)
func @f({ty}, ptr, i64) -> {ty} {{
 ss0 = stack_slot 16, align 8
 ss1 = stack_slot 16, align 8
block0(v0: {ty}, v1: ptr, v2: i64):
 v3 = stack_addr ss0
 v4 = stack_addr ss1
 store notrap v0, v3
 jump block1
block1:
 v5 = stack_addr ss0
 v6 = stack_addr ss1
 v7 = iconst.i64 8
 v8 = iconst.i64 -8
 v9 = iconst.i64 16
 {middle}
 v20 = load.{ty} notrap v5
 return v20
}}"
        ));
        keel_ir::verify_module(&m).unwrap();
        loads(&m)
    };
    for ty in ["i64", "ptr"] {
        for (middle, expected) in [
            ("", 0),
            ("store notrap v2, v6", 0),
            ("store notrap v1, v6", 0),
            ("v10 = ptradd v5, v7\n store notrap v1, v10", 0),
            ("v10 = ptradd v6, v7\n store notrap v2, v10", 0),
            // Outside of ss1, or partly.
            ("v10 = ptradd v6, v8\n store v2, v10", 1),
            ("v10 = ptradd v6, v9\n store v2, v10", 1),
            ("v10 = ptradd v6, v2\n store v2, v10", 1),
            // Over ss0, and through an unknown address.
            (
                "v11 = iconst.i64 4\n v10 = ptradd v5, v11\n store notrap v1, v10",
                1,
            ),
            ("store v1, v1", 1),
            ("call @effect(v5)", 1),
        ] {
            assert_eq!(reload(ty, middle), expected, "{ty}: {middle}");
        }
    }
}

#[test]
fn a_forwarded_pointer_can_write_back_into_the_same_stack_slot() {
    use keel_ir_interp::{Interpreter, Outcome, Val};

    // The address of the overlapping store is recorded before v3 folds to v1.
    let source = "func @f(i64) -> i64 {
 ss0 = stack_slot 16, align 8
 ss1 = stack_slot 8, align 8
block0(v0: i64):
 v1 = stack_addr ss0
 v2 = stack_addr ss1
 store notrap v1, v2
 v3 = load.ptr notrap v2
 v4 = iconst.i64 4
 v5 = ptradd v3, v4
 store notrap v0, v1
 store notrap v0, v5
 v6 = load.i64 notrap v1
 return v6
}";
    for passes in [&[][..], &["memory-forward"], &["load-reuse"]] {
        let mut module = keel_ir::parse(source).unwrap();
        keel_opt::run_passes(&mut module, passes).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let mut interpreter = Interpreter::for_function(&module.functions[0]);
        let result = interpreter.call("f", &[Val::I64(0x1122_3344_5566_7788)]);
        assert_eq!(
            result,
            Outcome::Return(vec![Val::I64(0x5566_7788_5566_7788)]),
            "{passes:?}: {module}"
        );
    }
}

#[test]
fn restrict_only_retains_disjoint_eligible_roots() {
    for (contract, expected) in [
        (" restrict_params(0, 1)", 1),
        (" restrict_params(0)", 2),
        ("", 2),
    ] {
        let src =
            edge("store v2, v1", "i64", "v0").replace("-> i64 {", &format!("-> i64{contract} {{"));
        assert_eq!(loads(&optimize(&src)), expected);
    }
}

#[test]
fn equal_width_different_types_and_vector_shapes_do_not_match() {
    for (first, second) in [("i32", "f32"), ("i64", "f64"), ("i8x16", "i32x4")] {
        let src = edge("", first, "v0")
            .replace(&format!("-> {first}"), &format!("-> {second}"))
            .replace(
                &format!("v5 = load.{first}"),
                &format!("v5 = load.{second}"),
            );
        assert_eq!(loads(&optimize(&src)), 2);
    }
    for shape in keel_ir::VectorType::ALL_128 {
        assert_eq!(loads(&optimize(&edge("", &shape.to_string(), "v0"))), 1);
    }
}

fn written(prior: &str, middle: &str, flags: &str) -> String {
    format!(
        "decl @effect(ptr)\nfunc @f(ptr, i64, ptr) -> i64 {{
block0(v0: ptr, v1: i64, v2: ptr):
 {prior}
 store v1, v0
 jump block1
block1:
 {middle}
 v4 = load.i64 {flags} v0
 return v4
}}"
    )
}
#[test]
fn exact_stores_forward_across_edges_after_successful_reads() {
    let m = optimize(&written("v3 = load.i64 v0", "", ""));
    assert_eq!(loads(&m), 1);
    assert!(m.to_string().contains("return v1"));
    assert_eq!(
        m.functions[0]
            .layout_insts()
            .filter(|&(_, i)| matches!(m.functions[0].inst_data(i), InstData::Store { .. }))
            .count(),
        1
    );
}
#[test]
fn a_store_does_not_erase_the_first_potential_read_fault() {
    for prior in ["", "v3 = iconst.i64 0"] {
        let m = optimize(&written(prior, "", ""));
        assert_eq!(loads(&m), 1);
        assert!(!m.to_string().contains("return v1"));
    }
    let source = written("", "", "").replace("store v1, v0", "store notrap v1, v0");
    assert_eq!(loads(&optimize(&source)), 1);
    let m = optimize(&written("", "", "notrap"));
    assert_eq!(loads(&m), 0);
    assert!(m.to_string().contains("return v1"));
}
#[test]
fn writes_barriers_and_type_changes_discard_store_readability() {
    for middle in [
        "call @effect(v0)",
        "store v1, v2",
        "fence acquire",
        "v5 = iconst.i8 0\n store v5, v0",
    ] {
        assert_eq!(
            loads(&optimize(&written("v3 = load.i64 v0", middle, ""))),
            2,
            "{middle}"
        );
    }
    let text = written("v3 = load.i64 v0", "", "").replace("store v1, v0", "store volatile v1, v0");
    assert_eq!(loads(&optimize(&text)), 2);
    let text = written("v3 = load.i64 v0", "", "")
        .replace("store v1, v0", "v5 = iconst.i32 9\n store v5, v0")
        .replace("v4 = load.i64", "v4 = load.i32")
        .replace("-> i64", "-> i32");
    assert_eq!(loads(&optimize(&text)), 2);
}
#[test]
fn exact_store_values_keep_all_scalar_bit_patterns_and_types() {
    for ty in ["i8", "i16", "i32", "i64", "i128", "f32", "f64", "ptr"] {
        let src = format!(
            "func @f(ptr, {ty}) -> {ty} {{
block0(v0: ptr, v1: {ty}):
 v2 = load.{ty} v0
 store v1, v0
 jump block1
block1:
 v3 = load.{ty} v0
 return v3
}}"
        );
        let m = optimize(&src);
        assert_eq!(loads(&m), 1, "{ty}");
        assert!(m.to_string().contains("return v1"), "{m}");
        keel_ir::verify_module(&m).unwrap();
    }
}

#[test]
fn merges_retain_only_identical_successful_reads_on_every_path() {
    for (middle, expected) in [
        ("", 1),
        ("store v2, v0", 2),
        ("call @effect(v0)", 2),
        ("v9 = load.i64 volatile v0", 3),
    ] {
        let source = format!(
            "decl @effect(ptr)
func @f(ptr, i8, i64) -> i64 {{
block0(v0: ptr, v1: i8, v2: i64):
 v3 = load.i64 v0
 brif v1, block1, block2
block1:
 {middle}
 jump block3
block2:
 jump block3
block3:
 v4 = load.i64 v0
 return v4
}}"
        );
        assert_eq!(loads(&optimize(&source)), expected, "{source}");
    }
}

#[test]
fn equal_stores_at_merge_do_not_establish_readability() {
    for notrap in ["", " notrap"] {
        let source = format!(
            "func @f(ptr, i8, i64) -> i64 {{
block0(v0: ptr, v1: i8, v2: i64):
 brif v1, block1, block2
block1:
 store v2, v0
 jump block3
block2:
 store v2, v0
 jump block3
block3:
 v3 = load.i64{notrap} v0
 return v3
}}"
        );
        assert_eq!(loads(&optimize(&source)), usize::from(notrap.is_empty()));
    }
}

#[test]
fn merge_readability_requires_a_successful_read_on_every_path() {
    let m = optimize(
        "func @f(ptr, i8, i64) -> i64 {
block0(v0: ptr, v1: i8, v2: i64):
 brif v1, block1, block2
block1:
 v3 = load.i64 v0
 store v2, v0
 jump block3
block2:
 store v2, v0
 jump block3
block3:
 v4 = load.i64 v0
 return v4
}",
    );
    assert_eq!(loads(&m), 2);
    assert!(m.to_string().contains("v4 = load.i64"));
}

#[test]
fn unreachable_predecessor_cannot_supply_or_preserve_memory_facts() {
    let m = optimize(
        "func @f(ptr) -> i64 {
block0(v0: ptr):
 v1 = load.i64 v0
 jump block1
block1:
 v2 = load.i64 v0
 return v2
block2:
 jump block1
}",
    );
    assert_eq!(loads(&m), 2);
}

#[test]
fn completed_merge_predecessor_budget_has_an_exact_boundary() {
    for count in [8, 9] {
        let join = count + 1;
        let cases = (2..=count)
            .map(|i| format!("{}: block{i}", i - 2))
            .collect::<Vec<_>>()
            .join(", ");
        let mut source = format!(
            "func @f(ptr, i64) -> i64 {{\nblock0(v0: ptr, v1: i64):\n v2 = load.i64 v0\n switch v1, block1, [{cases}]\n"
        );
        for i in 1..=count {
            source += &format!("block{i}:\n jump block{join}\n");
        }
        source += &format!("block{join}:\n v3 = load.i64 v0\n return v3\n}}");
        assert_eq!(loads(&optimize(&source)), if count == 8 { 1 } else { 2 });
    }
}

fn carried_hash() -> &'static str {
    "func @hash(ptr,ptr,i64)->i64 {
block0(v0:ptr,v1:ptr,v2:i64):
 v3=load.i64 v0
 v4=iconst.i64 0
 v5=icmp.ne v2,v4
 brif v5,block1(v4),block2
block1(v6:i64):
 v7=ptradd v1,v6
 v8=load.i8 v7
 v9=load.i64 v0
 v10=uext.i64 v8
 v11=xor v9,v10
 v12=iconst.i64 1099511628211
 v13=imul v11,v12
 store v13,v0
 v14=iconst.i64 1
 v15=iadd v6,v14
 v16=icmp.ult v15,v2
 brif v16,block1(v15),block2
block2:
 v17=load.i64 v0
 return v17
}"
}

#[test]
fn loop_carries_stored_values_without_moving_reads_or_writes() {
    use keel_ir_interp::{Interpreter, Outcome, Val};
    let before = keel_ir::parse(carried_hash()).unwrap();
    let after = optimize(carried_hash());
    keel_ir::verify_module(&after).unwrap();
    assert_eq!(
        loads(&after),
        3,
        "Entry and exit hash reads and input byte read remain"
    );
    assert_eq!(after.to_string().matches("store ").count(), 1);
    let mut again = after.clone();
    keel_opt::run_passes(&mut again, &["load-reuse"]).unwrap();
    assert_eq!(after.to_string(), again.to_string());
    for n in [0, 1, 8, 31] {
        // Input may overlap any byte of the digest. Each write must stay
        // visible to later byte reads; carrying the hash adds no noalias rule.
        for offset in [0, 1, 7, 8, 16] {
            let mut outputs = Vec::new();
            for m in [&before, &after] {
                let mut i = Interpreter::for_function(&m.functions[0]).with_load_trace();
                let bytes: Vec<_> = (0..64).map(|v| (v * 137 + 17) as u8).collect();
                let p = i.memory_mut().alloc_bytes(&bytes, 8);
                let outcome = i.call("hash", &[Val::Ptr(p), Val::Ptr(p + offset), Val::I64(n)]);
                let Outcome::Return(result) = outcome else {
                    panic!("{outcome:?}")
                };
                outputs.push((
                    result,
                    i.memory().read(p, 64).unwrap().to_vec(),
                    i.load_trace()
                        .iter()
                        .filter(|&&a| a != p)
                        .map(|a| a - p)
                        .collect::<Vec<_>>(),
                ));
            }
            // The input at p also aliases the hash read in this address-only
            // trace. Memory and results cover that case independently.
            assert_eq!(outputs[0], outputs[1], "n={n}, offset={offset}");
        }
    }
}

#[test]
fn loop_carry_requires_a_successful_entry_read_and_no_other_writes() {
    for src in [
        carried_hash().replace(" v3=load.i64 v0\n", ""),
        carried_hash().replace("store v13,v0", "store volatile v13,v0"),
        carried_hash().replace("v8=load.i8 v7", "v8=load.i8 volatile v7"),
        carried_hash().replace("store v13,v0", "store v13,v0\n store v8,v7"),
        carried_hash().replace("store v13,v0", "store v13,v0\n fence seq_cst"),
        carried_hash().replace("v8=load.i8 v7", "v8=atomic_load.i8 relaxed v7"),
        format!(
            "decl @effect(ptr)\n{}",
            carried_hash().replace("store v13,v0", "store v13,v0\n call @effect(v0)")
        ),
    ] {
        let before = keel_ir::parse(&src).unwrap();
        let after = optimize(&src);
        keel_ir::verify_module(&after).unwrap();
        // Ordinary local forwarding may still remove the final exit read.
        let header = before.functions[0].blocks().nth(1).unwrap();
        assert_eq!(
            before.functions[0].block_params(header).len(),
            after.functions[0].block_params(header).len(),
            "{src}"
        );
    }
}

#[test]
fn loop_carry_does_not_turn_a_redirected_read_into_unused_phis() {
    let mut m = keel_ir::parse(carried_hash()).unwrap();
    let f = &mut m.functions[0];
    let b = f.blocks().nth(1).unwrap();
    let iv = f.block_params(b)[0];
    let load = f
        .block_insts(b)
        .iter()
        .copied()
        .find(|&i| {
            matches!(
                f.inst_data(i),
                InstData::Load {
                    ty: keel_ir::Type::I64,
                    ..
                }
            )
        })
        .unwrap();
    f.replace_all_uses(f.first_result(load), iv);
    keel_opt::run_passes(&mut m, &["load-reuse"]).unwrap();
    assert_eq!(m.functions[0].block_params(b).len(), 1);
    let before = m.to_string();
    keel_opt::run_passes(&mut m, &["load-reuse"]).unwrap();
    assert_eq!(before, m.to_string());
}

#[test]
fn local_loop_store_starts_a_fresh_availability_chain() {
    let mut src = carried_hash().replace("brif v5,block1(v4),block2", "brif v5,block10,block2");
    let chain = (10..17)
        .map(|b| {
            format!(
                "block{b}:\n jump {}\n",
                if b == 16 {
                    "block1(v4)".to_owned()
                } else {
                    format!("block{}", b + 1)
                }
            )
        })
        .collect::<String>();
    src = src.replace("block1(v6:i64):", &format!("{chain}block1(v6:i64):"));
    let second = "block20(v106:i64):
 v107=ptradd v1,v106
 v108=load.i8 v107
 v109=load.i64 v0
 v110=uext.i64 v108
 v111=xor v109,v110
 v112=iconst.i64 1099511628211
 v113=imul v111,v112
 store v113,v0
 v114=iconst.i64 1
 v115=iadd v106,v114
 v116=icmp.ult v115,v2
 brif v116,block20(v115),block2
";
    src = src
        .replace(
            "brif v16,block1(v15),block2",
            "brif v16,block1(v15),block20(v4)",
        )
        .replace("block2:\n", &format!("{second}block2:\n"));
    let m = optimize(&src);
    keel_ir::verify_module(&m).unwrap();
    assert_eq!(
        loads(&m),
        4,
        "Entry/exit hash reads and one byte read in each loop: {m}"
    );
}

#[test]
fn dependent_expressions_reuse_values_without_merging_local_constants() {
    let src = "func @tag(ptr,i64)->i64 {
block0(v0:ptr,v1:i64):
 v2=load.i64 v0
 v3=iconst.i64 1099511628211
 v4=and v2,v3
 brif v1,block1,block2
block1:
 v5=load.i64 v0
 v6=iconst.i64 1099511628211
 v7=and v5,v6
 v8=iadd v7,v6
 return v8
block2:
 return v4
}";
    let src = src
        .replace("v4=and v2,v3", "v4=and v2,v3\n v20=imul v1,v1")
        .replace(
            "v8=iadd v7,v6",
            "v8=iadd v7,v6\n v21=imul v1,v1\n v22=iadd v8,v21",
        )
        .replace("return v8", "return v22")
        .replace("return v4", "return v20");
    let after = optimize(&src);
    keel_ir::verify_module(&after).unwrap();
    assert_eq!(loads(&after), 1);
    let f = &after.functions[0];
    assert_eq!(
        f.layout_insts()
            .filter(|(_, i)| matches!(
                f.inst_data(*i),
                InstData::Binary {
                    op: keel_ir::BinaryOp::And,
                    ..
                }
            ))
            .count(),
        1
    );
    assert_eq!(
        f.layout_insts()
            .filter(|(_, i)| matches!(
                f.inst_data(*i),
                InstData::Binary {
                    op: keel_ir::BinaryOp::Imul,
                    ..
                }
            ))
            .count(),
        2,
        "Preserve unrelated code-motion choices"
    );
    let constants: Vec<_> = f
        .layout_insts()
        .filter(|(_, i)| matches!(f.inst_data(*i), InstData::Iconst { .. }))
        .collect();
    assert_eq!(constants.len(), 2, "Preserve GCM's literal copies");
    let local = f.first_result(constants[1].1);
    assert!(f.layout_insts().any(|(_,i)| matches!(f.inst_data(i),InstData::Binary {op:keel_ir::BinaryOp::Iadd,args} if args.contains(&local))));
}

#[test]
fn duplicate_edges_consume_one_snapshot_and_keep_the_last_successor() {
    let m = optimize(
        "func @f(ptr, i8) -> i64 {
block0(v0: ptr, v1: i8):
 v2 = load.i64 v0
 brif v1, block1, block2
block1:
 brif v1, block3, block3
block2:
 jump block3
block3:
 v3 = load.i64 v0
 return v3
}",
    );
    assert_eq!(loads(&m), 1, "{m}");
    assert!(m.to_string().contains("return v2"), "{m}");
}

#[test]
fn snapshot_consumers_use_arena_indices_after_block_removal() {
    let mut m = keel_ir::parse(
        "func @f(ptr, i8) -> i64 {
block0(v0: ptr, v1: i8):
 v2 = load.i64 v0
 brif v1, block2, block3
block1:
 return v2
block2:
 v3 = load.i64 v0
 return v3
block3:
 v4 = load.i64 v0
 return v4
}",
    )
    .unwrap();
    let dead = m.functions[0].blocks().nth(1).unwrap();
    m.functions[0].remove_block(dead);
    keel_ir::verify_module(&m).unwrap();
    keel_opt::run_passes(&mut m, &["load-reuse"]).unwrap();
    assert_eq!(loads(&m), 1, "{m}");
    keel_ir::verify_module(&m).unwrap();
}
