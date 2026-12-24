mod support;
#[path = "stack_promote/unwind.rs"]
mod unwind;
use keel_ir::{Function, InstData as D, Type};

fn optimize(src: &str) -> keel_ir::Module {
    optimize_with_pass(src, "stack-promote")
}
fn optimize_with_pass(src: &str, pass: &str) -> keel_ir::Module {
    let mut m = keel_ir::parse(src).unwrap();
    keel_ir::verify_module(&m).unwrap();
    keel_opt::run_passes(&mut m, &[pass]).unwrap();
    keel_ir::verify_module(&keel_ir::parse(&m.to_string()).unwrap()).unwrap();
    m
}
fn memory(f: &Function) -> usize {
    f.layout_insts()
        .filter(|(_, i)| matches!(f.inst_data(*i), D::Load { .. } | D::Store { .. }))
        .count()
}

#[test]
fn reversed_stack_offsets_reach_both_fields_and_check_the_last_access() {
    let src = "func @fields(i32) -> i32 {
 ss0 = stack_slot 24, align 4
block0(v0: i32):
 v1 = stack_addr ss0
 v2 = iconst.i64 4
 v3 = iconst.i64 8
 jump block1
block4:
 v7 = ptradd v6, v2
 v8 = ptradd v6, v3
 v9 = iconst.i32 1
 store v0, v7
 store v9, v8
 v10 = load.i32 v8
 v11 = load.i32 v7
 v12 = iadd v10, v11
 return v12
block3:
 v6 = ptradd v5, v2
 jump block4
block2:
 v5 = ptradd v4, v2
 jump block3
block1:
 v4 = ptradd v1, v2
 jump block2
}";
    for pass in ["stack-forward", "stack-promote-large"] {
        let m = optimize_with_pass(src, pass);
        assert_eq!(memory(&m.functions[0]), 0, "{m}");
        assert_eq!(support::execute(&m.functions[0], &[41]), 42);

        // The second pointer can be formed, but dereferencing it is out of bounds.
        let past = optimize_with_pass(&src.replace("stack_slot 24", "stack_slot 20"), pass);
        assert_eq!(memory(&past.functions[0]), 4, "{past}");
    }
}

#[test]
fn size_promotes_larger_stack_copy_and_keeps_its_snapshot() {
    use std::fmt::Write as _;
    let prefix = r#"
decl @change(ptr)
func @sum(ptr) -> i32 x86_no_sse {
    ss0 = stack_slot 64, align 4
block0(v0:ptr):
    v1 = stack_addr ss0
    v2 = iconst.i64 64
    intrinsic memcpy(v1,v0,v2)
    call @change(v0)
    v3 = iconst.i32 0
"#;
    let mut source = prefix.to_owned();
    let mut total = 3;
    for word in 0..16 {
        let id = 4 + word * 4;
        writeln!(source, "    v{id} = iconst.i64 {}", word * 4).unwrap();
        writeln!(source, "    v{} = ptradd v1,v{id}", id + 1).unwrap();
        writeln!(source, "    v{} = load.i32 notrap v{}", id + 2, id + 1).unwrap();
        writeln!(source, "    v{} = iadd v{total},v{}", id + 3, id + 2).unwrap();
        total = id + 3;
    }
    writeln!(source, "    return v{total}\n}}").unwrap();
    let optimize_size = |text| {
        let mut module = keel_ir::parse(text).unwrap();
        keel_opt::run_passes_for_target(
            &mut module,
            &["stack-cleanup-size"],
            keel_opt::VectorTarget::X86Sse2,
        )
        .unwrap();
        keel_ir::verify_module(&module).unwrap();
        module.to_string()
    };
    let optimized = optimize_size(&source);
    assert!(!optimized.contains("intrinsic memcpy"), "{optimized}");
    assert!(!optimized.contains("stack_addr"), "{optimized}");
    let (before, after) = optimized.split_once("call @change").unwrap();
    assert_eq!(before.matches("load.i32").count(), 16, "{optimized}");
    assert!(!after.contains("load.i32"), "{optimized}");

    let escape = source.replace("call @change(v0)", "call @change(v1)");
    let optimized = optimize_size(&escape);
    assert!(optimized.contains("intrinsic memcpy"), "{optimized}");
    let preserve = source.replace("x86_no_sse", "x86_no_sse preserve_memory_faults");
    let optimized = optimize_size(&preserve);
    assert!(optimized.contains("intrinsic memcpy"), "{optimized}");
}
#[test]
fn late_size_cleanup_crosses_only_operand_free_compiler_barriers() {
    let source = r#"
func @read_once(ptr, i8) -> i64 x86_no_sse {
    ss0 = stack_slot 8, align 8
block0(v0: ptr, v1: i8):
    v2 = stack_addr ss0
    v3 = iconst.i64 0
    store notrap v3, v2
    asm "", "~{memory}"()
    v4 = load.i64 volatile v0
    store notrap v4, v2
    brif v1, block1, block2
block1:
    store v4, v0
    jump block2
block2:
    v5 = load.i64 notrap v2
    return v5
}
"#;
    for (body, expected) in [
        (source.to_owned(), 2),
        (
            source.replace(r#"asm "", "~{memory}"()"#, r#"asm "nop", "~{memory}"()"#),
            5,
        ),
        (
            source.replace(r#"asm "", "~{memory}"()"#, r#"asm "", "m,~{memory}"(v2)"#),
            5,
        ),
    ] {
        let mut module = keel_ir::parse(&body).unwrap();
        keel_ir::verify_module(&module).unwrap();
        keel_opt::run_passes_for_target(
            &mut module,
            &["stack-cleanup-size"],
            keel_opt::VectorTarget::X86Sse2,
        )
        .unwrap();
        keel_ir::verify_module(&module).unwrap();
        assert_eq!(memory(&module.functions[0]), expected, "{module}");
        let optimized = module.to_string();
        assert!(optimized.find("asm ").unwrap() < optimized.find("load.i64 volatile").unwrap());
    }
}

fn fixture(ty: Type) -> String {
    format!(
        "func @f({ty}, {ty}) -> {ty} {{
 ss0 = stack_slot 8, align 8
block0(v0: {ty}, v1: {ty}):
 v2 = stack_addr ss0
 store v1, v2
 v3 = iconst.{ty} 0
 jump block1(v3)
block1(v4: {ty}):
 v5 = icmp.ult v4, v0
 brif v5, block2, block3
block2:
 v6 = load.{ty} v2
 v7 = iadd v6, v4
 store v7, v2
 v8 = iconst.{ty} 1
 v9 = iadd v4, v8
 jump block1(v9)
block3:
 v10 = load.{ty} v2
 return v10
}}"
    )
}
#[test]
fn initialized_loop_recurrences_all_widths_and_tiers() {
    for ty in [Type::I8, Type::I16, Type::I32, Type::I64] {
        let src = fixture(ty);
        let m = optimize(&src);
        assert_eq!(memory(&m.functions[0]), 0, "{m}");
        let before = m.to_string();
        let mut again = m.clone();
        keel_opt::run_passes(&mut again, &["stack-promote"]).unwrap();
        assert_eq!(before, again.to_string());
        for tier in [
            keel_opt::OptimizationTier::Fast,
            keel_opt::OptimizationTier::Full,
        ] {
            let mut m = m.clone();
            keel_opt::optimize_with_tier(&mut m, tier).unwrap();
            for n in [0u64, 1, 2, 17, 63] {
                for seed in [0u64, 1, 127, 255, 65535, u64::MAX] {
                    let mask = u64::MAX >> (64 - ty.bytes().unwrap() * 8);
                    let expected = seed.wrapping_add(n * n.saturating_sub(1) / 2) & mask;
                    assert_eq!(support::execute(&m.functions[0], &[n, seed]), expected);
                }
            }
        }
    }
}
#[test]
fn disjoint_fields_and_duplicate_edges_get_independent_ssa() {
    let src = "func @f(i8, i64, i32) -> i64 {
 ss0 = stack_slot 16, align 8
block0(v0: i8, v1: i64, v2: i32):
 v3 = stack_addr ss0
 v4 = iconst.i64 8
 v5 = ptradd v3, v4
 store v1, v3
 store v2, v5
 brif v0, block1(v1), block1(v1)
block1(v6: i64):
 v7 = load.i64 v3
 v8 = load.i32 v5
 v9 = uext.i64 v8
 v10 = iadd v7, v9
 return v10
}";
    let mut m = optimize(src);
    assert_eq!(memory(&m.functions[0]), 0);
    keel_opt::run_passes(&mut m, &["dce"]).unwrap();
    for cond in [0, 1, 255] {
        assert_eq!(support::execute(&m.functions[0], &[cond, u64::MAX, 17]), 16);
    }
}
#[test]
fn initialization_can_be_in_both_arms_and_pointer_fields_are_exact() {
    let src = "func @f(i8, ptr, ptr) -> ptr {
 ss0 = stack_slot 8, align 8
block0(v0: i8, v1: ptr, v2: ptr):
 v3 = stack_addr ss0
 brif v0, block1, block2
block1:
 store v1, v3
 jump block3
block2:
 store v2, v3
 jump block3
block3:
 v4 = load.ptr v3
 return v4
}";
    let m = optimize(src);
    assert_eq!(memory(&m.functions[0]), 0);
}
#[test]
fn stores_to_a_field_that_nothing_reads_go() {
    let src = "func @unread(i64, i64) -> i64 {
 ss0 = stack_slot 16, align 8
block0(v0: i64, v1: i64):
 v2 = stack_addr ss0
 v3 = iconst.i64 8
 v4 = ptradd v2, v3
 jump block1(v0)
block1(v5: i64):
 store v5, v2
 store v5, v4
 v6 = isub v5, v1
 brif v6, block1(v6), block2
block2:
 return v5
}";
    // A byte of the second field is read in another type.
    let read = src.replace(
        " return v5",
        " v7 = load.i8 v4\n v8 = uext.i64 v7\n return v8",
    );
    for pass in ["stack-promote", "stack-promote-large"] {
        let m = optimize_with_pass(src, pass);
        assert_eq!(memory(&m.functions[0]), 0, "{m}");
        assert_eq!(support::execute(&m.functions[0], &[42, 14]), 14);
        let m = optimize_with_pass(&read, pass);
        assert_eq!(memory(&m.functions[0]), 2, "{m}");
        assert_eq!(support::execute(&m.functions[0], &[42, 14]), 14);
    }
}
#[test]
fn rejects_partial_initialization_overlap_escape_volatile_atomic_and_nonlocal_calls() {
    let original = fixture(Type::I64);
    for src in [
        original.replace("store v1, v2", ""),
        original.replace("store v1, v2", "v11 = iconst.i8 0\n store v11, v2"),
        original.replace("store v1, v2", "store volatile v1, v2"),
        original.replace("load.i64 v2", "load.i64 volatile v2"),
        format!(
            "decl @save() returns_twice\n{}",
            original.replace("store v1, v2", "store v1, v2\n call @save()")
        ),
        original.replace(
            "store v1, v2",
            "store v1, v2\n v11 = atomic_load.i64 relaxed v2",
        ),
        original.replace(
            "store v1, v2",
            "store v1, v2\n v11 = intrinsic frame_address()",
        ),
        original.replace("return v10", "return v10\nblock4:\n jump block1(v1)"),
    ] {
        let before = keel_ir::parse(&src).unwrap();
        keel_ir::verify_module(&before).unwrap();
        assert_eq!(before.to_string(), optimize(&src).to_string(), "{src}");
    }
}
#[test]
fn zero_trip_path_must_be_initialized_and_unrelated_calls_remain() {
    let src = fixture(Type::I64).replace("store v1, v2", "");
    let src = src.replace("v6 = load.i64 v2", "store v1, v2\n v6 = load.i64 v2");
    assert_eq!(memory(&optimize(&src).functions[0]), 4);
    let src = format!(
        "decl @effect()\n{}",
        fixture(Type::I64).replace("v6 = load.i64 v2", "call @effect()\n v6 = load.i64 v2")
    );
    let m = optimize(&src);
    assert_eq!(memory(&m.functions[0]), 0);
    assert_eq!(
        m.functions[0]
            .layout_insts()
            .filter(|(_, i)| matches!(m.functions[0].inst_data(*i), D::Call { .. }))
            .count(),
        1
    );
}
#[test]
fn debugger_homes_and_aliased_load_definitions_are_preserved() {
    use keel_ir::{DebugType, DebugTypeData, DebugVar, Encoding, EntityRef, StackSlot};
    let mut m = keel_ir::parse(&fixture(Type::I64)).unwrap();
    m.debug_types.push(DebugTypeData::Base {
        name: "word".into(),
        encoding: Encoding::Unsigned,
        size: 8,
    });
    m.functions[0].debug_vars.push(DebugVar {
        name: "home".into(),
        ty: DebugType::new(0),
        slot: StackSlot::new(0),
        indirect: false,
        param: false,
        scope: None,
    });
    keel_ir::verify_module(&m).unwrap();
    let before = m.to_string();
    keel_opt::run_passes(&mut m, &["stack-promote"]).unwrap();
    assert_eq!(before, m.to_string());
    let mut m = keel_ir::parse(&fixture(Type::I64)).unwrap();
    let f = &mut m.functions[0];
    let i = f
        .layout_insts()
        .find(|(_, i)| matches!(f.inst_data(*i), D::Load { .. }))
        .unwrap()
        .1;
    let result = f.first_result(i);
    let replacement = f.block_params(f.entry_block().unwrap())[1];
    f.replace_all_uses(result, replacement);
    keel_opt::find_pass("stack-promote")
        .unwrap()
        .run(f, &Default::default());
    assert_eq!(f.resolve(result), replacement);
    assert_eq!(memory(f), 4);
}
#[test]
fn full_and_size_select_their_promotion_policies() {
    for tier in [
        keel_opt::OptimizationTier::None,
        keel_opt::OptimizationTier::Fast,
        keel_opt::OptimizationTier::Basic,
        keel_opt::OptimizationTier::Full,
        keel_opt::OptimizationTier::Size,
    ] {
        assert_eq!(
            tier.pipeline().contains(&"stack-promote-large"),
            tier == keel_opt::OptimizationTier::Full
        );
        assert_eq!(
            tier.pipeline().contains(&"stack-promote-size"),
            tier == keel_opt::OptimizationTier::Size
        );
    }
}

#[test]
fn aarch64_size_limits_calls_crossed_by_promoted_fields() {
    use keel_opt::VectorTarget;

    let source = r#"
decl @side()
func @caller(i64) -> i64 {
 ss0 = stack_slot 8, align 8
block0(v0: i64):
 v1 = stack_addr ss0
 store notrap v0, v1
 call @side()
 call @side()
 jump block1
block1:
 call @side()
 call @side()
 call @side()
 v2 = load.i64 notrap v1
 return v2
}
"#;
    let fewer_calls = source.replacen(" call @side()\n", "", 1);
    let overwrite = source.replace(" v2 = load.i64", " store notrap v0, v1\n v2 = load.i64");
    for (input, target, accesses) in [
        (source, VectorTarget::Aarch64Neon, 2),
        (&fewer_calls, VectorTarget::Aarch64Neon, 0),
        (&overwrite, VectorTarget::Aarch64Neon, 0),
        (source, VectorTarget::X86Sse2, 0),
    ] {
        let mut module = keel_ir::parse(input).unwrap();
        keel_opt::run_passes_for_target(&mut module, &["stack-promote-size"], target).unwrap();
        keel_ir::verify_module(&module).unwrap();
        assert_eq!(memory(&module.functions[0]), accesses);
    }
}

#[test]
fn one_arm_initialization_is_insufficient_even_when_backedge_writes() {
    let src = fixture(Type::I64).replace(
        "store v1, v2",
        "brif v0, block4, block5\nblock4:\n store v1,v2\n jump block5\nblock5:",
    );
    let before = keel_ir::parse(&src).unwrap();
    for pass in ["stack-promote", "stack-promote-large"] {
        assert_eq!(
            before.to_string(),
            optimize_with_pass(&src, pass).to_string(),
            "{pass}"
        );
    }
}

#[test]
fn indirect_returns_twice_and_stack_lifetime_are_excluded() {
    let src = fixture(Type::I64);
    for effect in [
        "v11 = intrinsic stack_save()",
        "v11 = intrinsic stack_save()\n intrinsic stack_restore(v11)",
        "v11 = iconst.i64 1\n v12 = ptradd v2,v1\n store v11,v12",
    ] {
        let candidate = src.replace("store v1, v2", &format!("store v1,v2\n {effect}"));
        let before = keel_ir::parse(&candidate).unwrap();
        assert_eq!(before.to_string(), optimize(&candidate).to_string());
    }
    let src = "func @f(ptr, i64) -> i64 {
 ss0 = stack_slot 8, align 8
block0(v0: ptr,v1: i64):
 v2 = stack_addr ss0
 store v1,v2
 call_indirect v0() : () returns_twice
 jump block1
block1:
 v3 = load.i64 v2
 return v3
}";
    let before = keel_ir::parse(src).unwrap();
    assert_eq!(before.to_string(), optimize(src).to_string());
}

#[test]
fn markers_do_not_escape_and_a_start_uninitializes_the_slot() {
    // Each iteration starts the slot, stores and loads it, then ends it.
    let promoted = "func @f(i64, i8) -> i64 {
 ss0 = stack_slot 8, align 8
block0(v0: i64, v9: i8):
 v1 = stack_addr ss0
 jump block1
block1:
 intrinsic lifetime_start(v1)
 store v0, v1
 v2 = load.i64 v1
 intrinsic lifetime_end(v1)
 brif v9, block1, block2
block2:
 return v2
}";
    let mut m = optimize(promoted);
    assert_eq!(memory(&m.functions[0]), 0, "{m}");
    keel_opt::run_passes(&mut m, &["dce"]).unwrap();
    let text = m.to_string();
    assert!(
        !text.contains("lifetime") && !text.contains("stack_addr"),
        "{text}"
    );
    // An end changes nothing: the load after it is undefined, so promotion
    // may give it the stored value.
    let ended_only = "func @f(i64) -> i64 {
 ss0 = stack_slot 8, align 8
block0(v0: i64):
 v1 = stack_addr ss0
 intrinsic lifetime_start(v1)
 store v0, v1
 intrinsic lifetime_end(v1)
 v2 = load.i64 v1
 return v2
}";
    assert_eq!(memory(&optimize(ended_only).functions[0]), 0);
    // A load after a restart has no store to read, so it stays in memory.
    let restarted = "func @f(i64) -> i64 {
 ss0 = stack_slot 8, align 8
block0(v0: i64):
 v1 = stack_addr ss0
 intrinsic lifetime_start(v1)
 store v0, v1
 intrinsic lifetime_end(v1)
 intrinsic lifetime_start(v1)
 v2 = load.i64 v1
 return v2
}";
    let before = keel_ir::parse(restarted).unwrap();
    assert_eq!(before.to_string(), optimize(restarted).to_string());
    // The same holds when the end is the last thing a predecessor does.
    let ended = "func @f(i64, i8) -> i64 {
 ss0 = stack_slot 8, align 8
block0(v0: i64, v9: i8):
 v1 = stack_addr ss0
 intrinsic lifetime_start(v1)
 store v0, v1
 brif v9, block1, block2
block1:
 intrinsic lifetime_end(v1)
 intrinsic lifetime_start(v1)
 jump block2
block2:
 v2 = load.i64 v1
 return v2
}";
    let before = keel_ir::parse(ended).unwrap();
    for pass in ["stack-promote", "stack-promote-large"] {
        assert_eq!(
            before.to_string(),
            optimize_with_pass(ended, pass).to_string(),
            "{pass}"
        );
    }
}

fn covered_fixture(wide: Type, field: Type, offset: usize, byte: u8) -> String {
    let bits = wide.bytes().unwrap() * 8;
    let imm = ((u64::MAX / 255 * u64::from(byte)) >> (64 - bits)) as i64;
    fixture(field)
        .replace(
            "v2 = stack_addr ss0",
            &format!("v20 = stack_addr ss0\n v21 = iconst.i64 {offset}\n v2 = ptradd v20, v21"),
        )
        .replace(
            "store v1, v2",
            &format!("v22 = iconst.{wide} {imm}\n store v22, v20"),
        )
}

#[test]
fn byte_splat_initialization_promotes_every_subfield_width_and_offset() {
    for wide in [Type::I16, Type::I32, Type::I64] {
        for field in [Type::I8, Type::I16, Type::I32] {
            if field.bytes().unwrap() >= wide.bytes().unwrap() {
                continue;
            }
            for offset in 0..=(wide.bytes().unwrap() - field.bytes().unwrap()) as usize {
                for byte in [0, 1, 127, 128, 255] {
                    let src = covered_fixture(wide, field, offset, byte);
                    let mut m = optimize(&src);
                    assert_eq!(memory(&m.functions[0]), 0, "{src}\n{m}");
                    let once = m.to_string();
                    keel_opt::run_passes(&mut m, &["stack-promote"]).unwrap();
                    assert_eq!(once, m.to_string());
                    keel_opt::run_passes(&mut m, &["dce"]).unwrap();
                    let bits = field.bytes().unwrap() * 8;
                    let mask = u64::MAX >> (64 - bits);
                    let init = (u64::MAX / 255 * u64::from(byte)) & mask;
                    for n in [0u64, 1, 2, 17, 63] {
                        let expected = init.wrapping_add(n * n.saturating_sub(1) / 2) & mask;
                        assert_eq!(support::execute(&m.functions[0], &[n, 99]), expected);
                    }
                    // Exercise the production Full epilogue, not just the named pass.
                    let mut full = keel_ir::parse(&src).unwrap();
                    keel_opt::optimize_with_tier(&mut full, keel_opt::OptimizationTier::Full)
                        .unwrap();
                    assert_eq!(memory(&full.functions[0]), 0, "{full}");
                    assert_eq!(support::execute(&full.functions[0], &[0, 99]), init);
                }
            }
        }
    }
}

#[test]
fn one_wide_initializer_feeds_two_independent_loop_fields() {
    let src = covered_fixture(Type::I64, Type::I32, 0, 255)
        .replace(
            "store v22, v20",
            "store v22, v20\n v23 = iconst.i64 4\n v24 = ptradd v20, v23",
        )
        .replace(
            "v6 = load.i32 v2",
            "v25 = load.i32 v24\n v26 = iadd v25, v4\n store v26, v24\n v6 = load.i32 v2",
        )
        .replace(
            "return v10",
            "v27 = load.i32 v24\n v28 = iadd v10, v27\n return v28",
        );
    let mut m = optimize(&src);
    assert_eq!(memory(&m.functions[0]), 0, "{m}");
    keel_opt::run_passes(&mut m, &["dce"]).unwrap();
    for n in [0u64, 1, 2, 31] {
        let expected = 2u64.wrapping_mul(u64::from(u32::MAX) + n * n.saturating_sub(1) / 2)
            & u64::from(u32::MAX);
        assert_eq!(support::execute(&m.functions[0], &[n, 0]), expected);
    }
}

#[test]
fn partial_overlaps_unknown_and_nonuniform_initializers_are_not_reinterpreted() {
    let src = covered_fixture(Type::I64, Type::I32, 0, 0);
    for candidate in [
        // Both ends of a partially covering store must be rejected.
        covered_fixture(Type::I16, Type::I32, 0, 0),
        covered_fixture(Type::I64, Type::I32, 6, 0),
        src.replace("v22 = iconst.i64 0", "v22 = iconst.i64 4294967296"),
        src.replace("v22 = iconst.i64 0", "v22 = uext.i64 v1"),
        // An overlapping read would observe the promoted stores.
        src.replace("return v10", "v23 = load.i64 v20\n return v10"),
        // An overlapping partial write must invalidate the entire field.
        src.replace(
            "v6 = load.i32 v2",
            "v23 = iconst.i8 9\n store v23, v2\n v6 = load.i32 v2",
        ),
        // Covering writes with unknown bits later in the loop also disqualify.
        src.replace(
            "v6 = load.i32 v2",
            "v23 = uext.i64 v1\n store v23, v20\n v6 = load.i32 v2",
        ),
        // A loop write cannot define the value on a zero-trip exit.
        src.replace("store v22, v20", "")
            .replace("v6 = load.i32 v2", "store v22, v20\n v6 = load.i32 v2"),
    ] {
        let before = keel_ir::parse(&candidate).unwrap();
        assert_eq!(
            before.to_string(),
            optimize(&candidate).to_string(),
            "{candidate}"
        );
    }
}

#[test]
fn covering_store_is_retained_for_unpromoted_neighbor_bytes() {
    let src = covered_fixture(Type::I64, Type::I32, 0, 127)
        .replace("return v10", "v23 = iconst.i64 6\n v24 = ptradd v20, v23\n v25 = load.i16 v24\n v26 = iconst.i8 9\n store v26, v24\n v27 = uext.i32 v25\n v28 = iadd v10, v27\n return v28");
    let m = optimize(&src);
    // The i32 recurrence is in SSA, while the overlapping i16/i8 neighbor
    // accesses and the complete original i64 initializer remain in memory.
    assert_eq!(memory(&m.functions[0]), 3, "{m}");
    assert!(m.functions[0].layout_insts().any(|(_, i)| matches!(
        m.functions[0].inst_data(i), D::Store { value, .. }
        if m.functions[0].value_type(*value) == Type::I64)));
    assert!(
        !m.functions[0]
            .layout_insts()
            .any(|(_, i)| matches!(m.functions[0].inst_data(i), D::Load { ty: Type::I32, .. }))
    );
}

#[test]
fn mixed_width_fields_keep_escape_observer_and_exception_barriers() {
    let exact = fixture(Type::I32);
    let covered = covered_fixture(Type::I64, Type::I32, 0, 0);
    // Reuse every existing barrier regression with the wider initializer.
    // Memory and nonlocal observers still exclude the function.
    for effect in [
        "v23 = load.i8 volatile v20",
        "v23 = atomic_load.i8 relaxed v20",
        "v23 = intrinsic frame_address()",
        "v23 = intrinsic stack_save()",
        "call @twice()",
    ] {
        let candidate = format!(
            "decl @observe(ptr)\ndecl @twice() returns_twice\ndecl @memset(ptr, i32, i64) -> ptr\n{}",
            covered.replace("store v22, v20", &format!("store v22, v20\n {effect}"))
        );
        let before = keel_ir::parse(&candidate).unwrap();
        assert_eq!(
            before.to_string(),
            optimize(&candidate).to_string(),
            "{candidate}"
        );
    }
    // Wider initialization does not bypass the existing debug-home guard.
    let mut m = keel_ir::parse(&covered).unwrap();
    let mut exact_m = keel_ir::parse(&exact).unwrap();
    use keel_ir::{DebugType, DebugTypeData, DebugVar, Encoding, EntityRef, StackSlot};
    for module in [&mut m, &mut exact_m] {
        module.debug_types.push(DebugTypeData::Base {
            name: "field".into(),
            encoding: Encoding::Unsigned,
            size: 4,
        });
        module.functions[0].debug_vars.push(DebugVar {
            name: "home".into(),
            ty: DebugType::new(0),
            slot: StackSlot::new(0),
            indirect: false,
            param: false,
            scope: None,
        });
        let before = module.to_string();
        keel_opt::run_passes(module, &["stack-promote"]).unwrap();
        assert_eq!(before, module.to_string());
    }
}

#[test]
fn covering_writes_inside_loop_reset_the_promoted_value_in_order() {
    for after in [false, true] {
        let src = covered_fixture(Type::I64, Type::I32, 0, 255);
        let src = if after {
            src.replace("store v7, v2", "store v7, v2\n store v22, v20")
        } else {
            src.replace("v6 = load.i32 v2", "store v22, v20\n v6 = load.i32 v2")
        };
        let mut m = optimize(&src);
        assert_eq!(memory(&m.functions[0]), 0, "{m}");
        keel_opt::run_passes(&mut m, &["dce"]).unwrap();
        for n in [0u64, 1, 2, 31] {
            let expected = if after || n == 0 {
                u32::MAX
            } else {
                u32::MAX.wrapping_add(n as u32 - 1)
            };
            assert_eq!(
                support::execute(&m.functions[0], &[n, 0]),
                u64::from(expected)
            );
        }
    }
}

#[test]
fn split_initializer_constants_keep_source_location_and_scope() {
    use keel_ir::EntityRef;
    let mut m = keel_ir::parse(&covered_fixture(Type::I64, Type::I32, 0, 128)).unwrap();
    let f = &mut m.functions[0];
    let store = f
        .layout_insts()
        .find(|(_, i)| matches!(f.inst_data(*i), D::Store { .. }))
        .unwrap()
        .1;
    let loc = keel_ir::SourceLoc {
        file: keel_ir::SourceFile::new(0),
        line: 27,
        col: 5,
        scope: None,
    };
    f.set_inst_loc(store, Some(loc));
    let old: Vec<_> = f.layout_insts().map(|(_, i)| i).collect();
    keel_opt::run_passes(&mut m, &["stack-promote"]).unwrap();
    let f = &m.functions[0];
    // The pipeline compacts the function; old instructions keep their
    // printed names.
    let new: Vec<_> = f
        .layout_insts()
        .filter(|&(_, i)| !old.contains(&f.inst_name(i)))
        .collect();
    assert_eq!(new.len(), 1);
    assert_eq!(f.inst_loc(new[0].1), Some(loc));
    // Four 0x80 bytes, sign-extended from i32.
    assert_eq!(
        *f.inst_data(new[0].1),
        D::Iconst {
            ty: Type::I32,
            imm: 0x8080_8080_u32 as i32 as i64
        }
    );
}

fn large_switch() -> String {
    let mut source = String::from(
        "func @f(i64) -> i64 {\nss0 = stack_slot 8, align 8\nblock0(v0:i64):\n v1=stack_addr ss0\n v2=iconst.i64 0\n store v2,v1\n switch v0, block259, [",
    );
    for i in 1..=257 {
        if i > 1 {
            source.push_str(", ");
        }
        source.push_str(&format!("{i}: block{i}"));
    }
    source.push_str("]\n");
    for i in 1..=257 {
        source.push_str(&format!(
            "block{i}:\n v{}=iconst.i64 {}\n store v{},v1\n jump block258\n",
            1000 + i,
            i * 17,
            1000 + i,
        ));
    }
    source.push_str("block259:\n jump block258\nblock258:\n v2000=load.i64 v1\n return v2000\n}\n");
    source
}

#[test]
fn large_promotion_prunes_values_killed_on_entry_and_preserves_duplicate_edges() {
    let source = large_switch().replace("257: block257]", "257: block257, 258: block257]");
    let bounded = optimize(&source);
    assert_eq!(memory(&bounded.functions[0]), 259);
    let promoted = optimize_with_pass(&source, "stack-promote-large");
    let f = &promoted.functions[0];
    assert_eq!(memory(f), 0);
    // Only the common return and the default path need the incoming field.
    assert_eq!(
        f.blocks().map(|b| f.block_params(b).len()).sum::<usize>(),
        3
    );
    for n in [0, 1, 42, 257, 258, 259, u64::MAX] {
        let want = if (1..=258).contains(&n) {
            n.min(257) * 17
        } else {
            0
        };
        assert_eq!(support::execute(f, &[n]), want);
    }
}

#[test]
fn large_promotion_retains_initialization_lifetime_and_escape_proofs() {
    let source = large_switch();
    for negative in [
        source.replace(" store v2,v1", ""),
        source.replace(" store v2,v1", " store volatile v2,v1"),
        format!(
            "decl @capture(ptr)\n{}",
            source.replace(" store v2,v1", " call @capture(v1)\n store v2,v1")
        ),
        source.replace("block259:\n", "block259:\n intrinsic lifetime_start(v1)\n"),
        source.replace("func @f(i64) -> i64 {", "func @f(i64) -> i64 optnone {"),
    ] {
        let before = keel_ir::parse(&negative).unwrap();
        let after = optimize_with_pass(&negative, "stack-promote-large");
        assert_eq!(before.to_string(), after.to_string());
    }
}

#[test]
fn large_promotion_preserves_values_live_through_conditional_updates() {
    let mut source = String::from(
        "func @f(i64,i64) -> i64 {\nss0=stack_slot 8, align 8\nblock0(v0:i64,v1:i64):\n v2=stack_addr ss0\n v3=iconst.i64 0\n store v3,v2\n jump block1\n",
    );
    for i in 1..=257 {
        let n = 1000 + i * 5;
        source.push_str(&format!(
            "block{i}:\n v{n}=load.i64 v2\n v{}=iadd v{n},v1\n store v{},v2\n",
            n + 1,
            n + 1
        ));
        if i == 257 {
            source.push_str(" jump block258\n");
        } else {
            source.push_str(&format!(
                " v{}=iconst.i64 {i}\n v{}=icmp.ugt v0,v{}\n brif v{},block{},block258\n",
                n + 2,
                n + 3,
                n + 2,
                n + 3,
                i + 1
            ));
        }
    }
    source.push_str("block258:\n v9000=load.i64 v2\n return v9000\n}\n");
    let promoted = optimize_with_pass(&source, "stack-promote-large");
    assert_eq!(memory(&promoted.functions[0]), 0);
    for n in [0u64, 1, 2, 256, 257, 258, u64::MAX] {
        for seed in [0u64, 1, u64::MAX] {
            let want = n.clamp(1, 257).wrapping_mul(seed);
            assert_eq!(support::execute(&promoted.functions[0], &[n, seed]), want);
        }
    }
}

#[test]
fn balanced_promotion_keeps_target_speed_policies() {
    for target in [
        keel_opt::VectorTarget::Portable,
        keel_opt::VectorTarget::X86Sse2,
        keel_opt::VectorTarget::Aarch64Neon,
    ] {
        let mut module = keel_ir::parse(&large_switch()).unwrap();
        keel_opt::run_passes_for_target(&mut module, &["stack-promote-balanced"], target).unwrap();
        keel_ir::verify_module(&module).unwrap();
        assert_eq!(
            memory(&module.functions[0]),
            if target == keel_opt::VectorTarget::Aarch64Neon {
                0
            } else {
                259
            },
        );
    }
}
#[test]
fn size_normalizes_only_operand_free_interrupt_asm_outside_macro_sources() {
    use keel_ir::{InstData, Intrinsic};
    use keel_opt::VectorTarget;

    let source = r#"
func @irq(i64) -> i64 x86_no_sse {
 ss0 = stack_slot 8, align 8
block0(v0: i64):
 v1 = stack_addr ss0
 store notrap v0, v1
 asm "sti", "~{memory}"()
 v2 = load.i64 notrap v1
 return v2
}
"#;
    for (source, target, normalized) in [
        (source.to_owned(), VectorTarget::X86Sse2, true),
        (source.to_owned(), VectorTarget::Aarch64Neon, false),
        (
            format!("module_asm \".macro sti\\nnop\\n.endm\"\n{source}"),
            VectorTarget::X86Sse2,
            false,
        ),
        (
            source.replace("\"sti\"", "\"sti; nop\""),
            VectorTarget::X86Sse2,
            false,
        ),
    ] {
        let mut module = keel_ir::parse(&source).unwrap();
        keel_ir::verify_module(&module).unwrap();
        keel_opt::run_passes_for_target(
            &mut module,
            &["x86-interrupt-asm", "stack-cleanup-size"],
            target,
        )
        .unwrap();
        keel_ir::verify_module(&module).unwrap();
        let function = &module.functions[0];
        assert_eq!(
            function.layout_insts().any(|(_, inst)| matches!(
                function.inst_data(inst),
                InstData::Intrinsic {
                    id: Intrinsic::X86Sti,
                    ..
                }
            )),
            normalized
        );
        assert_eq!(
            function.layout_insts().any(|(_, inst)| matches!(
                function.inst_data(inst),
                InstData::Load { .. } | InstData::Store { .. }
            )),
            !normalized
        );
    }
}

/// A struct accumulator that each iteration copies through a temporary as
/// integer words, the way C assignment moves it.
const FLOAT_COPIES: &str = "func @sum(ptr, i32, ptr) -> f64 {
 ss0 = stack_slot 16, align 8
 ss1 = stack_slot 16, align 8
block0(v0: ptr, v1: i32, v20: ptr):
 v2 = stack_addr ss0
 v3 = iconst.i64 0
 v4 = iconst.i64 8
 v5 = ptradd v2, v4
 store notrap v3, v2
 store notrap v3, v5
 v6 = stack_addr ss1
 v7 = ptradd v6, v4
 v21 = iconst.i64 4
 v22 = ptradd v7, v21
 jump block1(v1)
block1(v8: i32):
 v9 = load.f64 v2
 v10 = load.f64 v0
 v11 = fadd v9, v10
 store v11, v6
 v12 = load.f32 v5
 v13 = fadd v12, v12
 store v13, v7
 store v12, v22
 v14 = load.i64 v6
 store notrap v14, v2
 v15 = load.i64 v7
 store notrap v15, v5
 v16 = iconst.i32 1
 v17 = isub v8, v16
 brif v17, block1(v17), block2
block2:
 v18 = load.f64 v2
 return v18
}";

fn promote_copies(src: &str) -> keel_ir::Module {
    let mut module = keel_ir::parse(src).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let passes = ["stack-forward", "stack-promote", "dce"];
    let target = keel_opt::VectorTarget::X86Sse2;
    keel_opt::run_passes_for_target(&mut module, &passes, target).unwrap();
    keel_ir::verify_module(&module).unwrap();
    module
}

#[test]
fn floating_fields_copied_as_integer_words_reach_loop_ssa() {
    let text = promote_copies(FLOAT_COPIES).to_string();
    // Only the load through the parameter is left.
    assert_eq!(text.matches("load.").count(), 1, "{text}");
    assert!(!text.contains("bitcast"), "{text}");
}

#[test]
fn only_pure_copies_take_a_floating_type() {
    // An integer use of the copied word keeps it an integer.
    let used = FLOAT_COPIES.replace(
        "store notrap v14, v2",
        "store notrap v14, v2\n v30 = iadd v14, v3\n store v30, v20",
    );
    let text = promote_copies(&used).to_string();
    assert!(text.contains("load.i64"), "{text}");
    // Two stores could expose half of a copy to a fault handler.
    let faults = FLOAT_COPIES.replace("store notrap v15, v5", "store v15, v5\n store v15, v20");
    let text = promote_copies(&faults).to_string();
    assert!(text.contains("load.i64"), "{text}");
    // A result that returns in two integer registers keeps integer words.
    let pair = "func @pair(ptr sret {i64, i64}, f64) cc(c) {
 ss0 = stack_slot 16, align 8
block0(v0: ptr, v1: f64):
 v2 = stack_addr ss0
 store v1, v2
 v3 = load.i64 v2
 store v3, v0
 v4 = iconst.i64 8
 v5 = ptradd v0, v4
 store v4, v5
 return
}";
    let text = promote_copies(pair).to_string();
    assert!(text.contains("load.i64"), "{text}");
    let text = promote_copies(&pair.replace("i64, i64", "f64, i64")).to_string();
    assert!(text.contains("store v1, v0"), "{text}");
}

#[test]
fn an_unsupported_access_keeps_only_its_own_bytes_in_memory() {
    let module = optimize(
        "func @f(i64, i128) -> i64 {
 ss0 = stack_slot 32, align 16
block0(v0: i64, v1: i128):
 v2 = stack_addr ss0
 v3 = iconst.i64 16
 v4 = ptradd v2, v3
 store v0, v4
 store v1, v2
 jump block1
block1:
 v5 = load.i128 v2
 v6 = load.i64 v4
 v7 = trunc.i64 v5
 v8 = iadd v6, v7
 return v8
}",
    );
    assert_eq!(memory(&module.functions[0]), 2, "{module}");
}

/// Walks a list of `n` nodes whose links sit in a private word, as an option
/// of a reference does: the test reads the word as `i64`, the step as `ptr`.
fn link_walk(extra: &str) -> String {
    format!(
        "func @sum(ptr) -> i64 {{
 ss0 = stack_slot 24, align 8
block0(v0: ptr):
 v1 = stack_addr ss0
 v2 = iconst.i64 8
 v3 = ptradd v1, v2
 v4 = iconst.i64 0
 v20 = iconst.i64 16
 v21 = ptradd v1, v20
 store notrap v4, v21
 store notrap v0, v3
 jump block1(v4)
block1(v5: i64):
 v6 = load.i64 notrap v3
 v7 = icmp.eq v6, v4
 brif v7, block3, block2
block2:
 v8 = load.ptr notrap v3
 v9 = load.i64 v8
 v10 = iadd v5, v9
 v11 = ptradd v8, v2
 v12 = load.i64 v11
 store notrap v12, v3
 {extra}
 jump block1(v10)
block3:
 return v5
}}"
    )
}

#[test]
fn a_word_tested_as_an_integer_and_read_as_a_pointer_is_promoted() {
    use keel_ir_interp::{Interpreter, Outcome, Val};
    use keel_opt::VectorTarget;

    let run = |m: &keel_ir::Module| {
        let mut interp = Interpreter::new(m);
        let memory = interp.memory_mut();
        let mut next = 0;
        for value in [5u64, 7, 11] {
            let bytes: Vec<_> = [value, next]
                .into_iter()
                .flat_map(u64::to_le_bytes)
                .collect();
            next = memory.alloc_bytes(&bytes, 8);
        }
        interp.call("sum", &[Val::Ptr(next)])
    };
    let source = link_walk("");
    for pass in [
        "stack-promote",
        "stack-promote-large",
        "stack-promote-balanced",
        "stack-promote-size",
    ] {
        for target in [VectorTarget::Aarch64Neon, VectorTarget::X86Sse2] {
            let mut m = keel_ir::parse(&source).unwrap();
            keel_opt::run_passes_for_target(&mut m, &[pass], target).unwrap();
            keel_ir::verify_module(&m).unwrap();
            // The reads of the nodes stay, and the neighbor is gone as well.
            assert_eq!(memory(&m.functions[0]), 2, "{pass} {target:?}\n{m}");
            assert!(
                matches!(run(&m), Outcome::Return(v) if v == [Val::I64(23)]),
                "{m}"
            );
        }
        // Without a layout, an address may be narrower than the word.
        let m = optimize_with_pass(&source, pass);
        assert!(memory(&m.functions[0]) > 2, "{pass}\n{m}");
    }
}

#[test]
fn a_pointer_word_with_another_access_to_its_bytes_stays_in_memory() {
    for extra in [
        "v13 = iconst.i32 0\n store notrap v13, v3",
        "v13 = iconst.i64 4\n v14 = ptradd v3, v13\n v15 = iconst.i8 0\n store notrap v15, v14",
        "store volatile v12, v3",
    ] {
        let source = link_walk(extra);
        let mut m = keel_ir::parse(&source).unwrap();
        let passes = ["stack-promote-large"];
        keel_opt::run_passes_for_target(&mut m, &passes, keel_opt::VectorTarget::Aarch64Neon)
            .unwrap();
        keel_ir::verify_module(&m).unwrap();
        let text = m.to_string();
        assert!(
            !text.contains("ptrtoint") && !text.contains("inttoptr"),
            "{text}"
        );
        assert!(text.contains("load.ptr notrap v3"), "{text}");
    }
}

#[test]
fn a_mixed_word_takes_the_type_of_the_values_stored_in_it() {
    // Both edges store loaded integers, and one path reads the pointer.
    let store = |ty: &str| {
        format!(
            "func @f(ptr, ptr, i64) -> i64 {{
 ss0 = stack_slot 8, align 8
block0(v0: ptr, v1: ptr, v2: i64):
 v3 = stack_addr ss0
 brif v2, block1, block2
block1:
 v4 = load.{ty} v0
 store notrap v4, v3
 jump block3
block2:
 v5 = load.{ty} v1
 store notrap v5, v3
 jump block3
block3:
 v6 = load.i64 notrap v3
 v7 = iconst.i64 -1
 v8 = icmp.ult v2, v7
 brif v8, block4, block5
block4:
 v9 = load.ptr notrap v3
 v10 = load.i64 v9
 v11 = iadd v10, v6
 return v11
block5:
 return v6
}}"
        )
    };
    for (ty, conversion) in [("i64", "inttoptr.ptr"), ("ptr", "ptrtoint.i64")] {
        let mut m = keel_ir::parse(&store(ty)).unwrap();
        let passes = ["stack-promote-large"];
        keel_opt::run_passes_for_target(&mut m, &passes, keel_opt::VectorTarget::Aarch64Neon)
            .unwrap();
        keel_ir::verify_module(&m).unwrap();
        let text = m.to_string();
        // The two loads of the stored values and the one through the pointer.
        assert_eq!(memory(&m.functions[0]), 3, "{text}");
        assert_eq!(text.matches(conversion).count(), 1, "{text}");
        assert_eq!(
            text.matches("ptrtoint").count() + text.matches("inttoptr").count(),
            1
        );
        // It stands where the other type is read, not at the stores.
        let (_, after) = text.split_once("block3(").unwrap();
        assert!(after.contains(conversion), "{text}");
    }
}

#[test]
fn selected_fields_require_two_private_initialized_arms() {
    let src = "func @fields(i8, i64, i64) -> i64 {
 ss0 = stack_slot 16, align 8
 ss1 = stack_slot 16, align 8
block0(v0: i8, v1: i64, v2: i64):
 v3 = stack_addr ss0
 v4 = stack_addr ss1
 v5 = iconst.i64 8
 v6 = ptradd v3, v5
 v7 = ptradd v4, v5
 store v1, v6
 store v2, v7
 v8 = select v0, v3, v4
 v9 = ptradd v8, v5
 v10 = load.i64 v9
 v11 = iadd v10, v1
 store v11, v9
 v12 = load.i64 v6
 v13 = load.i64 v7
 v14 = isub v12, v13
 return v14
}";
    let before = keel_ir::parse(src).unwrap();
    let after = optimize_with_pass(src, "stack-promote-large");
    assert_eq!(memory(&after.functions[0]), 0, "{after}");
    for flag in [0, 1, 2] {
        let args = [flag, 11, 17];
        assert_eq!(
            support::execute(&before.functions[0], &args),
            support::execute(&after.functions[0], &args)
        );
    }
    for rejected in [
        src.replace("store v2, v7", ""),
        src.replace("store v11", "store volatile v11"),
        src.replace("v10 = load", "intrinsic lifetime_start(v3)\n v10 = load"),
        src.replace("v10 = load", "v15 = ptrtoint.i64 v8\n v10 = load"),
    ] {
        let m = optimize_with_pass(&rejected, "stack-promote-large");
        assert!(m.to_string().contains("select v0, v3, v4"), "{m}");
    }
}

#[test]
fn promoted_loads_share_the_expressions_they_make_equal() {
    let src = "func @f(ptr, i64) -> i64 {
 ss0 = stack_slot 8, align 8
block0(v0: ptr, v1: i64):
 v2 = stack_addr ss0
 store v1, v2
 v3 = load.i64 v2
 v4 = umulhi v3, v3
 store v4, v0
 v5 = load.i64 v2
 v6 = umulhi v5, v5
 v7 = umulhi v1, v6
 v8 = umulhi v1, v6
 v9 = iadd v7, v8
 return v9
}";
    let after = optimize_with_pass(src, "stack-promote-large").to_string();
    assert_eq!(after.matches("umulhi").count(), 2, "{after}");
}
