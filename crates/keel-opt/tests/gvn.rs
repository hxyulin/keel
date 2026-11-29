mod support;
use support::execute;

#[test]
fn x86_size_keeps_foldable_small_literals_separate() {
    use keel_ir::{InstData, Type};

    let source = r#"
func @f(i8) -> i64 {
block0(v0: i8):
    v1 = iconst.i32 127
    v2 = iconst.i32 127
    v3 = iconst.i32 -128
    v4 = iconst.i32 128
    v5 = iconst.i64 127
    brif v0, block1, block2
block1:
    v6 = iconst.i32 -128
    v7 = iconst.i32 128
    v8 = iconst.i64 127
    return v8
block2:
    return v5
}
"#;
    for (target, small_count) in [
        (keel_opt::VectorTarget::Portable, 1),
        (keel_opt::VectorTarget::Aarch64Neon, 1),
        (keel_opt::VectorTarget::X86Sse2, 2),
    ] {
        let mut module = keel_ir::parse(source).unwrap();
        keel_opt::run_passes_for_target(&mut module, &["gvn-size"], target).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let f = &module.functions[0];
        let count = |ty, imm| {
            f.layout_insts()
                .filter(|&(_, i)| f.inst_data(i) == &InstData::Iconst { ty, imm })
                .count()
        };
        assert_eq!(count(Type::I32, 127), small_count);
        assert_eq!(count(Type::I32, -128), small_count);
        assert_eq!(count(Type::I32, 128), 1);
        assert_eq!(count(Type::I64, 127), 1);
    }
}

#[test]
fn x86_size_numbers_expressions_with_separate_literal_operands() {
    let mut module = keel_ir::parse(
        r#"
func @f(i32, i8) -> i32 {
block0(v0: i32, v1: i8):
    v2 = iconst.i32 1
    v3 = isub v0, v2
    brif v1, block1, block2
block1:
    v4 = iconst.i32 1
    v5 = isub v0, v4
    v6 = isub v5, v4
    return v6
block2:
    return v3
}
"#,
    )
    .unwrap();
    keel_opt::run_passes_for_target(&mut module, &["gvn-size"], keel_opt::VectorTarget::X86Sse2)
        .unwrap();
    keel_ir::verify_module(&module).unwrap();
    let f = &module.functions[0];
    let ir = f.to_string();
    assert_eq!(ir.matches("iconst.i32 1").count(), 2, "{ir}");
    assert_eq!(ir.matches("isub").count(), 2, "{ir}");
    assert_eq!(execute(f, &[13, 0]), 12);
    assert_eq!(execute(f, &[13, 1]), 11);
}

#[test]
fn native_size_keeps_foldable_addresses_local_across_blocks() {
    use keel_ir::{BinaryOp, InstData};

    let source = r#"
func @f(ptr, i8, i64) -> i64 {
block0(v0: ptr, v1: i8, v16: i64):
    v2 = iconst.i64 16
    v3 = ptradd v0, v2
    v4 = iconst.i64 4294967297
    v17 = ptradd v0, v16
    brif v1, block1, block2
block1:
    v5 = iconst.i64 16
    v6 = ptradd v0, v5
    v7 = iconst.i64 16
    v8 = ptradd v0, v7
    v9 = load.i64 v6
    v10 = load.i64 v8
    v11 = iadd v9, v10
    v12 = iconst.i64 4294967297
    v13 = iadd v11, v12
    v18 = ptradd v0, v16
    v19 = load.i64 v18
    v20 = iadd v13, v19
    return v20
block2:
    v14 = load.i64 v3
    v15 = iadd v14, v4
    v21 = load.i64 v17
    v22 = iadd v15, v21
    return v22
}
"#;
    for target in [
        keel_opt::VectorTarget::Portable,
        keel_opt::VectorTarget::Aarch64Neon,
        keel_opt::VectorTarget::X86Sse2,
    ] {
        let mut module = keel_ir::parse(source).unwrap();
        keel_opt::run_passes_for_target(&mut module, &["gvn-size"], target).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let f = &module.functions[0];
        let data = || f.layout_insts().map(|(_, i)| f.inst_data(i));
        let expected = if target == keel_opt::VectorTarget::Portable {
            2
        } else {
            4
        };
        assert_eq!(
            data()
                .filter(|i| matches!(i, InstData::Iconst { imm: 16, .. }))
                .count(),
            1
        );
        assert_eq!(
            data()
                .filter(|i| matches!(
                    i,
                    InstData::Binary {
                        op: BinaryOp::Ptradd,
                        ..
                    }
                ))
                .count(),
            expected
        );
        assert_eq!(
            data()
                .filter(|i| matches!(
                    i,
                    InstData::Iconst {
                        imm: 4294967297,
                        ..
                    }
                ))
                .count(),
            1
        );
    }
}

#[test]
fn native_size_keeps_arm_value_numbering_for_wide_dispatches() {
    use std::fmt::Write as _;

    let cases = (1..=64)
        .map(|n| format!("{}: block{n}", n - 1))
        .collect::<Vec<_>>()
        .join(", ");
    let mut source = format!(
        "func @dispatch(ptr, i32) -> ptr {{
block0(v0:ptr, v1:i32):
    v2 = iconst.i64 16
    v3 = ptradd v0, v2
    switch v1, block65, [{cases}]\n"
    );
    for n in 1..=64 {
        let literal = 2 * n + 2;
        let address = literal + 1;
        writeln!(
            source,
            "block{n}:\n    v{literal} = iconst.i64 16\n    v{address} = ptradd v0, v{literal}\n    return v{address}",
        )
        .unwrap();
    }
    source.push_str("block65:\n    return v3\n}\n");
    for (target, addresses) in [
        (keel_opt::VectorTarget::Aarch64Neon, 1),
        (keel_opt::VectorTarget::X86Sse2, 65),
    ] {
        let mut module = keel_ir::parse(&source).unwrap();
        keel_opt::run_passes_for_target(&mut module, &["gvn-size"], target).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let f = &module.functions[0];
        assert_eq!(
            f.layout_insts()
                .filter(|&(_, inst)| matches!(
                    f.inst_data(inst),
                    keel_ir::InstData::Binary {
                        op: keel_ir::BinaryOp::Ptradd,
                        ..
                    }
                ))
                .count(),
            addresses
        );
    }
}

fn icmps(module: &keel_ir::Module) -> usize {
    module.functions[0]
        .layout_insts()
        .filter(|(_, i)| {
            matches!(
                module.functions[0].inst_data(*i),
                keel_ir::InstData::Icmp { .. }
            )
        })
        .count()
}

#[test]
fn reversed_predicates_merge_at_every_integer_width() {
    let predicates = [
        ("eq", "eq"),
        ("ne", "ne"),
        ("slt", "sgt"),
        ("sle", "sge"),
        ("sgt", "slt"),
        ("sge", "sle"),
        ("ult", "ugt"),
        ("ule", "uge"),
        ("ugt", "ult"),
        ("uge", "ule"),
    ];
    for ty in ["i8", "i16", "i32", "i64", "i128"] {
        for (a, b) in predicates {
            let source = format!(
                "func @f({ty}, {ty}) -> i8 {{
block0(v0: {ty}, v1: {ty}):
    v2 = icmp.{a} v0, v1
    v3 = icmp.{b} v1, v0
    v4 = iadd v2, v3
    return v4
}}"
            );
            let original = keel_ir::parse(&source).unwrap();
            keel_ir::verify_module(&original).unwrap();
            let mut module = original.clone();
            keel_opt::run_passes(&mut module, &["gvn"]).unwrap();
            assert_eq!(icmps(&module), 1, "{ty}, {a}, {b}");
            assert!(
                !keel_opt::find_pass("gvn")
                    .unwrap()
                    .run(&mut module.functions[0], &Default::default())
            );
            if ty == "i128" {
                continue;
            }
            for x in [
                0,
                1,
                127,
                128,
                255,
                32767,
                32768,
                65535,
                2147483647,
                2147483648,
                u64::MAX,
                1 << 63,
            ] {
                for y in [
                    0,
                    1,
                    127,
                    128,
                    255,
                    32767,
                    32768,
                    65535,
                    2147483647,
                    2147483648,
                    u64::MAX,
                    1 << 63,
                ] {
                    assert_eq!(
                        execute(&module.functions[0], &[x, y]),
                        execute(&original.functions[0], &[x, y]),
                        "{ty}, {a}, {b}, {x}, {y}"
                    );
                }
            }
        }
    }
}

#[test]
fn signed_and_unsigned_predicates_are_distinct() {
    let source = "func @f(i8, i8) -> i8 {
block0(v0: i8, v1: i8):
    v2 = icmp.slt v0, v1
    v3 = icmp.ugt v1, v0
    v4 = xor v2, v3
    return v4
}";
    let mut module = keel_ir::parse(source).unwrap();
    keel_opt::run_passes(&mut module, &["gvn"]).unwrap();
    assert_eq!(icmps(&module), 2);
    assert_eq!(execute(&module.functions[0], &[255, 1]), 1);
}

#[test]
fn sibling_branches_do_not_share_a_nondominating_comparison() {
    let source = "func @f(i64, i64, i8) -> i8 {
block0(v0: i64, v1: i64, v2: i8):
    brif v2, block1, block2
block1:
    v3 = icmp.slt v0, v1
    return v3
block2:
    v4 = icmp.sgt v1, v0
    return v4
}";
    let original = keel_ir::parse(source).unwrap();
    let mut module = original.clone();
    keel_opt::run_passes(&mut module, &["gvn"]).unwrap();
    assert_eq!(icmps(&module), 2);
    for condition in [0, 1] {
        assert_eq!(
            execute(&module.functions[0], &[u64::MAX, 1, condition]),
            execute(&original.functions[0], &[u64::MAX, 1, condition])
        );
    }
}

#[test]
fn comparison_equivalence_survives_the_pass_matrix() {
    let source = "func @f(i64, i64) -> i8 {
block0(v0: i64, v1: i64):
    v2 = icmp.ule v0, v1
    v3 = icmp.uge v1, v0
    v4 = iadd v2, v3
    return v4
}";
    let original = keel_ir::parse(source).unwrap();
    for subset in 0..32 {
        let other = ["const-fold", "phi-simplify", "simplify-cfg", "dce", "gcm"];
        let mut names = vec!["gvn"];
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
        for x in [0, 1, 17, u64::MAX] {
            for y in [0, 1, 19, u64::MAX] {
                assert_eq!(
                    execute(&module.functions[0], &[x, y]),
                    execute(&original.functions[0], &[x, y])
                );
            }
        }
    }
}

fn branch_count(module: &keel_ir::Module) -> usize {
    module.functions[0]
        .layout_insts()
        .filter(|(_, inst)| {
            matches!(
                module.functions[0].inst_data(*inst),
                keel_ir::InstData::Brif { .. }
            )
        })
        .count()
}

fn apply_branches(source: &str) -> (keel_ir::Module, keel_ir::Module) {
    let original = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&original).unwrap();
    let mut optimized = original.clone();
    keel_opt::run_passes(&mut optimized, &["gvn"]).unwrap();
    keel_ir::verify_module(&optimized).unwrap();
    (original, optimized)
}

#[test]
fn repeated_conditions_choose_both_edges_without_canonicalizing_integer_values() {
    let (original, optimized) = apply_branches(
        "func @f(i8) -> i8 {
block0(v0: i8):
 brif v0, block1, block2
block1:
 brif v0, block3(v0), block4(v0)
block2:
 brif v0, block4(v0), block3(v0)
block3(v1: i8):
 return v1
block4(v2: i8):
 v3 = iconst.i8 17
 return v3
}",
    );
    assert_eq!(branch_count(&optimized), 1, "{optimized}");
    for value in 0..256 {
        assert_eq!(execute(&optimized.functions[0], &[value]), value);
        assert_eq!(
            execute(&optimized.functions[0], &[value]),
            execute(&original.functions[0], &[value])
        );
    }
}

#[test]
fn repeated_conditions_follow_comparisons_aliased_by_value_numbering() {
    let (original, optimized) = apply_branches(
        "func @f(i64) -> i64 {
block0(v0: i64):
 v1 = iconst.i64 0
 v2 = icmp.ne v0, v1
 brif v2, block1, block2
block1:
 v3 = icmp.ne v1, v0
 brif v3, block3(v0), block2
block2:
 return v1
block3(v4: i64):
 return v4
}",
    );
    assert_eq!(icmps(&optimized), 1);
    assert_eq!(branch_count(&optimized), 1, "{optimized}");
    for value in [0, 1, 2, 255, 1 << 63, u64::MAX] {
        assert_eq!(
            execute(&optimized.functions[0], &[value]),
            execute(&original.functions[0], &[value])
        );
    }
}

#[test]
fn joins_and_parallel_edges_do_not_establish_branch_truth() {
    for source in [
        "func @f(i8) -> i8 {
block0(v0: i8):
 v1 = iconst.i8 17
 v2 = iconst.i8 29
 brif v0, block1(v1), block1(v2)
block1(v3: i8):
 brif v0, block2(v3), block3(v3)
block2(v4: i8):
 return v4
block3(v5: i8):
 return v5
}",
        "func @f(i8) -> i8 {
block0(v0: i8):
 brif v0, block1, block2
block1:
 v1 = iconst.i8 17
 jump block3(v1)
block2:
 v2 = iconst.i8 29
 jump block3(v2)
block3(v3: i8):
 brif v0, block4(v3), block5(v0)
block4(v4: i8):
 return v4
block5(v5: i8):
 return v5
}",
    ] {
        let (original, optimized) = apply_branches(source);
        assert_eq!(branch_count(&optimized), 2, "{optimized}");
        for value in [0, 1, 2, 255] {
            assert_eq!(
                execute(&optimized.functions[0], &[value]),
                execute(&original.functions[0], &[value]),
                "value={value}\n{optimized}"
            );
        }
    }
}

#[test]
fn conditional_facts_stay_out_of_siblings_and_loop_headers() {
    let (original, optimized) = apply_branches(
        "func @f(i8, i8) -> i8 {
block0(v0: i8, v1: i8):
 brif v0, block1, block2
block1:
 brif v1, block3, block4
block3:
 brif v1, block5, block4
block2:
 brif v1, block5, block4
block4:
 v2 = iconst.i8 17
 return v2
block5:
 return v1
}",
    );
    assert_eq!(branch_count(&optimized), 3, "{optimized}");
    for x in [0, 1, 2, 255] {
        for y in [0, 1, 2, 255] {
            assert_eq!(
                execute(&optimized.functions[0], &[x, y]),
                execute(&original.functions[0], &[x, y])
            );
        }
    }

    let (original, optimized) = apply_branches(
        "func @f(i8) -> i8 {
block0(v0: i8):
 jump block1(v0)
block1(v1: i8):
 brif v1, block2, block3
block2:
 brif v1, block4, block3
block4:
 v2 = iconst.i8 1
 v3 = isub v1, v2
 jump block1(v3)
block3:
 return v1
}",
    );
    // The loop body's repeated check folds. Its fact must not fold the
    // header's next-iteration test after the loop-carried value changes.
    assert_eq!(branch_count(&optimized), 1, "{optimized}");
    for value in [0, 1, 2, 17, 255] {
        assert_eq!(
            execute(&optimized.functions[0], &[value]),
            execute(&original.functions[0], &[value])
        );
    }
}

#[test]
fn overflow_flag_aliases_remain_correct_with_code_motion_after_branch_folding() {
    let original = keel_ir::parse(include_str!("golden/overflow.keel")).unwrap();
    let mut optimized = original.clone();
    keel_opt::run_passes(&mut optimized, &["gvn", "gcm", "dce"]).unwrap();
    assert_eq!(branch_count(&optimized), 1, "{optimized}");
    for x in [0, 1, 1 << 63, u64::MAX] {
        for y in [0, 1, 1 << 63, u64::MAX] {
            assert_eq!(
                execute(&optimized.functions[0], &[x, y]),
                execute(&original.functions[0], &[x, y]),
                "x={x}, y={y}\n{optimized}"
            );
        }
    }
}
