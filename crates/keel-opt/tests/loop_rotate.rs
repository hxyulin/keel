mod support;
fn source() -> &'static str {
    "func @scan(ptr,i64) -> i64 {
block0(v0: ptr,v1: i64):
 jump block1(v1)
block1(v2: i64):
 v3 = iconst.i64 0
 v4 = icmp.ne v2,v3
 brif v4,block2,block4
block2:
 v5 = load.i64 v0
 v6 = icmp.ne v5,v3
 brif v6,block3,block4
block3:
 v7 = iconst.i64 1
 v8 = isub v2,v7
 store v8,v0
 jump block1(v8)
block4:
 return v2
}"
}
#[test]
fn guarded_single_exit_rotation_verifies_and_is_idempotent() {
    let mut m = keel_ir::parse(source()).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let pass = keel_opt::find_pass("loop-rotate").unwrap();
    assert!(pass.run(&mut m.functions[0], &Default::default()));
    keel_ir::verify_module(&m).unwrap();
    let text = m.to_string();
    keel_ir::verify_module(&keel_ir::parse(&text).unwrap()).unwrap();
    assert!(!pass.run(&mut m.functions[0], &Default::default()));
    assert_eq!(text, m.to_string());
    assert!(keel_opt::DEFAULT_PIPELINE.contains(&"loop-rotate"));
}
#[test]
fn a_loop_that_tests_for_its_exit_first_is_rotated_too() {
    let inverted = source()
        .replace("icmp.ne v2,v3", "icmp.eq v2,v3")
        .replace("brif v4,block2,block4", "brif v4,block4,block2");
    let original = keel_ir::parse(&inverted).unwrap();
    let mut m = original.clone();
    keel_opt::run_passes(&mut m, &["loop-rotate"]).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let f = &m.functions[0];
    let tests = |f: &keel_ir::Function| {
        f.layout_insts()
            .filter(|(_, i)| matches!(f.inst_data(*i), keel_ir::InstData::Brif { .. }))
            .count()
    };
    assert_eq!(tests(f), tests(&original.functions[0]) + 1, "{m}");
    assert_eq!(support::execute(f, &[0, 0]), 0);
}

#[test]
fn balanced_keeps_a_repeatedly_stored_field_in_a_register() {
    let src = "func @mix(ptr,i64) -> i64 {
entry(v0:ptr,v1:i64):
 v2 = load.i64 v0
 jump header(v1)
header(v3:i64):
 v4 = iconst.i64 0
 v5 = icmp.ne v3,v4
 brif v5,body,exit
body:
 v6 = load.i64 v0
 v7 = xor v6,v3
 v8 = iconst.i64 31
 v9 = imul v7,v8
 store v9,v0
 v10 = iconst.i64 1
 v11 = isub v3,v10
 jump header(v11)
exit:
 return v2
}";
    let mut m = keel_ir::parse(src).unwrap();
    keel_opt::optimize_with_tier(&mut m, keel_opt::OptimizationTier::Balanced).unwrap();
    keel_ir::verify_module(&m).unwrap();
    // Only the read before the loop remains, and one block is the whole loop.
    let text = m.to_string();
    assert_eq!(text.matches("load.i64").count(), 1, "{text}");
    assert_eq!(text.matches("store").count(), 1, "{text}");
    assert_eq!(m.functions[0].blocks().count(), 3, "{text}");
}

#[test]
fn rejects_calls_and_header_loads() {
    for src in [
        source().replace(" v3 = iconst.i64 0", " v3 = load.i64 v0"),
        format!(
            "decl @effect()\n{}",
            source().replace(" v5 =", " call @effect()\n v5 =")
        ),
    ] {
        let mut m = keel_ir::parse(&src).unwrap();
        keel_ir::verify_module(&m).unwrap();
        let before = m.to_string();
        assert!(
            !keel_opt::find_pass("loop-rotate")
                .unwrap()
                .run(&mut m.functions[0], &Default::default())
        );
        assert_eq!(before, m.to_string());
    }
    let mut m = keel_ir::parse(source()).unwrap();
    m.functions[0].debug_scopes.push(None);
    // Empty lexical scopes do not describe observable debugger state.
    assert!(
        keel_opt::find_pass("loop-rotate")
            .unwrap()
            .run(&mut m.functions[0], &Default::default())
    );
}
#[test]
fn calls_and_locations_outside_the_loop_do_not_block_rotation() {
    let outside = [
        format!(
            "decl @effect()\n{}",
            source()
                .replace(" jump block1(v1)", " call @effect()\n jump block1(v1)")
                .replace(" return v2", " call @effect()\n return v2")
        ),
        format!(
            "file f0 = \"t.c\"\n{}",
            source().replace(" return v2", " return v2 !f0:2:1")
        ),
    ];
    for src in &outside {
        let mut m = keel_ir::parse(src).unwrap();
        assert!(
            keel_opt::find_pass("loop-rotate")
                .unwrap()
                .run(&mut m.functions[0], &Default::default()),
            "{src}"
        );
        keel_ir::verify_module(&m).unwrap();
    }
    // A location inside the loop still keeps it as it is.
    let src = format!(
        "file f0 = \"t.c\"\n{}",
        source().replace(" v8 = isub v2,v7", " v8 = isub v2,v7 !f0:1:1")
    );
    let mut m = keel_ir::parse(&src).unwrap();
    let before = m.to_string();
    assert!(
        !keel_opt::find_pass("loop-rotate")
            .unwrap()
            .run(&mut m.functions[0], &Default::default())
    );
    assert_eq!(before, m.to_string());
}

#[test]
fn early_return_receives_current_header_values() {
    let src = source()
        .replace("brif v6,block3,block4", "brif v6,block3,block5")
        .replace("block4:", "block5:\n return v2\nblock4:");
    let mut m = keel_ir::parse(&src).unwrap();
    assert!(
        keel_opt::find_pass("loop-rotate")
            .unwrap()
            .run(&mut m.functions[0], &Default::default())
    );
    keel_ir::verify_module(&m).unwrap();
    assert!(
        !keel_opt::find_pass("loop-rotate")
            .unwrap()
            .run(&mut m.functions[0], &Default::default())
    );
}

#[test]
fn unreachable_use_of_the_header_prevents_rotation() {
    let src = source().replace("return v2\n}", "return v2\nblock5:\n return v2\n}");
    let mut m = keel_ir::parse(&src).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let before = m.to_string();
    let pass = keel_opt::find_pass("loop-rotate").unwrap();
    assert!(!pass.run(&mut m.functions[0], &Default::default()));
    assert_eq!(before, m.to_string());
}

#[test]
fn arithmetic_header_and_shared_tail_keep_existing_edge_arguments() {
    // block4 also has an entry edge: its parameter must keep transporting the
    // original value on that edge and the current iteration on loop exits.
    let src = "func @prefix(ptr,ptr,i64) -> i64 {
block0(v0: ptr,v1: ptr,v2: i64):
 v3 = iconst.i64 0
 v4 = iconst.i64 8
 v5 = icmp.uge v2,v4
 brif v5,block6,block4(v3)
block6:
 jump block1(v3)
block1(v6: i64):
 v7 = isub v2,v6
 v8 = icmp.uge v7,v4
 brif v8,block2,block4(v6)
block2:
 v9 = ptradd v0,v6
 v10 = ptradd v1,v6
 v11 = load.i64 v9
 v12 = load.i64 v10
 v13 = xor v11,v12
 brif v13,block5,block3
block3:
 v14 = iadd v6,v4
 jump block1(v14)
block4(v15: i64):
 return v15
block5:
 return v6
}";
    let mut m = keel_ir::parse(src).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let pass = keel_opt::find_pass("loop-rotate").unwrap();
    assert!(pass.run(&mut m.functions[0], &Default::default()));
    keel_ir::verify_module(&m).unwrap();
    assert!(!pass.run(&mut m.functions[0], &Default::default()));
    let out = m.to_string();
    assert_eq!(out.matches("load.i64").count(), 2, "{out}");
}

#[test]
fn multiple_latches_and_body_cycles_are_unchanged() {
    let cases = [
        source()
            .replace("brif v6,block3,block4", "brif v6,block3,block5")
            .replace("block4:", "block5:\n jump block1(v2)\nblock4:"),
        source()
            .replace("brif v6,block3,block4", "brif v6,block5,block4")
            .replace("block4:", "block5:\n brif v6,block5,block3\nblock4:"),
    ];
    for src in cases {
        let mut m = keel_ir::parse(&src).unwrap();
        keel_ir::verify_module(&m).unwrap();
        let before = m.to_string();
        assert!(
            !keel_opt::find_pass("loop-rotate")
                .unwrap()
                .run(&mut m.functions[0], &Default::default()),
            "{src}"
        );
        assert_eq!(before, m.to_string());
    }
}

#[test]
fn two_entries_and_a_downstream_join_receive_current_header_values() {
    let src = "func @scan(i64,i64) -> i64 {
entry(v0:i64,v1:i64):
 v2 = iconst.i64 0
 v3 = iconst.i64 1
 v4 = iconst.i64 2
 v5 = icmp.ne v0,v2
 brif v5,header(v0),start
start:
 jump header(v1)
header(v6:i64):
 v7 = icmp.ne v6,v2
 brif v7,body,tail
body:
 v8 = icmp.eq v6,v4
 brif v8,done,latch
latch:
 v9 = isub v6,v3
 jump header(v9)
tail:
 jump done
done:
 return v6
}";
    let before = keel_ir::parse(src).unwrap();
    let mut after = before.clone();
    let pass = keel_opt::find_pass("loop-rotate").unwrap();
    assert!(pass.run(&mut after.functions[0], &Default::default()));
    keel_ir::verify_module(&after).unwrap();
    for (args, expected) in [([0, 0], 0), ([0, 1], 0), ([0, 5], 2), ([4, 0], 2)] {
        assert_eq!(support::execute(&before.functions[0], &args), expected);
        assert_eq!(support::execute(&after.functions[0], &args), expected);
    }
}

#[test]
fn last_of_eight_header_candidates_reaches_the_exit_after_rotation() {
    let src = "func @last(i64,i64,i64,i64) -> i8 {
entry(v0:i64,v1:i64,v2:i64,v3:i64):
 jump header(v0,v1,v2,v3)
header(v4:i64,v5:i64,v6:i64,v7:i64):
 v8 = iadd v4,v5
 v9 = iadd v6,v7
 v10 = iadd v8,v9
 v11 = icmp.ne v10,v4
 brif v11,body,exit
body:
 jump latch
latch:
 jump header(v5,v6,v7,v4)
exit:
 return v11
}
";
    let before = keel_ir::parse(src).unwrap();
    keel_ir::verify_module(&before).unwrap();
    let mut after = before.clone();
    assert!(
        keel_opt::find_pass("loop-rotate")
            .unwrap()
            .run(&mut after.functions[0], &Default::default())
    );
    keel_ir::verify_module(&after).unwrap();
    for args in [
        [0, 0, 0, 0],
        [1, 0, 0, 0],
        [0, 1, 0, 0],
        [0, 0, 1, 0],
        [0, 0, 0, 1],
    ] {
        assert_eq!(support::execute(&before.functions[0], &args), 0);
        assert_eq!(support::execute(&after.functions[0], &args), 0);
    }
}

#[test]
fn x86_wide_rows_keep_the_signed_exit_and_reject_wrapping_offsets() {
    let src = "func @mix(ptr) -> i32 {
block0(v0: ptr):
 v1 = iconst.i32 8
 jump block1(v1)
block1(v2: i32):
 v3 = iconst.i32 2048
 v4 = icmp.slt v2, v3
 brif v4, block2, block3
block2:
 v5 = sext.i64 v2
 v6 = iconst.i64 5
 v7 = shl v5, v6
 v8 = ptradd v0, v7
 v9 = load.i8x32 v8
 v10 = iconst.i32 8
 v11 = isub v2, v10
 v12 = sext.i64 v11
 v13 = shl v12, v6
 v14 = ptradd v0, v13
 v15 = load.i8x32 v14
 v16 = viadd v9, v15
 store v16, v8
 v17 = iconst.i32 1
 v18 = iadd v2, v17
 jump block1(v18)
block3:
 return v2
}";
    let run = |ir: &str, passes: &[&str]| {
        let mut m = keel_ir::parse(ir).unwrap();
        keel_ir::verify_module(&m).unwrap();
        keel_opt::run_passes_for_target(&mut m, passes, keel_opt::VectorTarget::X86Sse2).unwrap();
        keel_ir::verify_module(&m).unwrap();
        m.to_string()
    };
    let balanced = run(src, &["loop-rotate-reuse"]);
    assert!(!balanced.contains("sext"), "{balanced}");
    assert_eq!(balanced.matches("load.i8x32").count(), 2, "{balanced}");
    let rotate = |ir: &str| run(ir, &["loop-rotate", "dce"]);
    let rows = rotate(src);
    assert!(
        rows.contains("iconst.i64 -256") && !rows.contains("sext"),
        "{rows}"
    );
    assert!(
        rows.contains("icmp.slt") && rows.matches("load.i8x32").count() == 4,
        "{rows}"
    );
    assert!(
        rows.contains("iconst.i64 -224") && rows.contains("iconst.i64 64"),
        "{rows}"
    );
    // With distance one, the next iteration reads the row just stored.
    let dependent = rotate(&src.replace("v10 = iconst.i32 8", "v10 = iconst.i32 1"));
    let (first, second) = dependent.split_once("store ").unwrap();
    assert_eq!(first.matches("load.i8x32").count(), 2, "{dependent}");
    assert_eq!(second.matches("load.i8x32").count(), 2, "{dependent}");
    let limit = rotate(&src.replace("v10 = iconst.i32 8", "v10 = iconst.i32 67108864"));
    assert!(limit.contains("iconst.i64 -2147483648"), "{limit}");
    for scalar_step in [
        src.replace("2048", "2047"),
        src.replace("-> i32 {", "-> i32 optimize(\"no-unroll-loops\") {"),
        src.replace("store v16", "store volatile v16"),
    ] {
        let ir = rotate(&scalar_step);
        assert_eq!(ir.matches("load.i8x32").count(), 2, "{ir}");
        assert!(ir.contains("iconst.i64 -256"), "{ir}");
    }
    for variant in [
        src.replacen("iconst.i32 8", "iconst.i32 -2147483648", 1),
        src.replace("icmp.slt", "icmp.ult"),
        src.replace("isub v2, v10", "isub v10, v2"),
        src.replace("ptradd v0, v13", "ptradd v8, v13"),
    ] {
        let ir = rotate(&variant);
        assert!(
            ir.contains("sext") && !ir.contains("iconst.i64 -256"),
            "{ir}"
        );
    }
}
