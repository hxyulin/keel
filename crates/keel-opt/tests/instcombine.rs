#[path = "instcombine/algebra.rs"]
mod algebra;
#[path = "instcombine/boolean.rs"]
mod boolean;
#[path = "instcombine/byte_access.rs"]
mod byte_access;
#[path = "instcombine/canonical_constants.rs"]
mod canonical_constants;
#[path = "instcombine/conditions.rs"]
mod conditions;
#[path = "instcombine/fields.rs"]
mod fields;
#[path = "instcombine/overflow_fold.rs"]
mod overflow_fold;

mod support;
use support::execute;

fn optimize(source: &str) -> (keel_ir::Module, keel_ir::Module) {
    let original = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&original).unwrap();
    let mut optimized = original.clone();
    keel_opt::run_passes(&mut optimized, &["instcombine", "dce"]).unwrap();
    (original, optimized)
}

#[test]
fn power_of_two_arithmetic_is_exhaustive_at_i8_and_covers_wide_boundaries() {
    for ty in ["i8", "i16", "i32", "i64"] {
        let width = ty[1..].parse::<u32>().unwrap();
        for (op, expected) in [("imul", "shl"), ("udiv", "ushr"), ("urem", "and")] {
            for shift in 1..width {
                let power = (1u64 << shift) as i64;
                let source = format!(
                    "func @f({ty}) -> {ty} {{\nblock0(v0: {ty}):\n    v1 = iconst.{ty} {power}\n    v2 = {op} v0, v1\n    return v2\n}}"
                );
                let (original, mut optimized) = optimize(&source);
                assert!(
                    optimized.to_string().contains(expected),
                    "{ty}, {op}, {shift}"
                );
                let inputs: Vec<u64> = if ty == "i8" {
                    (0..256).collect()
                } else {
                    vec![0, 1, 127, 128, 65535, u64::MAX, 1 << 63, (1 << 63) - 1]
                };
                for input in inputs {
                    assert_eq!(
                        execute(&original.functions[0], &[input]),
                        execute(&optimized.functions[0], &[input]),
                        "{ty}, {op}, {shift}, {input}"
                    );
                }
                assert!(
                    !keel_opt::find_pass("instcombine")
                        .unwrap()
                        .run(&mut optimized.functions[0], &Default::default())
                );
            }
        }
    }
}

#[test]
fn identities_and_integer_width_roundtrips_preserve_every_i8_input() {
    for expression in [
        "iadd v0, v1",
        "imul v0, v2",
        "and v0, v3",
        "or v0, v1",
        "xor v0, v1",
        "isub v0, v1",
        "shl v0, v4",
    ] {
        let source = format!(
            "func @f(i8) -> i8 {{\nblock0(v0: i8):\n    v1 = iconst.i8 0\n    v2 = iconst.i8 1\n    v3 = iconst.i8 -1\n    v4 = iconst.i64 8\n    v5 = {expression}\n    return v5\n}}"
        );
        let (original, optimized) = optimize(&source);
        assert_eq!(optimized.functions[0].layout_insts().count(), 1);
        for input in 0..256 {
            assert_eq!(
                execute(&original.functions[0], &[input]),
                execute(&optimized.functions[0], &[input])
            );
        }
    }
    for ext in ["uext", "sext"] {
        let source = format!(
            "func @f(i8) -> i8 {{\nblock0(v0: i8):\n    v1 = {ext}.i64 v0\n    v2 = trunc.i8 v1\n    v3 = ineg v2\n    v4 = ineg v3\n    return v4\n}}"
        );
        let (original, optimized) = optimize(&source);
        assert_eq!(optimized.functions[0].layout_insts().count(), 1);
        for input in 0..256 {
            assert_eq!(
                execute(&original.functions[0], &[input]),
                execute(&optimized.functions[0], &[input])
            );
        }
    }
}

#[test]
fn variable_division_traps_and_strict_floating_point_are_not_erased() {
    let (_, optimized) = optimize(
        "func @f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = udiv v2, v0
    v4 = sdiv v1, v1
    v5 = iadd v3, v4
    return v5
}",
    );
    assert!(optimized.to_string().contains("udiv"));
    assert!(optimized.to_string().contains("sdiv"));
    let (_, optimized) = optimize(
        "func @f(f64) -> f64 {
block0(v0: f64):
    v1 = fconst.f64 0.0
    v2 = fadd v0, v1
    v3 = fmul v2, v1
    return v3
}",
    );
    assert!(optimized.to_string().contains("fadd"));
    assert!(optimized.to_string().contains("fmul"));
}

#[test]
fn combine_notifies_users_when_block_layout_is_not_definition_order() {
    let (_, optimized) = optimize(
        "func @f(i64) -> i64 {
block0(v0: i64):
    jump block2
block1:
    v3 = iadd v2, v1
    return v3
block2:
    v1 = iconst.i64 0
    v2 = iadd v0, v1
    jump block1
}",
    );
    assert!(!optimized.to_string().contains("iadd"));
}

#[test]
fn commuted_multiply_and_i128_identities_are_combined() {
    let (_, optimized) = optimize(
        "func @f(i64) -> i64 {
block0(v0: i64):
    v1 = iconst.i64 -9223372036854775808
    v2 = imul v1, v0
    return v2
}",
    );
    assert!(optimized.to_string().contains("shl"));
    let (_, optimized) = optimize(
        "func @f(i128) -> i128 {
block0(v0: i128):
    v1 = iconst.i128 -1
    v2 = and v0, v1
    v3 = iconst.i128 0
    v4 = iadd v2, v3
    return v4
}",
    );
    assert_eq!(optimized.functions[0].layout_insts().count(), 1);
}

#[test]
fn combining_survives_every_subset_of_existing_passes() {
    let original = keel_ir::parse(
        "func @f(i8) -> i8 {
block0(v0: i8):
    v1 = iconst.i8 8
    v2 = udiv v0, v1
    v3 = imul v1, v2
    v4 = urem v0, v1
    v5 = iadd v3, v4
    return v5
}",
    )
    .unwrap();
    for subset in 0..64 {
        let other = [
            "const-fold",
            "phi-simplify",
            "simplify-cfg",
            "gvn",
            "dce",
            "gcm",
        ];
        let mut names = vec!["instcombine"];
        names.extend(
            other
                .iter()
                .enumerate()
                .filter(|(i, _)| subset & (1 << i) != 0)
                .map(|(_, &name)| name),
        );
        let mut module = original.clone();
        keel_opt::run_passes(&mut module, &names).unwrap();
        keel_opt::run_passes(&mut module, &names).unwrap();
        for input in 0..256 {
            assert_eq!(
                execute(&module.functions[0], &[input]),
                execute(&original.functions[0], &[input])
            );
        }
    }
}

#[test]
fn sign_zero_i32_shift_masks_exhaust_bytes_counts_and_masks() {
    // Negative literals use the IR's modulo-width count, rather than C shifts.
    for count in (0..=32i64).chain([-1, -32, -33, i64::MIN, i64::MAX]) {
        let n = (count as u64 % 32) as u32;
        let possible = 255u64 >> n;
        for mask in 0..256u64 {
            let source = format!(
                "func @f(i8) -> i32 {{\nblock0(v0: i8):\n v1 = uext.i32 v0\n v2 = iconst.i64 {count}\n v3 = sshr v1, v2\n v4 = iconst.i32 {mask}\n v5 = and v3, v4\n return v5\n}}"
            );
            let (original, mut optimized) = optimize(&source);
            keel_ir::verify_module(&optimized).unwrap();
            if possible & !mask == 0 {
                assert!(
                    !optimized.to_string().contains(" = and "),
                    "{source}\n{optimized}"
                );
            } else if possible & mask != 0 {
                assert!(
                    optimized.to_string().contains(" = and "),
                    "{source}\n{optimized}"
                );
            }
            for byte in 0..256 {
                let reference = (byte >> n) & mask;
                assert_eq!(execute(&original.functions[0], &[byte]), reference);
                assert_eq!(
                    execute(&optimized.functions[0], &[byte]),
                    reference,
                    "{source} {byte}"
                );
            }
            assert!(
                !keel_opt::find_pass("instcombine")
                    .unwrap()
                    .run(&mut optimized.functions[0], &Default::default())
            );
        }
    }
}

#[test]
fn signed_unknown_and_sign_preserving_extensions_keep_the_mask() {
    for producer in ["v1 = iadd v0, v0", "v1 = sext.i32 v0"] {
        let ty = if producer.contains("sext") {
            "i8"
        } else {
            "i32"
        };
        let source = format!(
            "func @f({ty}) -> i32 {{\nblock0(v0: {ty}):\n {producer}\n v2 = iconst.i32 5\n v3 = sshr v1, v2\n v4 = iconst.i32 7\n v5 = and v3, v4\n return v5\n}}"
        );
        let (original, optimized) = optimize(&source);
        assert!(optimized.to_string().contains(" = and "));
        for x in (0..256).chain([0x80000000, 0x7fffffff, 0xffffffff]) {
            assert_eq!(
                execute(&original.functions[0], &[x]),
                execute(&optimized.functions[0], &[x])
            );
        }
    }
}

#[test]
fn load_fed_field_extraction_removes_only_the_covering_mask() {
    use keel_ir::{EntityRef, InstData, Value};
    for (count, mask) in [(5, 7), (4, 15)] {
        let source = format!(
            "decl @observe(ptr)\nfunc @f(ptr) -> i32 {{\nblock0(v0: ptr):\n call @observe(v0)\n v1 = load.i8 v0\n v2 = uext.i32 v1\n v3 = iconst.i32 {count}\n v4 = sshr v2, v3\n v5 = iconst.i32 {mask}\n v6 = and v4, v5\n store v1, v0\n call @observe(v0)\n return v6\n}}"
        );
        let mut module = keel_ir::parse(&source).unwrap();
        let f = &mut module.functions[0];
        let before: Vec<_> = f
            .layout_insts()
            .map(|(_, i)| (i, f.inst_data(i).clone()))
            .collect();
        keel_opt::find_pass("instcombine")
            .unwrap()
            .run(f, &Default::default());
        assert_eq!(f.resolve(Value::new(6)), Value::new(4));
        let after: Vec<_> = f
            .layout_insts()
            .map(|(_, i)| (i, f.inst_data(i).clone()))
            .collect();
        let expected: Vec<_> = before
            .into_iter()
            .filter(|(_, d)| {
                !matches!(
                    d,
                    InstData::Binary {
                        op: keel_ir::BinaryOp::And,
                        ..
                    }
                )
            })
            .collect();
        assert_eq!(after, expected);
        keel_ir::verify_module(&module).unwrap();
    }
}

#[test]
fn bounded_mask_and_or_sign_proof_covers_uri_byte_fields() {
    for mask in [7u64, 15] {
        let source = format!(
            "func @f(i32) -> i32 {{\nblock0(v0: i32):\n v1 = iconst.i32 6\n v2 = sshr v0, v1\n v3 = iconst.i32 63\n v4 = and v2, v3\n v5 = iconst.i32 128\n v6 = or v4, v5\n v7 = iconst.i32 4\n v8 = sshr v6, v7\n v9 = iconst.i32 {mask}\n v10 = and v8, v9\n return v10\n}}"
        );
        let (original, optimized) = optimize(&source);
        let f = &optimized.functions[0];
        use keel_ir::{EntityRef, Value};
        assert_eq!(
            f.resolve(Value::new(10)) == f.resolve(Value::new(8)),
            mask == 15
        );
        for x in (0..65536).chain([0x80000000, 0x7fffffff, 0xffffffff]) {
            let reference = ((((x as i32 >> 6) as u32 & 63) | 128) >> 4) as u64 & mask;
            assert_eq!(execute(&original.functions[0], &[x]), reference);
            assert_eq!(execute(f, &[x]), reference);
        }
        keel_ir::verify_module(&optimized).unwrap();
        assert!(
            !keel_opt::find_pass("instcombine")
                .unwrap()
                .run(&mut optimized.clone().functions[0], &Default::default())
        );
    }
}

#[test]
fn signed_shift_i32_mask_boundaries_match_independent_scalar_oracle() {
    let mut inputs: Vec<u64> = (0..256).collect();
    inputs.extend([0x7fffffff, 0x80000000, 0x80000001, 0xfffffffe, 0xffffffff]);
    let mut state = 0x92d6_3af1u32;
    for _ in 0..256 {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        inputs.push(u64::from(state));
    }
    for source_mask in [
        0x7fffffff_u32,
        0x40000000,
        0x55555555,
        0x00ff00ff,
        0x80000000,
        0xffffffff,
    ] {
        for count in [0i64, 1, 31, 32, 33, -1, -32, -33, i64::MIN, i64::MAX] {
            let n = (count as u64 % 32) as u32;
            let cover = if source_mask & 0x80000000 == 0 {
                source_mask >> n
            } else {
                u32::MAX
            };
            // Include a covering mask and masks missing potential result bits.
            for output_mask in [cover, cover & 0x55555555, 7] {
                for count_ty in ["i8", "i16", "i32", "i64"] {
                    let source = format!(
                        "func @f(i32) -> i32 {{\nblock0(v0: i32):\n v1 = iconst.i32 {}\n v2 = and v0, v1\n v3 = iconst.{count_ty} {count}\n v4 = sshr v2, v3\n v5 = iconst.i32 {}\n v6 = and v4, v5\n return v6\n}}",
                        source_mask as i32, output_mask as i32,
                    );
                    let (original, optimized) = optimize(&source);
                    keel_ir::verify_module(&optimized).unwrap();
                    // Removing a zero shift can make nested AND grouping
                    // profitable on a later visit: stale user counts are
                    // deliberately conservative. Check both visits and the
                    // change flag without assuming that DCE preserves a fixed
                    // point for single-use profitability rules.
                    let mut second = optimized.clone();
                    let changed = keel_opt::find_pass("instcombine")
                        .unwrap()
                        .run(&mut second.functions[0], &Default::default());
                    assert_eq!(changed, optimized.to_string() != second.to_string());
                    keel_ir::verify_module(&second).unwrap();
                    for &x in &inputs {
                        let expected =
                            (((x as u32 & source_mask) as i32 >> n) as u32 & output_mask) as u64;
                        assert_eq!(execute(&original.functions[0], &[x]), expected);
                        assert_eq!(
                            execute(&optimized.functions[0], &[x]),
                            expected,
                            "{source} input {x:#x}"
                        );
                        assert_eq!(execute(&second.functions[0], &[x]), expected);
                    }
                }
            }
        }
    }
}

#[test]
fn bounded_count_roundtrips_and_sign_boundary_negative_control() {
    for op in ["clz", "ctz", "popcnt"] {
        let source = format!(
            "func @f(i64) -> i64 {{
block0(v0: i64):
 v1 = {op} v0
 v2 = trunc.i32 v1
 v3 = sext.i64 v2
 return v3
}}"
        );
        let (before, after) = optimize(&source);
        assert!(!after.to_string().contains("sext"), "{after}");
        assert!(!after.to_string().contains("trunc"), "{after}");
        for x in [0, 1, 127, 128, 1 << 63, u64::MAX] {
            assert_eq!(
                execute(&before.functions[0], &[x]),
                execute(&after.functions[0], &[x])
            );
        }
    }
    // The i8 sign bit is set for 128. A sign-extension round trip cannot
    // become the original positive i64 value, even though zero-extension can.
    let source = "func @f(i64) -> i64 {
block0(v0: i64):
 v1 = iconst.i64 255
 v2 = and v0, v1
 v3 = trunc.i8 v2
 v4 = sext.i64 v3
 return v4
}";
    let (before, after) = optimize(source);
    for x in 0..256 {
        assert_eq!(
            execute(&before.functions[0], &[x]),
            execute(&after.functions[0], &[x]),
            "{x}"
        );
    }
    assert!(after.to_string().contains("sext"));
}

#[test]
fn defined_count_zero_guards_fold_without_general_if_conversion() {
    for op in ["clz", "ctz"] {
        for zero in [64, 63] {
            let source = format!(
                "func @f(i64) -> i64 {{
block0(v0: i64):
 brif v0, block1, block2
block1:
 v1 = {op} v0
 v2 = trunc.i32 v1
 v3 = sext.i64 v2
 jump block3(v3)
block2:
 v4 = iconst.i64 {zero}
 jump block3(v4)
block3(v5: i64):
 return v5
}}"
            );
            let before = keel_ir::parse(&source).unwrap();
            let mut after = before.clone();
            keel_opt::run_passes(
                &mut after,
                &["instcombine", "dce", "simplify-cfg", "phi-simplify", "dce"],
            )
            .unwrap();
            keel_ir::verify_module(&after).unwrap();
            assert_eq!(!after.to_string().contains("brif"), zero == 64, "{after}");
            for x in [0, 1, 2, 1 << 63, u64::MAX] {
                assert_eq!(
                    execute(&before.functions[0], &[x]),
                    execute(&after.functions[0], &[x]),
                    "{op}, {zero}, {x}"
                );
            }
        }
    }
}

#[test]
fn count_guard_fold_respects_polarity_source_and_arm_effects() {
    let source = "func @f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
 v2 = iconst.i64 0
 v3 = icmp.eq v0, v2
 brif v3, block2, block1
block1:
 v4 = ctz v0
 jump block3(v4)
block2:
 v5 = iconst.i64 64
 jump block3(v5)
block3(v6: i64):
 return v6
}";
    for (source, folded) in [
        (source.to_owned(), true),
        (source.replace("ctz v0", "ctz v1"), false),
        (
            source.replace("block1:\n v4", "block1:\n v7 = sdiv v1, v0\n v4"),
            false,
        ),
    ] {
        let before = keel_ir::parse(&source).unwrap();
        let mut after = before.clone();
        keel_opt::run_passes(&mut after, &["simplify-cfg", "dce"]).unwrap();
        keel_ir::verify_module(&after).unwrap();
        assert_eq!(!after.to_string().contains("brif"), folded, "{after}");
        for x in [0, 1, 2, u64::MAX] {
            assert_eq!(
                support::outcome(&before.functions[0], &[x, 17]),
                support::outcome(&after.functions[0], &[x, 17]),
                "x={x}"
            );
        }
    }
}

/// Equal pointers may still point into different objects.
#[test]
fn a_choice_between_two_equal_integers_is_one_of_them() {
    for (ty, cond, arms, kept) in [
        ("i64", "eq", "v1, v0", Some("v0")),
        ("i64", "eq", "v0, v1", Some("v1")),
        ("i64", "ne", "v0, v1", Some("v0")),
        ("i64", "ne", "v1, v0", Some("v1")),
        ("i64", "ult", "v0, v1", None),
        ("i64", "eq", "v0, v3", None),
        ("ptr", "eq", "v1, v0", None),
    ] {
        let source = format!(
            "func @f({ty}, {ty}, {ty}) -> {ty} {{
block0(v0: {ty}, v1: {ty}, v3: {ty}):
 v4 = icmp.{cond} v0, v1
 v5 = select v4, {arms}
 return v5
}}"
        );
        let before = keel_ir::parse(&source).unwrap();
        let mut after = before.clone();
        keel_opt::run_passes(&mut after, &["instcombine", "dce"]).unwrap();
        keel_ir::verify_module(&after).unwrap();
        let text = after.to_string();
        assert_eq!(text.contains("select"), kept.is_none(), "{after}");
        if kept.is_some() {
            for args in [[7, 7, 1], [7, 8, 1]] {
                assert_eq!(
                    execute(&before.functions[0], &args),
                    execute(&after.functions[0], &args),
                    "{cond} {arms}"
                );
            }
        }
    }
}

/// An 8-byte vector has no `iconst`, so a constant's bitcast to one stays.
#[test]
fn float_constant_to_vector_bitcast_is_not_folded() {
    for (ty, count) in [("i64", 0), ("i64x1", 1), ("i8x8", 1)] {
        let mut m = keel_ir::parse(&format!(
            "func @f() -> {ty} {{
block0:
 v0 = fconst.f64 1.5
 v1 = bitcast.{ty} v0
 return v1
}}"
        ))
        .unwrap();
        keel_opt::run_passes(&mut m, &["instcombine", "known-bits", "dce"]).unwrap();
        keel_ir::verify_module(&m).unwrap();
        assert_eq!(m.to_string().matches("bitcast").count(), count, "{m}");
    }
}

#[test]
fn a_pointer_selected_over_null_retains_its_address_only_for_its_own_test() {
    for (tested, fallback, folded) in [("v0", 0, true), ("v1", 0, false), ("v0", 7, false)] {
        let source = format!(
            "func @f(ptr,ptr) -> i64 {{
block0(v0: ptr,v1: ptr):
 v2 = iconst.i64 {fallback}
 v3 = inttoptr.ptr v2
 v4 = ptrtoint.i64 {tested}
 v5 = select v4, v0, v3
 v6 = ptrtoint.i64 v5
 return v6
}}"
        );
        let (before, after) = optimize(&source);
        keel_ir::verify_module(&after).unwrap();
        assert_eq!(!after.to_string().contains("select"), folded, "{after}");
        for args in [[0, 0], [1, 0], [0, 7], [u64::MAX, 1]] {
            assert_eq!(
                execute(&before.functions[0], &args),
                execute(&after.functions[0], &args),
                "{args:?} {after}"
            );
        }
    }
}

#[test]
fn the_high_word_of_a_wide_product_is_one_operation() {
    for (factor, shift, expected) in [
        ("uext.i128 v1", 64, true),
        ("uext.i128 v1", 67, true),
        ("iconst.i128 8198552921648689607", 64, true),
        ("iconst.i128 -3", 64, false),
        ("sext.i128 v1", 64, false),
        ("uext.i128 v1", 63, false),
    ] {
        let source = format!(
            "func @f(i64, i64) -> i64 {{
block0(v0: i64, v1: i64):
    v2 = uext.i128 v0
    v3 = {factor}
    v4 = imul v2, v3
    v5 = iconst.i128 {shift}
    v6 = ushr v4, v5
    v7 = trunc.i64 v6
    return v7
}}"
        );
        let (original, optimized) = optimize(&source);
        assert_eq!(
            optimized.to_string().contains("umulhi"),
            expected,
            "{factor}, {shift}"
        );
        for a in [0, 1, 3, u64::MAX, 1 << 63] {
            for b in [0, 1, 5, u64::MAX, (1 << 63) + 1] {
                assert_eq!(
                    execute(&original.functions[0], &[a, b]),
                    execute(&optimized.functions[0], &[a, b]),
                    "{factor}, {shift}, {a}, {b}"
                );
            }
        }
    }
}

#[test]
fn high_product_includes_carry_before_shifting_or_truncating() {
    for (addend, shift, ty, expected) in [
        ("uext.i128 v2", 64, "i32", true),
        ("iconst.i128 9223372036854775807", 65, "i8", true),
        ("uext.i128 v2", 127, "i64", true),
        ("sext.i128 v2", 64, "i32", false),
        ("iconst.i128 -1", 64, "i64", false),
        ("uext.i128 v2", 63, "i16", false),
    ] {
        let source = format!(
            "func @f(i64, i64, i64) -> {ty} {{
block0(v0: i64, v1: i64, v2: i64):
    v3 = uext.i128 v0
    v4 = uext.i128 v1
    v5 = imul v3, v4
    v6 = {addend}
    v7 = iadd v6, v5
    v8 = iconst.i64 {shift}
    v9 = ushr v7, v8
    v10 = trunc.{ty} v9
    return v10
}}"
        );
        let (before, after) = optimize(&source);
        keel_ir::verify_module(&after).unwrap();
        assert_eq!(after.to_string().contains("umulhi"), expected, "{after}");
        for args in [
            [u64::MAX, 1, 0],
            [u64::MAX, 1, 1],
            [u64::MAX, 2, 2],
            [u64::MAX, u64::MAX, u64::MAX],
            [1 << 63, 10, 1 << 63],
        ] {
            assert_eq!(
                execute(&before.functions[0], &args),
                execute(&after.functions[0], &args),
                "{args:?} {after}"
            );
        }
    }
}

#[test]
fn newly_inserted_non_comparison_instructions_update_user_counts() {
    // `NarrowAnd` inserts a new `and.i32` over `v0` and `v1` while `v0` also
    // feeds an `icmp.eq v0, 0`. User counts must include the inserted `and.i32`
    // so `v0` is never mistaken for a single-use zero-test operand.
    let source = "func @f(i32, i32) -> i64 {
block0(v0: i32, v1: i32):
    v2 = iconst.i32 3
    v3 = shl v0, v2
    v4 = uext.i64 v3
    v5 = uext.i64 v1
    v6 = and v4, v5
    v7 = iconst.i32 0
    v8 = icmp.eq v3, v7
    v9 = uext.i64 v8
    v10 = iadd v6, v9
    return v10
}";
    let (original, optimized) = optimize(source);
    for a in [0u64, 1, 7, 0x2000_0000, 0xffff_ffff] {
        for b in [0u64, 1, 8, 0xffff_ffff] {
            assert_eq!(
                execute(&original.functions[0], &[a, b]),
                execute(&optimized.functions[0], &[a, b]),
                "a={a:#x}, b={b:#x}\n{optimized}"
            );
        }
    }
}

#[test]
fn reinsert_tested_bit_into_low_field() {
    for (test, bit, fold) in [("eq", 42, true), ("ne", 42, false), ("eq", 41, false)] {
        let (before, after) = optimize(&format!(
            "func @f(i64, i64) -> i64 {{
block0(v0: i64, v1: i64):
 v2 = iconst.i64 {bit}
 v3 = ushr v0, v2
 v4 = iconst.i64 1
 v5 = and v3, v4
 v6 = icmp.{test} v5, v4
 v7 = iconst.i64 4398046511104
 v8 = iconst.i64 0
 v9 = select v6, v7, v8
 v10 = or v1, v9
 v11 = iconst.i64 4398046511103
 v12 = and v0, v11
 v13 = or v12, v10
 return v13
}}"
        ));
        assert_eq!(after.to_string().contains("8796093022207"), fold, "{after}");
        for value in [0, 1 << 41, 1 << 42, u64::MAX] {
            let args = [value, 17 << 43];
            assert_eq!(
                execute(&before.functions[0], &args),
                execute(&after.functions[0], &args)
            );
        }
    }
}
