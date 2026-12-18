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
fn body_cycles_are_unchanged() {
    let src = source()
        .replace("brif v6,block3,block4", "brif v6,block5,block4")
        .replace("block4:", "block5:\n brif v6,block5,block3\nblock4:");
    assert!(!rotates(&src));
}

/// Whether `loop-rotate` changes `src`. A change must verify and leave nothing
/// for a second run. No change must leave the text alone.
fn rotates(src: &str) -> bool {
    let mut m = keel_ir::parse(src).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let before = m.to_string();
    let pass = keel_opt::find_pass("loop-rotate").unwrap();
    let changed = pass.run(&mut m.functions[0], &Default::default());
    keel_ir::verify_module(&m).unwrap();
    if changed {
        assert!(!pass.run(&mut m.functions[0], &Default::default()), "{m}");
    } else {
        assert_eq!(before, m.to_string());
    }
    changed
}

/// Sums the even numbers below the argument. The odd ones go back to the
/// header from the test itself, so the header has two back edges.
const TWO_LATCHES: &str = "func @evens(i64) -> i64 {
block0(v0: i64):
 v1 = iconst.i64 0
 jump block1(v1,v1)
block1(v2: i64,v3: i64):
 v4 = icmp.ne v2,v0
 brif v4,block2,block3
block2:
 v5 = iconst.i64 1
 v6 = iadd v2,v5
 v7 = and v2,v5
 brif v7,block1(v6,v3),block4
block3:
 return v3
block4:
 v8 = iadd v3,v2
 jump block1(v6,v8)
}";

#[test]
fn several_latches_meet_in_one_block_that_takes_the_test() {
    let original = keel_ir::parse(TWO_LATCHES).unwrap();
    let mut m = original.clone();
    keel_opt::run_passes(&mut m, &["loop-rotate"]).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let f = &m.functions[0];
    assert_eq!(
        f.blocks().count(),
        original.functions[0].blocks().count() + 1
    );
    // The only jump left to the old header is the entry's.
    let text = m.to_string();
    assert_eq!(text.matches("jump block1(").count(), 1, "{text}");
    assert_eq!(text.matches("icmp.ne").count(), 2, "{text}");
    for n in 0..7 {
        let expected = (0..n).filter(|i| i % 2 == 0).sum::<u64>();
        assert_eq!(support::execute(f, &[n]), expected, "{n} {text}");
    }
    assert!(rotates(TWO_LATCHES));
}

#[test]
fn latches_that_carry_a_header_result_stay_apart() {
    // The body reads the header's sum. With one latch that loop rotates and
    // carries the sum; a merged latch would carry it through one more block.
    let carried = TWO_LATCHES
        .replace(
            " v4 = icmp.ne v2,v0",
            " v9 = iconst.i64 1\n v10 = iadd v2,v9\n v4 = icmp.ule v10,v0",
        )
        .replace(
            " v5 = iconst.i64 1\n v6 = iadd v2,v5\n",
            " v5 = iconst.i64 1\n",
        )
        .replace("v6", "v10");
    assert!(!rotates(&carried));
    let one_latch = carried.replace("brif v7,block1(v10,v3),block4", "jump block4");
    assert!(rotates(&one_latch), "{one_latch}");
    // The same holds for a header constant: the second latch of this loop
    // jumps back, but its body compares with the header's zero.
    let constant = source()
        .replace("brif v6,block3,block4", "brif v6,block3,block5")
        .replace("block4:", "block5:\n jump block1(v2)\nblock4:");
    assert!(!rotates(&constant));
}

/// A scan with `tests` exits, each in its own block, then the latch: the first
/// number below the first argument that is one of 10, 11 and so on, or the
/// argument itself. `header` is the loop test and `step` computes `v5`, the
/// next number.
fn scan(tests: usize, header: &str, step: &str, extra: &str) -> String {
    let mut src = format!(
        "decl @observe(i64)
func @scan(i64) -> i64 {{
block0(v0: i64):
 v1 = iconst.i64 0
 jump block1(v1)
block1(v2: i64):
{header}
 brif v4,block10,block2
block2:
 return v2
"
    );
    for test in 0..tests {
        let (block, k, c) = (10 + test, 100 + 2 * test, 101 + 2 * test);
        let extra = if test == 0 { extra } else { "" };
        src += &format!(
            "block{block}:\n{extra} v{k} = iconst.i64 {}\n v{c} = icmp.eq v2,v{k}\n brif v{c},block2,block{}\n",
            10 + test,
            block + 1
        );
    }
    src + &format!("block{}:\n{step}\n jump block1(v5)\n}}", 10 + tests)
}

const SCAN_HEADER: &str = " v4 = icmp.ult v2,v0";
const SCAN_STEP: &str = " v3 = iconst.i64 1\n v5 = iadd v2,v3";

#[test]
fn a_scan_with_many_exits_rotates_up_to_sixteen_body_blocks() {
    // Eleven exits and the latch are the twelve blocks of a whitespace scan.
    for (tests, expected) in [(4, true), (11, true), (15, true), (16, false)] {
        let src = scan(tests, SCAN_HEADER, SCAN_STEP, "");
        assert_eq!(rotates(&src), expected, "{tests}");
        let mut m = keel_ir::parse(&src).unwrap();
        keel_opt::run_passes(&mut m, &["loop-rotate"]).unwrap();
        let f = &m.functions[0];
        let jumps = m.to_string().matches("jump block1(").count();
        assert_eq!(jumps, 2 - usize::from(expected), "{tests}");
        for n in [0, 1, 9, 10, 11, 12, 30] {
            assert_eq!(support::execute(f, &[n]), n.min(10), "{tests} {n}");
        }
    }
    // A call on every path through the body keeps the loop as it is,
    // whatever its size.
    let call = scan(11, SCAN_HEADER, SCAN_STEP, " call @observe(v2)\n");
    assert!(!rotates(&call));
}

/// The index of the first whitespace character of `text` as `@scan` of the
/// module finds it.
fn first_space(m: &keel_ir::Module, text: &[u8]) -> u64 {
    use keel_ir_interp::{Interpreter, Outcome, Val};
    let mut interpreter = Interpreter::new(m);
    // One byte past the end, so that a truncated sequence still reads memory.
    let mut bytes = text.to_vec();
    bytes.push(0);
    let base = interpreter.memory_mut().alloc_bytes(&bytes, 1);
    let args = [
        Val::Ptr(base),
        Val::int(keel_ir::Type::I64, text.len() as i128),
    ];
    match interpreter.call("scan", &args) {
        Outcome::Return(values) => values[0].as_u128().unwrap() as u64,
        other => panic!("@scan ended with {other:?}"),
    }
}

const WHITESPACE_SCAN: &str = include_str!("fixtures/loop-rotate-whitespace-scan.keel");

/// Runs `loop-rotate` on `@scan` of the whitespace scan, changed by `edit`,
/// and returns the module if the pass changed it. Either way the scan must
/// still find the same index.
fn rotated_scan(edit: impl Fn(&str) -> String) -> Option<keel_ir::Module> {
    let original = keel_ir::parse(&edit(WHITESPACE_SCAN)).unwrap();
    keel_ir::verify_module(&original).unwrap();
    let mut m = original.clone();
    let pass = keel_opt::find_pass("loop-rotate").unwrap();
    let scan = m.functions.iter().position(|f| f.name == "scan").unwrap();
    let changed = pass.run(&mut m.functions[scan], &Default::default());
    keel_ir::verify_module(&m).unwrap();
    assert!(
        !pass.run(&mut m.functions[scan], &Default::default()),
        "{m}"
    );
    for text in [
        "",
        "word",
        "two words",
        "\tstart",
        "caf\u{e9} au lait",
        "\u{e9}\u{e9}\u{a0}x",
        "a\u{85}",
        "\u{e9}",
    ] {
        assert_eq!(
            first_space(&m, text.as_bytes()),
            first_space(&original, text.as_bytes()),
            "{text:?} {m}"
        );
    }
    changed.then_some(m)
}

#[test]
fn a_byte_scan_rotates_just_the_edge_that_keeps_the_slice() {
    let src = "func @scan(ptr, i64) -> i64 {
block0(v0: ptr, v1: i64):
 v2 = iconst.i64 0
 jump guard(v2, v0, v1, v2)
guard(v3: i64, v4: ptr, v5: i64, v6: i64):
 v7 = icmp.ult v3, v5
 brif v7, body, exit
body:
 v8 = ptradd v4, v3
 v9 = load.i8 v8
 v10 = iconst.i8 32
 v11 = icmp.ne v9, v10
 v12 = iconst.i64 1
 v13 = iadd v3, v12
 brif v11, guard(v13, v4, v5, v6), restart
restart:
 v14 = ptradd v8, v12
 v15 = isub v5, v3
 v16 = isub v15, v12
 v17 = call @count(v6)
 jump guard(v2, v14, v16, v17)
exit:
 return v6
}
func @count(i64) -> i64 noinline {
block0(v0: i64):
 v1 = iconst.i64 1
 v2 = iadd v0, v1
 return v2
}";
    let mut m = keel_ir::parse(src).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let pass = keel_opt::find_pass("loop-rotate").unwrap();
    assert!(pass.run(&mut m.functions[0], &Default::default()));
    keel_ir::verify_module(&m).unwrap();
    assert!(!pass.run(&mut m.functions[0], &Default::default()), "{m}");
    // The scan and restart now compute the address independently.
    assert_eq!(m.to_string().matches("ptradd").count(), 3, "{m}");
    for text in ["", "abc", " ", " a", "a ", "a  bc  d", "雪  x "] {
        assert_eq!(
            first_space(&m, text.as_bytes()),
            text.matches(' ').count() as u64,
            "{text}: {m}"
        );
    }

    // A second use of the increment prevents sinking it into the latch.
    let shared = src.replace("call @count(v6)", "call @count(v13)");
    assert!(!rotates(&shared));
}

#[test]
fn a_scan_that_calls_on_a_rare_path_rotates_around_a_new_latch() {
    let m = rotated_scan(str::to_owned).expect("the scan rotates");
    assert_eq!(first_space(&m, b"two words"), 3);
    assert_eq!(first_space(&m, "caf\u{e9} au lait".as_bytes()), 5);
    assert_eq!(first_space(&m, "\u{e9}\u{e9}\u{a0}x".as_bytes()), 4);
    let text = m.to_string();
    // Both conditional back edges now reach the block that holds the copied
    // test, and only the entry still jumps to the old header.
    assert_eq!(text.matches("block1(").count(), 2, "{text}");
    assert_eq!(text.matches("jump block1(").count(), 1, "{text}");
    assert_eq!(text.matches("icmp.ugt").count(), 2, "{text}");
    assert_eq!(text.matches("call @wide").count(), 1, "{text}");
    // The next index is computed there too, after the exits that read the
    // index, so it can take the register of the index.
    let latch = text.rsplit_once("icmp.ugt").unwrap().0;
    let sum = latch.rsplit_once("iadd").unwrap().1;
    assert_eq!(sum.matches('\n').count(), 1, "{text}");
    assert_eq!(text.matches("iadd").count(), 1, "{text}");
    // The call alone does not decide: without it the latches still meet.
    let quiet = |src: &str| {
        src.replace(
            "v9, v10 = call @wide(v0, v1, v3)",
            "v9 = iconst.i32 200\n    v10 = iconst.i64 2",
        )
    };
    assert!(rotated_scan(quiet).is_some());
}

#[test]
fn a_call_on_every_path_of_an_iteration_prevents_rotation() {
    // The ASCII arm calls too.
    let both_arms = |src: &str| {
        src.replace(
            "    v11 = uext.i32 v6\n    v12 = iconst.i64 1",
            "    v11, v12 = call @wide(v0, v1, v3)",
        )
    };
    assert!(rotated_scan(both_arms).is_none());
    // The call follows the join, so every character passes it.
    let after_join = |src: &str| {
        src.replace(
            "    v15 = iadd v14, v3",
            "    v28, v29 = call @wide(v0, v1, v3)\n    v15 = iadd v14, v3",
        )
    };
    assert!(rotated_scan(after_join).is_none());
    // A call that only the second back edge passes leaves the first path
    // free of calls.
    let one_latch = |src: &str| {
        src.replace(
            "    v20 = iconst.i32 160",
            "    v28, v29 = call @wide(v0, v1, v3)\n    v20 = iconst.i32 160",
        )
    };
    assert!(rotated_scan(one_latch).is_some());
}

#[test]
fn back_edges_around_a_call_meet_only_when_they_pass_the_same_values() {
    // The ASCII path ends in a jump that passes its own sum, so a new latch
    // would need a parameter for the index.
    let own_sum = |src: &str| {
        src.replace(
            "    brif v27, block10, block1(v15)\nblock10:",
            "    brif v27, block10, block12\nblock12:\n    v28 = iconst.i64 1\n    \
             v29 = iadd v3, v28\n    jump block1(v29)\nblock10:",
        )
    };
    assert!(rotated_scan(own_sum).is_none());
    // Without the call the index and both sums can use registers that the
    // loop does not save, and the latch replaces the jump.
    let quiet = |src: &str| {
        own_sum(src).replace(
            "v9, v10 = call @wide(v0, v1, v3)",
            "v9 = iconst.i32 200\n    v10 = iconst.i64 2",
        )
    };
    assert!(rotated_scan(quiet).is_some());
}

#[test]
fn conditional_back_edges_meet_only_when_that_ends_a_move() {
    let quiet = |src: &str| {
        src.replace(
            "v9, v10 = call @wide(v0, v1, v3)",
            "v9 = iconst.i32 200\n    v10 = iconst.i64 2",
        )
    };
    // The shared exit no longer reads the index, so the next index can take
    // its register and each back edge stays one conditional branch. A new
    // latch would add the copied test without removing a jump.
    let dead_index =
        |src: &str| quiet(src).replace("block10:\n    return v3", "block10:\n    return v1");
    assert!(rotated_scan(dead_index).is_none());
    // The same holds with the call in place.
    let dead_index_call =
        |src: &str| src.replace("block10:\n    return v3", "block10:\n    return v1");
    assert!(rotated_scan(dead_index_call).is_none());
    // One conditional back edge whose exit reads the index is enough.
    let one_back_edge = |src: &str| {
        quiet(src).replace(
            "    brif v21, block10, block1(v15)",
            "    brif v21, block10, block11",
        )
    };
    assert!(rotated_scan(one_back_edge).is_some());
    // A second use of the next index keeps it in its place before the
    // exits, where the index is still live, so the move would remain.
    let second_use = |src: &str| {
        quiet(src).replace(
            "    v20 = iconst.i32 160",
            "    v28 = ptradd v0, v15\n    v29 = load.i8 v28\n    v20 = iconst.i32 160",
        )
    };
    assert!(rotated_scan(second_use).is_none());
    // Two back edges of the sum below are conditional. The exit returns the
    // sum of the iterations before, and only the second back edge passes a
    // new one, so no one sum can move to a latch.
    let conditional = TWO_LATCHES.replace(
        " jump block1(v6,v8)",
        " v9 = icmp.ult v8,v0\n brif v9,block1(v6,v8),block3",
    );
    assert!(!rotates(&conditional));
}

#[test]
fn a_sum_from_before_the_loop_stays_out_of_the_new_latch() {
    // Every back edge passes `v10`, a sum that the entry computes and passes
    // too. The latch takes the next number, a sum of the body, and no other.
    let src = TWO_LATCHES
        .replace(
            " jump block1(v1,v1)",
            " v9 = iconst.i64 5\n v10 = iadd v0,v9\n jump block1(v1,v10)",
        )
        .replace("block1(v6,v3)", "block1(v6,v10)")
        .replace("block1(v6,v8)", "block1(v6,v10)");
    assert!(rotates(&src));
    let mut m = keel_ir::parse(&src).unwrap();
    keel_opt::run_passes(&mut m, &["loop-rotate"]).unwrap();
    let text = m.to_string();
    let entry = text.split_once("block1(").unwrap().0;
    assert!(entry.contains("iadd v0,"), "{text}");
    for n in 0..7 {
        assert_eq!(support::execute(&m.functions[0], &[n]), n + 5, "{n} {text}");
    }
}

#[test]
fn only_a_small_loop_carries_a_header_result() {
    // The header adds before it compares, and the latch passes that sum on.
    let header = " v3 = iconst.i64 1\n v5 = iadd v2,v3\n v4 = icmp.ule v5,v0";
    for (tests, expected) in [(3, true), (4, false), (11, false)] {
        let src = scan(tests, header, "", "");
        assert_eq!(rotates(&src), expected, "{tests} {src}");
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
fn a_header_with_three_external_predecessors_is_not_rotated() {
    // The entry reaches the header itself and through `extra` more blocks.
    let entries = |extra: usize| {
        let mut entry = String::from(" v9 = iconst.i64 8\n v10 = icmp.ult v1,v9\n");
        for block in (5..).take(extra) {
            entry += &format!(" brif v10,block1(v1),block{block}\nblock{block}:\n");
        }
        source().replace(" jump block1(v1)", &format!("{entry} jump block1(v9)"))
    };
    assert!(rotates(&entries(1)));
    assert!(!rotates(&entries(2)));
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
