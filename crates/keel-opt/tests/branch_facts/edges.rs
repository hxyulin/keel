//! Edges that skip a join whose branch they already decide.
use keel_ir::{InstData, Module, ValueDef};
use keel_ir_interp::{Interpreter, Outcome, Val};

/// Runs `thread-edges` on `@f` and checks its results for every pair of
/// arguments from -2 to 5. Returns how many conditional branches and
/// switches are left.
fn branches(body: &str) -> (usize, Module) {
    let before = keel_ir::parse(&format!(
        "decl @effect(i64) nounwind\nfunc @f(i64, i64) -> i64 {{\nblock0(v0: i64, v1: i64):\n{body}\n}}"
    ))
    .unwrap();
    keel_ir::verify_module(&before).unwrap();
    let mut after = before.clone();
    keel_opt::run_passes(&mut after, &["thread-edges"]).unwrap();
    keel_ir::verify_module(&after).unwrap();
    if !body.contains("@effect") {
        for a in -2i64..6 {
            for b in -2i64..6 {
                let run = |m: &Module| {
                    let args = [Val::I64(a as u64), Val::I64(b as u64)];
                    let outcome = Interpreter::new(m).with_step_limit(10_000).call("f", &args);
                    assert!(matches!(outcome, Outcome::Return(_)), "{outcome:?}");
                    outcome
                };
                assert_eq!(run(&after), run(&before), "{a}, {b}: {after}");
            }
        }
    }
    let f = &after.functions[0];
    let left = f
        .layout_insts()
        .filter(|&(_, i)| {
            matches!(
                f.inst_data(i),
                InstData::Brif { .. } | InstData::Switch { .. }
            )
        })
        .count();
    (left, after)
}

/// Two arms that meet in a join, which then runs `test` and branches. Code
/// after both of its successors reads the join's parameter.
fn diamond(first: &str, second: &str, test: &str) -> String {
    format!(
        " v2 = iconst.i64 0
 v3 = iconst.i64 1
 v4 = iconst.i64 10
 v5 = icmp.slt v0, v1
 brif v5, block1, block2
block1:
 v6 = imul v0, v4
 jump block3(v6, {first})
block2:
 v7 = isub v0, v1
 jump block3(v7, {second})
block3(v8: i64, v9: i64):
{test}
block4:
 v21 = ixor v8, v4
 jump block6(v21)
block5:
 v22 = iadd v8, v3
 jump block6(v22)
block6(v23: i64):
 v24 = imul v23, v4
 v25 = iadd v24, v8
 return v25"
    )
    .replace("ixor", "xor")
}

#[test]
fn a_tied_register_barrier_does_not_prevent_threading_an_unrelated_join() {
    for pass in ["thread-edges", "thread-boolean-edges"] {
        for (template, expected) in [("/*%x[0]*/", 1), ("/*%x[0]*/ nop /*x*/", 2)] {
            let mut module = keel_ir::parse(&format!(
                r#"func @f(i64, i64) -> i64 {{
block0(v0: i64, v1: i64):
 v2 = asm "{template}", "=&r,0,~{{memory}},~{{cc}}"(v0) -> i64
 brif v2, block1, block2
block1:
 v3 = iconst.i64 1
 jump block3(v3)
block2:
 v4 = iconst.i64 0
 jump block3(v4)
block3(v5: i64):
 brif v5, block4, block5
block4:
 return v2
block5:
 return v1
}}"#
            ))
            .unwrap();
            keel_ir::verify_module(&module).unwrap();
            keel_opt::run_passes_for_target(
                &mut module,
                &[pass],
                keel_opt::VectorTarget::Aarch64Neon,
            )
            .unwrap();
            keel_ir::verify_module(&module).unwrap();
            let ir = module.to_string();
            assert_eq!(ir.matches("brif ").count(), expected, "{pass}: {ir}");
            assert_eq!(ir.matches("asm ").count(), 1, "{pass}: {ir}");
        }
    }
}

#[test]
fn a_constant_or_an_earlier_condition_picks_the_successor() {
    for (first, second, test) in [
        ("v3", "v2", " brif v9, block4, block5"),
        (
            "v3",
            "v2",
            " v10 = icmp.ne v9, v3\n brif v10, block4, block5",
        ),
        (
            "v3",
            "v2",
            " v10 = iadd v9, v3\n v11 = icmp.eq v10, v3\n brif v11, block4, block5",
        ),
        // The condition that chose the arm, and one that it implies.
        ("v0", "v0", " brif v5, block4, block5"),
        (
            "v0",
            "v0",
            " v10 = icmp.sge v0, v1\n brif v10, block4, block5",
        ),
        ("v3", "v2", " switch v9, block5, [1: block4]"),
        ("v4", "v2", " switch v9, block4, [0: block5, 1: block4]"),
    ] {
        let (left, after) = branches(&diamond(first, second, test));
        assert_eq!(left, 1, "{test}: {after}");
    }
    // `v0 < v1` says nothing about equality the other way round.
    let (left, _) = branches(&diamond(
        "v0",
        "v0",
        " v10 = icmp.ne v0, v1\n brif v10, block4, block5",
    ));
    assert_eq!(left, 2);
}

#[test]
fn an_edge_that_decides_nothing_keeps_the_join() {
    let (left, after) = branches(&diamond("v3", "v1", " brif v9, block4, block5"));
    assert_eq!(left, 2, "{after}");
    let (left, after) = branches(&diamond("v0", "v1", " brif v9, block4, block5"));
    assert_eq!(left, 2, "{after}");
    assert!(after.to_string().contains("imul v0"));
}

#[test]
fn a_copy_repeats_only_a_few_ordinary_instructions() {
    let branch = " brif v9, block4, block5";
    let copied = |body: &str| branches(&diamond("v3", "v2", &format!("{body}{branch}"))).0;
    let sums = |n: usize| {
        (0..n)
            .map(|i| {
                format!(
                    " v{} = iadd v8, v{}\n",
                    30 + i,
                    if i == 0 { 8 } else { 29 + i }
                )
            })
            .collect::<String>()
    };
    assert_eq!(copied(&sums(4)), 1);
    assert_eq!(copied(&sums(5)), 2);
    assert_eq!(copied(" call @effect(v8)\n"), 2);
    assert_eq!(copied(" fence seq_cst\n"), 2);
    let memory = |flags: &str| {
        let body = diamond(
            "v3",
            "v2",
            &format!(
                " v30 = inttoptr.ptr v8\n v31 = load.i64 {flags}v30\n store {flags}v31, v30\n call @effect(v31)\n{branch}"
            ),
        );
        body.replace(" call @effect(v31)\n", "")
            .replace("block4:\n", "block4:\n call @effect(v31)\n")
    };
    assert_eq!(branches(&memory("")).0, 1);
    assert_eq!(branches(&memory("volatile ")).0, 2);
}

#[test]
fn loops_keep_one_way_in_and_their_latch() {
    // The entry decides the first test of the loop.
    let header = " v2 = iconst.i64 0
 v3 = iconst.i64 1
 v4 = iconst.i64 4
 jump block1(v2, v0)
block1(v5: i64, v6: i64):
 v7 = icmp.ult v5, v4
 brif v7, block2, block3
block2:
 v8 = iadd v5, v3
 v9 = imul v6, v4
 jump block1(v8, v9)
block3:
 return v6";
    let (left, after) = branches(header);
    assert_eq!(
        (left, after.functions[0].blocks().count()),
        (1, 4),
        "{after}"
    );

    // One arm of the body decides that the loop goes on.
    let latch = " v2 = iconst.i64 0
 v3 = iconst.i64 1
 v4 = iconst.i64 7
 v5 = and v0, v4
 jump block1(v5, v1)
block1(v6: i64, v7: i64):
 v8 = and v6, v3
 brif v8, block2, block3
block2:
 v9 = iadd v7, v6
 jump block4(v3, v9)
block3:
 v10 = isub v7, v6
 jump block4(v6, v10)
block4(v11: i64, v12: i64):
 v13 = isub v6, v3
 brif v11, block1(v13, v12), block5
block5:
 return v12";
    let (left, after) = branches(latch);
    assert_eq!(left, 2, "{after}");
}

/// A copy for the edge that skips the loop would put the count in two places,
/// and the loop would pay to move it. The loop's own exit may skip the join.
#[test]
fn a_rare_edge_stays_in_the_join_behind_a_loop() {
    for (from_entry, from_loop, stays) in [("v2", "v7", true), ("v7", "v2", false)] {
        let body = format!(
            " v2 = iconst.i64 0
 v3 = iconst.i64 1
 v7 = iadd v1, v3
 v4 = icmp.sgt v0, v2
 brif v4, block1(v2), block2(v2, {from_entry})
block1(v5: i64):
 v6 = iadd v5, v3
 v8 = icmp.slt v6, v0
 brif v8, block1(v6), block2(v6, {from_loop})
block2(v9: i64, v10: i64):
 brif v10, block3, block4
block3:
 v11 = imul v9, v7
 return v11
block4:
 return v9"
        );
        let (_, after) = branches(&body);
        let f = &after.functions[0];
        let exit = f
            .layout_insts()
            .find_map(|(block, i)| match f.inst_data(i) {
                InstData::Brif { dests, .. } if dests[0].block == block => Some(dests[1].block),
                _ => None,
            })
            .expect("the loop");
        let end = *f.block_insts(exit).last().unwrap();
        let joins = matches!(f.inst_data(end), InstData::Brif { .. });
        assert_eq!(joins, stays, "{after}");
    }
}

#[test]
fn later_joins_see_the_values_that_earlier_ones_merged() {
    // Every join passes on a flag and a value, and reads an older one.
    let (left, after) = branches(
        " v2 = iconst.i64 0
 v3 = iconst.i64 1
 v4 = icmp.slt v0, v1
 brif v4, block1, block2
block1:
 v5 = iadd v0, v3
 jump block3(v3, v5)
block2:
 v6 = iadd v1, v3
 jump block3(v2, v6)
block3(v7: i64, v8: i64):
 brif v7, block4, block5
block4:
 v9 = imul v8, v8
 jump block6(v2, v9)
block5:
 v10 = isub v8, v0
 jump block6(v3, v10)
block6(v11: i64, v12: i64):
 v13 = iadd v12, v8
 brif v11, block7, block8
block7:
 v14 = xor v13, v8
 jump block9(v14)
block8:
 v15 = iadd v13, v7
 jump block9(v15)
block9(v16: i64):
 v17 = iadd v16, v13
 brif v4, block10, block11
block10:
 return v17
block11:
 v18 = isub v17, v12
 return v18",
    );
    assert_eq!(left, 1, "{after}");
}

#[test]
fn a_shared_landing_pad_receives_the_value_of_each_path() {
    // Both edges into block3 pick a successor. The landing pad reads the
    // join's parameter, so each invoke passes the value of its own path.
    let mut module = keel_ir::parse(
        "decl @__gxx_personality_v0()
decl @effect(i64)
decl @caught(i64) nounwind
func @f(i64, i64) cc(c) personality @__gxx_personality_v0 {
block0(v0: i64, v1: i64):
 v2 = iconst.i64 0
 v3 = iconst.i64 1
 brif v0, block1, block2
block1:
 jump block3(v3, v0)
block2:
 jump block3(v2, v1)
block3(v4: i64, v5: i64):
 brif v4, block4, block5
block4:
 invoke @effect(v2), block6, block7
block5:
 invoke @effect(v3), block6, block7
block6:
 return
block7:
 v6, v7 = landingpad cleanup
 call @caught(v5)
 return
}",
    )
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    keel_opt::run_passes(&mut module, &["thread-edges"]).unwrap();
    keel_ir::verify_module(&module).unwrap();

    let f = &module.functions[0];
    let mut paths = Vec::new();
    for (_, inst) in f.layout_insts() {
        if let InstData::Invoke { args, dests, .. } = f.inst_data(inst) {
            let ValueDef::Result(constant, 0) = f.value_def(f.resolve(args[0])) else {
                panic!("{module}");
            };
            let InstData::Iconst { imm, .. } = *f.inst_data(constant) else {
                panic!("{module}");
            };
            paths.push((imm, f.resolve(dests[1].args[0])));
        }
    }
    paths.sort_unstable_by_key(|path| path.0);
    let entry = f.block_params(f.entry_block().unwrap());
    assert_eq!(paths, [(0, entry[0]), (1, entry[1])], "{module}");
}

#[test]
fn a_known_tag_selects_the_pointer_before_the_null_test() {
    // Only the selected pointer needs to be constant. The other one
    // can contain an arbitrary payload from a previous call.
    let source = diamond(
        "v3",
        "v2",
        " v10 = icmp.eq v9, v3
 v11 = select v10, v30, v31
 v12 = ptrtoint.i64 v11
 v13 = icmp.ne v12, v2
 brif v13, block4, block5",
    )
    .replace(
        " v5 = icmp",
        " v30 = inttoptr.ptr v4\n v31 = inttoptr.ptr v2\n v5 = icmp",
    );
    let (left, after) = branches(&source);
    assert_eq!(left, 1, "{after}");

    // A runtime pointer must keep its test, even on the known-tag edge.
    let unknown = source.replace("inttoptr.ptr v4", "inttoptr.ptr v0");
    let (left, after) = branches(&unknown);
    assert_eq!(left, 2, "{after}");
}

#[test]
fn a_later_branch_decides_only_the_selected_values_it_dominates() {
    let body = " v2 = iconst.i64 0
 v3 = inttoptr.ptr v1
 v4 = inttoptr.ptr v2
 v5 = select v0, v3, v4
 v6 = ptrtoint.i64 v5
 v7 = select v6, v5, v3
 v8 = icmp.ne v6, v2
 brif v8, block1, block2
block1:
 jump block3(v7)
block2:
 jump block3(v4)
block3(v9: ptr):
 v10 = ptrtoint.i64 v9
 return v10";
    let (_, m) = branches(body);
    // CFG cleanup can turn the final diamond into a different select.
    assert!(!m.to_string().contains("select v6,"), "{m}");

    let (_, m) = branches(&body.replace("brif v8", "brif v1"));
    assert!(m.to_string().contains("select v6,"), "{m}");
}

#[test]
fn conditional_arguments_use_separate_facts_even_for_one_destination() {
    let (_, m) = branches(
        " v2 = iconst.i64 0
 v3 = iconst.i64 1
 v4 = select v0, v1, v3
 v5 = icmp.eq v0, v2
 brif v5, block1(v4, v2), block1(v4, v3)
block1(v6: i64, v7: i64):
 v8 = isub v6, v7
 return v8",
    );
    // Both copies of v4 must disappear. The branch may itself fold
    // into new selects during CFG cleanup.
    assert!(!m.to_string().contains("v4 = select"), "{m}");
}

#[test]
fn return_forwards_each_arm_after_a_test_of_the_same_value() {
    let (_, m) = branches(
        " v2 = iconst.i64 0
 v3 = select v0, v1, v2
 v4 = icmp.eq v0, v2
 brif v4, block1, block2
block1:
 return v3
block2:
 return v3",
    );
    assert!(!m.to_string().contains("select"), "{m}");
}

#[test]
fn an_edge_can_decide_a_select_without_knowing_the_other_arm() {
    let test = " v10 = select v9, v2, v8\n brif v10, block4, block5";
    let (left, after) = branches(&diamond("v3", "v3", test));
    assert_eq!(left, 1, "{after}");
    let (left, after) = branches(&diamond("v3", "v2", test));
    assert_eq!(left, 2, "{after}");
}
