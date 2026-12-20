use crate::support;

#[test]
fn absorption_and_cancellation_preserve_all_i8_pairs_and_wide_edges() {
    for ty in ["i8", "i16", "i32", "i64", "i128"] {
        for (outer, inner, expected) in [
            ("and", "or", "return v0"),
            ("or", "and", "return v0"),
            ("xor", "xor", "return v1"),
            ("and", "and", "and"),
            ("or", "or", "or"),
        ] {
            for swapped in [false, true] {
                let (a, b) = if swapped { ("v1", "v0") } else { ("v0", "v1") };
                let source = format!(
                    "func @f({ty}, {ty}) -> {ty} {{\nblock0(v0: {ty}, v1: {ty}):\n v2 = {inner} {a}, {b}\n v3 = {outer} v2, v0\n return v3\n}}"
                );
                let original = keel_ir::parse(&source).unwrap();
                let mut module = original.clone();
                keel_opt::run_passes(&mut module, &["instcombine", "dce"]).unwrap();
                assert!(module.to_string().contains(expected), "{module}");
                assert!(module.functions[0].layout_insts().count() <= 2, "{module}");
                assert!(
                    !keel_opt::find_pass("instcombine")
                        .unwrap()
                        .run(&mut module.functions[0], &Default::default())
                );
                if ty == "i128" {
                    continue;
                }
                let inputs: Vec<u64> = if ty == "i8" {
                    (0..256).collect()
                } else {
                    vec![0, 1, 127, 128, u64::MAX, 1 << 63, (1 << 63) - 1]
                };
                for &x in &inputs {
                    for &y in &inputs {
                        assert_eq!(
                            support::execute(&original.functions[0], &[x, y]),
                            support::execute(&module.functions[0], &[x, y]),
                            "{source} {x} {y}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn complements_fold_at_every_width_without_erasing_effects() {
    for ty in ["i8", "i16", "i32", "i64", "i128"] {
        for op in ["and", "or", "xor"] {
            let source = format!(
                "func @f({ty}) -> {ty} {{\nblock0(v0: {ty}):\n v1 = bnot v0\n v2 = {op} v1, v0\n return v2\n}}"
            );
            let original = keel_ir::parse(&source).unwrap();
            let mut module = original.clone();
            keel_opt::run_passes(&mut module, &["instcombine", "dce"]).unwrap();
            assert!(
                module
                    .to_string()
                    .contains(if op == "and" { " 0" } else { " -1" }),
                "{module}"
            );
            if ty != "i128" {
                for x in (0..256).chain([u64::MAX, 1 << 63]) {
                    assert_eq!(
                        support::execute(&original.functions[0], &[x]),
                        support::execute(&module.functions[0], &[x])
                    );
                }
            }
        }
    }
    let mut module = keel_ir::parse("func @f(ptr, i64) -> i64 {\nblock0(v0: ptr, v1: i64):\n v2 = load.i64 v0\n v3 = or v2, v1\n v4 = and v2, v3\n return v4\n}").unwrap();
    keel_opt::run_passes(&mut module, &["instcombine", "dce"]).unwrap();
    assert!(module.to_string().contains("load.i64"));
    assert!(!module.to_string().contains(" = and"));
}

#[test]
fn unrelated_operands_are_not_absorbed_and_local_rewrites_expose_cancellation() {
    let source = "func @f(i8, i8, i8) -> i8 {
block0(v0: i8, v1: i8, v2: i8):
 v3 = or v1, v2
 v4 = and v0, v3
 return v4
}";
    let mut module = keel_ir::parse(source).unwrap();
    keel_opt::run_passes(&mut module, &["instcombine", "dce"]).unwrap();
    assert!(module.to_string().contains(" = and"));
    let source = "func @f(i8, i8, i8) -> i8 {
block0(v0: i8, v1: i8, v2: i8):
 v3 = and v0, v1
 v4 = or v0, v3
 v5 = xor v4, v2
 v6 = xor v0, v5
 return v6
}";
    let mut module = keel_ir::parse(source).unwrap();
    keel_opt::run_passes(&mut module, &["instcombine", "dce"]).unwrap();
    assert!(module.to_string().contains("return v2"), "{module}");
}

/// Both modules agree on every pair of `inputs`, or on every `i8` pair.
fn agree(source: &str, all: bool, removed: &str) {
    let original = keel_ir::parse(source).unwrap();
    let mut module = original.clone();
    keel_opt::run_passes(&mut module, &["instcombine", "dce"]).unwrap();
    keel_ir::verify_module(&module).unwrap();
    assert!(!module.to_string().contains(removed), "{source}{module}");
    let inputs: Vec<u64> = if all {
        (0..256).collect()
    } else {
        vec![0, 1, 2, 5, 63, 127, 128, 255, 1 << 31, u64::MAX, 1 << 63]
    };
    for &x in &inputs {
        for &y in &inputs {
            assert_eq!(
                support::execute(&original.functions[0], &[x, y]),
                support::execute(&module.functions[0], &[x, y]),
                "{source} {x} {y}"
            );
        }
    }
}

#[test]
fn a_choice_that_one_arm_always_equals_needs_no_select() {
    for ty in ["i8", "i16", "i32", "i64"] {
        for op in [
            "iadd", "or", "xor", "isub", "shl", "ushr", "sshr", "rotl", "rotr",
        ] {
            // A shift by its full width is undefined, so mask the count.
            let shift = matches!(op, "shl" | "ushr" | "sshr" | "rotl" | "rotr");
            let x = if shift {
                "v4 = iconst.TY 7\n v5 = and v0, v4"
            } else {
                "v4 = iconst.TY 0\n v5 = or v0, v4"
            };
            for (cond, arms) in [("ne", "v7, REST"), ("eq", "REST, v7")] {
                // The other arm is the same value, or an equal constant.
                for (other, rest) in [("v1", "v1"), ("v2", "v3")] {
                    let source = format!(
                        "func @f(TY, TY) -> TY {{\nblock0(v0: TY, v1: TY):\n v2 = iconst.TY 5\n v3 = iconst.TY 5\n {x}\n v6 = iconst.TY 0\n v7 = {op} {other}, v5\n v8 = icmp.{cond} v5, v6\n v9 = select v8, {arms}\n return v9\n}}"
                    )
                    .replace("REST", rest)
                    .replace("TY", ty);
                    agree(&source, ty == "i8", "select");
                }
            }
        }
    }
    // Another constant in the other arm, and a subtraction from the tested value.
    for (op, args, rest) in [
        ("iadd", "v5, v2", "6"),
        ("isub", "v5, v2", "5"),
        ("and", "v5, v2", "5"),
    ] {
        let source = format!(
            "func @f(i8, i8) -> i8 {{\nblock0(v5: i8, v1: i8):\n v2 = iconst.i8 5\n v3 = iconst.i8 {rest}\n v7 = {op} {args}\n v9 = select v5, v7, v3\n return v9\n}}"
        );
        let mut module = keel_ir::parse(&source).unwrap();
        keel_opt::run_passes(&mut module, &["instcombine", "dce"]).unwrap();
        assert!(module.to_string().contains("select"), "{module}");
    }
}

#[test]
fn two_masked_parts_of_one_value_are_one_mask() {
    for (ty, m, n, and) in [
        ("i8", 0x0f, 0x3c, true),
        ("i8", 0x0f, -16, false),
        ("i64", 0xff, 0xff00, true),
        ("i64", -256, 0xff, false),
        ("i128", -256, 0xff, false),
    ] {
        let source = format!(
            "func @f({ty}, {ty}) -> {ty} {{\nblock0(v0: {ty}, v1: {ty}):\n v2 = iconst.{ty} {m}\n v3 = iconst.{ty} {n}\n v4 = and v0, v2\n v5 = and v0, v3\n v6 = or v4, v5\n return v6\n}}"
        );
        agree(&source, ty == "i8", "or");
        let mut module = keel_ir::parse(&source).unwrap();
        keel_opt::run_passes(&mut module, &["instcombine", "dce"]).unwrap();
        assert_eq!(module.to_string().contains("and"), and, "{module}");
        // Parts of two values stay apart.
        let source = source.replace("v5 = and v0", "v5 = and v1");
        let mut module = keel_ir::parse(&source).unwrap();
        keel_opt::run_passes(&mut module, &["instcombine", "dce"]).unwrap();
        assert!(module.to_string().contains("or"), "{module}");
    }
}

#[test]
fn a_remainder_is_below_its_divisor() {
    for ty in ["i8", "i64"] {
        for (test, decided) in [
            ("icmp.ult v4, v3", true),
            ("icmp.uge v4, v3", true),
            ("icmp.ugt v3, v4", true),
            ("icmp.ule v3, v4", true),
            ("icmp.ule v4, v3", false),
            ("icmp.eq v4, v3", false),
            ("icmp.slt v4, v3", false),
            ("icmp.ult v4, v0", false),
        ] {
            let source = format!(
                "func @f({ty}, {ty}) -> i8 {{\nblock0(v0: {ty}, v1: {ty}):\n v2 = iconst.{ty} 1\n v3 = or v1, v2\n v4 = urem v0, v3\n v5 = {test}\n return v5\n}}"
            );
            agree(&source, ty == "i8", if decided { "icmp" } else { "absent" });
            let mut module = keel_ir::parse(&source).unwrap();
            keel_opt::run_passes(&mut module, &["instcombine", "dce"]).unwrap();
            assert_eq!(!module.to_string().contains("icmp"), decided, "{module}");
        }
    }
    for (divisor, bound, decided) in [(3, 3, true), (3, 100, true), (3, 2, false), (100, -1, true)]
    {
        let source = format!(
            "func @f(i8, i8) -> i8 {{\nblock0(v0: i8, v1: i8):\n v2 = iconst.i8 {divisor}\n v3 = iconst.i8 {bound}\n v4 = urem v0, v2\n v5 = icmp.ult v4, v3\n return v5\n}}"
        );
        agree(&source, true, if decided { "icmp" } else { "absent" });
    }
}

#[test]
fn nested_selects_use_the_arm_determined_by_the_outer_test() {
    for (outer, condition, expected) in [
        ("v0", "v0", 1),
        ("v0", "v1", 3),
        ("v8", "v9", 1),
        ("v8", "v10", 3),
        ("v8", "v11", 3),
    ] {
        let source = format!(
            "func @f(i8, i8, i64, i64) -> i64 {{
block0(v0: i8, v1: i8, v2: i64, v3: i64):
 v8 = icmp.eq v0, v1
 v9 = icmp.ne v0, v1
 v10 = icmp.ult v0, v1
 v12 = iconst.i8 7
 v11 = icmp.ne v0, v12
 v4 = iconst.i64 13
 v5 = select {condition}, v2, v4
 v13 = iconst.i64 17
 v6 = select {condition}, v13, v3
 v7 = select {outer}, v5, v6
 return v7
}}"
        );
        let before = keel_ir::parse(&source).unwrap();
        let mut after = before.clone();
        keel_opt::run_passes(&mut after, &["instcombine", "dce"]).unwrap();
        keel_ir::verify_module(&after).unwrap();
        assert_eq!(
            after.to_string().matches("select ").count(),
            expected,
            "{after}"
        );
        for a in [0, 1, 2, 7] {
            for b in [0, 255] {
                let args = [a, b, 7, 11];
                assert_eq!(
                    support::execute(&before.functions[0], &args),
                    support::execute(&after.functions[0], &args)
                );
            }
        }
    }
}
