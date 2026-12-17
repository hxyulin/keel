//! Call and invoke sites in a function that has a personality.
use keel_ir::{InstData, Module};
use keel_opt::OptimizationReport;

const DECLS: &str = "\
decl @personality()
decl @may(i64) -> i64
decl @quiet(i64) -> i64 nounwind
decl @release(ptr) nounwind
decl @resume(ptr) noreturn
";

/// `@f` owns `v1` around its body, so an exception has to reach `pad`.
fn owner(body: &str) -> String {
    format!(
        "func @f(i64, ptr) -> i64 personality @personality {{
block0(v0: i64, v1: ptr):
{body}
pad:
 v90, v91 = landingpad cleanup
 call @release(v1)
 call @resume(v90)
 trap
}}
"
    )
}

fn inline(source: &str) -> (Module, Vec<(String, &'static str)>) {
    let mut m = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let mut report = OptimizationReport::default();
    keel_opt::Pipeline::named(&["inline"])
        .unwrap()
        .report(&mut report)
        .run(&mut m)
        .unwrap();
    keel_ir::verify_module(&m).unwrap();
    let outcomes = report.invocations[0]
        .inline_sites
        .iter()
        .filter(|s| s.caller == "f")
        .map(|s| (s.callee.clone(), s.outcome))
        .collect();
    (m, outcomes)
}

fn outcome(outcomes: &[(String, &'static str)], callee: &str) -> &'static str {
    outcomes.iter().find(|(name, _)| name == callee).unwrap().1
}

fn pad(f: &keel_ir::Function) -> keel_ir::Block {
    f.layout_insts()
        .find(|&(_, i)| matches!(f.inst_data(i), InstData::LandingPad { .. }))
        .unwrap()
        .0
}

/// The number of invokes of `callee` in `@f`. Each must unwind to `pad`.
fn invokes(m: &Module, callee: &str) -> usize {
    let f = m.functions.iter().find(|f| f.name == "f").unwrap();
    f.layout_insts()
        .filter(|&(_, i)| match f.inst_data(i) {
            InstData::Invoke { func, dests, .. } if f.callee(*func).name == callee => {
                assert_eq!(dests[1].block, pad(f));
                true
            }
            _ => false,
        })
        .count()
}

fn calls(m: &Module, callee: &str) -> usize {
    let f = m.functions.iter().find(|f| f.name == "f").unwrap();
    f.layout_insts()
        .filter(
            |&(_, i)| matches!(f.inst_data(i), InstData::Call { func, .. } if f.callee(*func).name == callee),
        )
        .count()
}

#[test]
fn a_plain_call_site_copies_calls_as_calls() {
    // `@h` is called while `@f` owns nothing that `pad` releases for it: an
    // exception from `@may` passed through `@h` and `@f` before, and still
    // passes through `@f`.
    let source = format!(
        "{DECLS}func @h(i64) -> i64 local {{
block0(v0: i64):
 v1 = call @may(v0)
 v2 = call @quiet(v1)
 return v2
}}
{}",
        owner(
            " v2 = call @h(v0)
 v3 = invoke @may(v2), block1, pad
block1:
 call @release(v1)
 return v3"
        )
    );
    let (m, outcomes) = inline(&source);
    assert_eq!(outcome(&outcomes, "h"), "inlined");
    assert_eq!(
        (calls(&m, "h"), calls(&m, "may"), calls(&m, "quiet")),
        (0, 1, 1)
    );
    assert_eq!(invokes(&m, "may"), 1);
}

#[test]
fn an_invoke_site_sends_each_unwinding_call_to_its_landing_pad() {
    // Two calls that can unwind in different blocks, one of them in a loop,
    // and one call that cannot. The invoke's result reaches its normal
    // destination, which another invoke also enters.
    let source = format!(
        "{DECLS}func @h(i64) -> i64 local {{
block0(v0: i64):
 v1 = call @may(v0)
 v2 = call @quiet(v1)
 jump block1(v2)
block1(v3: i64):
 v4 = call @may(v3)
 v5 = icmp.ult v4, v0
 brif v5, block1(v4), block2
block2:
 return v4
}}
{}",
        owner(
            " v2 = invoke @h(v0), block1, pad
block1:
 v3 = iadd v2, v0
 v4 = invoke @may(v3), block2, pad
block2:
 call @release(v1)
 return v4"
        )
    );
    let (m, outcomes) = inline(&source);
    assert_eq!(outcome(&outcomes, "h"), "inlined");
    assert_eq!(invokes(&m, "h"), 0);
    assert_eq!(invokes(&m, "may"), 3);
    assert_eq!((calls(&m, "may"), calls(&m, "quiet")), (0, 1));
    // The landing pad still releases what `@f` owns.
    assert_eq!(calls(&m, "release"), 2);
}

#[test]
fn an_invoke_site_whose_callee_cannot_unwind_leaves_no_invoke() {
    let source = format!(
        "{DECLS}func @h(i64) -> i64 local {{
block0(v0: i64):
 v1 = call @quiet(v0)
 return v1
}}
{}",
        owner(
            " v2 = invoke @h(v0), block1, pad
block1:
 call @release(v1)
 return v2"
        )
    );
    let (m, outcomes) = inline(&source);
    assert_eq!(outcome(&outcomes, "h"), "inlined");
    assert_eq!(calls(&m, "quiet"), 1);
    let f = m.functions.iter().find(|f| f.name == "f").unwrap();
    assert!(
        !f.layout_insts()
            .any(|(_, i)| matches!(f.inst_data(i), InstData::Invoke { .. }))
    );
}

#[test]
fn an_indirect_call_keeps_its_callee_out_of_an_invoke_site_only() {
    // No invoke goes through a pointer, so the copy at the invoke could not
    // send an exception from `v1` to `pad`. The plain call site has no pad.
    let source = format!(
        "{DECLS}func @h(i64, ptr) -> i64 local {{
block0(v0: i64, v1: ptr):
 v2 = call_indirect v1(v0) : (i64) -> i64
 return v2
}}
{}",
        owner(
            " v2 = call @h(v0, v1)
 v3 = invoke @h(v2, v1), block1, pad
block1:
 call @release(v1)
 return v3"
        )
    );
    let (m, outcomes) = inline(&source);
    assert_eq!(
        outcomes
            .iter()
            .filter(|(name, _)| name == "h")
            .map(|(_, outcome)| *outcome)
            .collect::<Vec<_>>(),
        ["inlined", "callee_indirect_call_at_invoke"]
    );
    assert_eq!((calls(&m, "h"), invokes(&m, "h")), (0, 1));
}

#[test]
fn an_invoke_site_keeps_callee_slots_and_by_value_snapshots() {
    // The lifetime of a copied slot ends at the continuation. The unwind
    // path has no end, which only keeps the slot's bytes reserved there.
    let source = format!(
        "{DECLS}func @h(ptr byval {{i64, i64}}) -> i64 local {{
 ss0 = stack_slot 8, align 8
block0(v0: ptr):
 v1 = stack_addr ss0
 v2 = load.i64 v0
 store v2, v1
 v3 = call @may(v2)
 v4 = load.i64 v1
 v5 = iadd v3, v4
 return v5
}}
{}",
        owner(
            " v2 = invoke @h(v1), block1, pad
block1:
 call @release(v1)
 return v2"
        )
    );
    let (m, outcomes) = inline(&source);
    assert_eq!(outcome(&outcomes, "h"), "inlined");
    assert_eq!(invokes(&m, "may"), 1);
    let f = m.functions.iter().find(|f| f.name == "f").unwrap();
    let markers = |start: bool| {
        f.layout_insts()
            .filter(|&(_, i)| {
                matches!(
                    f.inst_data(i),
                    InstData::Intrinsic { id, .. } if *id == if start {
                        keel_ir::Intrinsic::LifetimeStart
                    } else {
                        keel_ir::Intrinsic::LifetimeEnd
                    }
                )
            })
            .map(|(block, _)| block)
            .collect::<Vec<_>>()
    };
    assert_eq!(markers(true).len(), 2);
    // Both ends are in the continuation, never in the landing pad.
    let ends = markers(false);
    assert_eq!(ends.len(), 2);
    assert!(
        ends.iter()
            .all(|&block| block != pad(f) && block == ends[0])
    );
}

/// The arguments on each edge of every invoke of `callee` in `f`, as IR text.
fn edge_arguments(f: &keel_ir::Function, callee: &str) -> Vec<[Vec<String>; 2]> {
    f.layout_insts()
        .filter_map(|(_, i)| match f.inst_data(i) {
            InstData::Invoke { func, dests, .. } if f.callee(*func).name == callee => {
                Some([0, 1].map(|edge| {
                    let args = dests[edge].args.iter();
                    args.map(|&v| f.resolve(v).to_string()).collect()
                }))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn an_invoke_site_keeps_the_arguments_of_both_edges() {
    // The site passes its result and v2 to its normal destination, and v0
    // and v2 to its landing pad. The copy returns through a block that
    // passes the callee's return value where the result was. Each call that
    // can unwind becomes an invoke that passes the pad what the site did,
    // and nothing to the block that continues the callee.
    let source = format!(
        "{DECLS}func @h(i64) -> i64 local {{
block0(v0: i64):
 v1 = call @may(v0)
 v2 = call @may(v1)
 return v2
}}
func @f(i64, ptr) -> i64 personality @personality {{
block0(v0: i64, v1: ptr):
 v2 = iconst.i64 5
 v3 = invoke @h(v0), block1(v3, v2), pad(v0, v2)
block1(v4: i64, v5: i64):
 v6 = isub v4, v5
 return v6
pad(v7: i64, v8: i64):
 v90, v91 = landingpad cleanup
 call @release(v1)
 v9 = iadd v7, v8
 return v9
}}
"
    );
    let (m, outcomes) = inline(&source);
    assert_eq!(outcome(&outcomes, "h"), "inlined");
    let f = function(&m, "f");
    assert_eq!(invokes(&m, "h"), 0);
    let unwind = vec!["v0".to_string(), "v2".to_string()];
    assert_eq!(
        edge_arguments(f, "may"),
        [[vec![], unwind.clone()], [vec![], unwind]]
    );
    // One jump enters the normal destination, from the block that the
    // callee returns to. Its first argument is that block's parameter.
    let normal = f.blocks().nth(1).unwrap();
    let jumps: Vec<_> = f
        .layout_insts()
        .filter_map(|(block, i)| match f.inst_data(i) {
            InstData::Jump { dest } if dest.block == normal => Some((block, &dest.args)),
            _ => None,
        })
        .collect();
    let [(from, args)] = jumps[..] else {
        panic!("{f}")
    };
    assert_eq!(f.block_params(from), [f.resolve(args[0])], "{f}");
    assert_eq!(f.resolve(args[1]).to_string(), "v2", "{f}");
}

#[test]
fn a_plain_call_site_copies_an_invoke_with_its_edge_arguments() {
    // The callee's invoke passes its result and a constant one way and two
    // values the other. The copy passes the copies of the same values.
    let source = format!(
        "{DECLS}func @h(i64) -> i64 local personality @personality {{
block0(v0: i64):
 v1 = iconst.i64 7
 v2 = invoke @may(v0), block1(v2, v1), block2(v1, v0)
block1(v3: i64, v4: i64):
 v5 = isub v3, v4
 return v5
block2(v6: i64, v7: i64):
 v8, v9 = landingpad catch null
 v10 = isub v6, v7
 return v10
}}
func @f(i64) -> i64 {{
block0(v0: i64):
 v1 = iadd v0, v0
 v2 = call @h(v1)
 return v2
}}
"
    );
    let (m, outcomes) = inline(&source);
    assert_eq!(outcome(&outcomes, "h"), "inlined");
    let f = function(&m, "f");
    let [[normal, unwind]] = &edge_arguments(f, "may")[..] else {
        panic!("{f}")
    };
    let invoke = f
        .layout_insts()
        .find(|&(_, i)| matches!(f.inst_data(i), InstData::Invoke { .. }))
        .unwrap()
        .1;
    let result = f.first_result(invoke).to_string();
    let InstData::Invoke { args, .. } = f.inst_data(invoke) else {
        unreachable!()
    };
    // The callee passed its parameter, which the copy also calls with, and
    // a constant.
    let parameter = f.resolve(args[0]).to_string();
    assert_eq!(normal[0], result, "{f}");
    assert_eq!((&normal[1], &unwind[1]), (&unwind[0], &parameter), "{f}");
    assert_ne!(normal[1], parameter, "{f}");
    for (edge, block) in f.inst_data(invoke).branch_dests().iter().enumerate() {
        assert_eq!(f.block_params(block.block).len(), 2, "edge {edge}: {f}");
    }
}

/// `@h` owns `v1` around a call that can unwind, like `@f` does.
const GUARDED: &str = "func @h(i64, ptr) -> i64 local personality @personality {
block0(v0: i64, v1: ptr):
 v2 = invoke @may(v0), block1, block2
block1:
 call @release(v1)
 return v2
block2:
 v3, v4 = landingpad cleanup
 call @release(v1)
 call @resume(v3)
 trap
}
";

fn function<'a>(m: &'a Module, name: &str) -> &'a keel_ir::Function {
    m.functions.iter().find(|f| f.name == name).unwrap()
}

fn landing_pads(f: &keel_ir::Function) -> usize {
    f.layout_insts()
        .filter(|&(_, i)| matches!(f.inst_data(i), InstData::LandingPad { .. }))
        .count()
}

#[test]
fn a_callee_with_a_landing_pad_brings_its_personality_to_a_plain_call() {
    // The copied pad resumes with a plain call, so the exception leaves
    // `@f` as it left `@h`.
    for personality in ["", " personality @personality"] {
        let source = format!(
            "{DECLS}{GUARDED}func @f(i64, ptr) -> i64{personality} {{
block0(v0: i64, v1: ptr):
 v2 = call @h(v0, v1)
 v3 = call @quiet(v2)
 return v3
}}
"
        );
        let (m, outcomes) = inline(&source);
        assert_eq!(outcome(&outcomes, "h"), "inlined", "{personality}");
        let f = function(&m, "f");
        assert_eq!(f.personality.as_deref(), Some("personality"));
        assert_eq!((calls(&m, "h"), landing_pads(f)), (0, 1), "{personality}");
        assert_eq!((calls(&m, "resume"), calls(&m, "release")), (1, 2));
        let invoke = f
            .layout_insts()
            .find(|&(_, i)| matches!(f.inst_data(i), InstData::Invoke { .. }))
            .unwrap()
            .1;
        assert_eq!(f.inst_data(invoke).branch_dests()[1].block, pad(f));
    }
}

/// `@f` invokes `@h` with `pad` as its landing pad.
fn invoking() -> String {
    owner(
        " v2 = invoke @h(v0, v1), block1, pad
block1:
 call @release(v1)
 return v2",
    )
}

#[test]
fn an_invoke_that_only_cleans_up_takes_the_landing_pads_of_its_callee() {
    let (m, outcomes) = inline(&format!("{DECLS}{GUARDED}{}", invoking()));
    assert_eq!(outcome(&outcomes, "h"), "inlined");
    let f = function(&m, "f");
    assert_eq!((invokes(&m, "h"), landing_pads(f)), (0, 2));
    let unwinds_to = |callee: &str| {
        let mut pads = f.layout_insts().filter_map(|(block, i)| {
            let InstData::Invoke { func, dests, .. } = f.inst_data(i) else {
                return None;
            };
            (f.callee(*func).name == callee).then_some((block, dests[1].block))
        });
        let found = pads.next().unwrap();
        assert_eq!(pads.next(), None);
        found
    };
    // The copied invoke keeps the copied pad. That pad resumes with an invoke
    // of the site's pad, which the exception reached from the callee's frame.
    let (_, inner) = unwinds_to("may");
    let (resumes, outer) = unwinds_to("resume");
    assert_eq!(inner, resumes);
    assert_ne!(inner, outer);
    // The site's pad still resumes out of `@f`.
    assert_eq!(calls(&m, "resume"), 1);
    let resume = f
        .layout_insts()
        .find(|&(_, i)| matches!(f.inst_data(i), InstData::Call { func, .. } if f.callee(*func).name == "resume"));
    assert_eq!(resume.unwrap().0, outer);
}

#[test]
fn a_callee_with_a_landing_pad_stays_out_of_other_invokes() {
    // The search for a handler would not see the one of the site's pad.
    let site = |clauses: &str| invoking().replace("landingpad cleanup", clauses);
    // An exception that the copied pad does not take would skip the cleanup of
    // the site's pad.
    let callee = |clauses: &str| GUARDED.replace("landingpad cleanup", clauses);
    let decls = format!("{DECLS}decl data @type\n");
    for (callee, site, expected) in [
        (
            callee("landingpad cleanup"),
            site("landingpad catch null"),
            None,
        ),
        (
            callee("landingpad cleanup"),
            site("landingpad catch @type, cleanup"),
            None,
        ),
        (callee("landingpad catch @type"), invoking(), None),
        (
            callee("landingpad catch @type, cleanup"),
            invoking(),
            Some("inlined"),
        ),
        (callee("landingpad catch null"), invoking(), Some("inlined")),
    ] {
        let source = format!("{decls}{callee}{site}");
        let (m, outcomes) = inline(&source);
        let expected = expected.unwrap_or("callee_exception_handling_at_invoke");
        assert_eq!(outcome(&outcomes, "h"), expected, "{source}");
        assert_eq!(
            invokes_any(&m, "h"),
            usize::from(expected != "inlined"),
            "{source}"
        );
    }
}

/// The number of invokes of `callee` in `@f`.
fn invokes_any(m: &Module, callee: &str) -> usize {
    let f = function(m, "f");
    f.layout_insts()
        .filter(
            |&(_, i)| matches!(f.inst_data(i), InstData::Invoke { func, .. } if f.callee(*func).name == callee),
        )
        .count()
}

#[test]
fn a_callee_with_a_landing_pad_stays_out_of_another_personality() {
    let other = format!(
        "{DECLS}decl @other()\n{GUARDED}{}",
        owner(
            " v2 = call @h(v0, v1)
 v3 = invoke @may(v2), block1, pad
block1:
 call @release(v1)
 return v3"
        )
        .replace("personality @personality", "personality @other")
    );
    let (m, outcomes) = inline(&other);
    assert_eq!(outcome(&outcomes, "h"), "personality_mismatch");
    let f = function(&m, "f");
    assert_eq!(f.personality.as_deref(), Some("other"));
    assert_eq!((calls(&m, "h"), landing_pads(f)), (1, 1));
}

#[test]
fn a_personality_without_exception_handling_does_not_spread() {
    // `@h` kept its personality after its last invoke became a call.
    let stale = "func @h(i64) -> i64 local personality @personality {
block0(v0: i64):
 v1 = call @may(v0)
 return v1
}
";
    let plain = format!(
        "{DECLS}{stale}func @f(i64) -> i64 {{
block0(v0: i64):
 v1 = call @h(v0)
 return v1
}}
"
    );
    let (m, outcomes) = inline(&plain);
    assert_eq!(outcome(&outcomes, "h"), "inlined");
    assert_eq!(function(&m, "f").personality, None);

    let invoked = format!(
        "{DECLS}decl @other()\n{stale}{}",
        owner(
            " v2 = invoke @h(v0), block1, pad
block1:
 call @release(v1)
 return v2"
        )
        .replace("personality @personality", "personality @other")
    );
    let (m, outcomes) = inline(&invoked);
    assert_eq!(outcome(&outcomes, "h"), "inlined");
    assert_eq!(function(&m, "f").personality.as_deref(), Some("other"));
    assert_eq!((invokes(&m, "h"), invokes(&m, "may")), (0, 1));
}

/// `@h` catches `@first` and tells it from `@second` by its selector.
fn typed(extra_block: &str) -> String {
    format!(
        "decl data @first
decl data @second
func @h(i64) -> i64 local personality @personality {{
block0(v0: i64):
 v1 = invoke @may(v0), block1, block2
block1:
 return v1
block2:
 v2, v3 = landingpad catch @second, catch @first
 v4 = eh_typeid @first
 v5 = icmp.eq v3, v4
 brif v5, block3, block4
block3:
 return v0
block4:
 v6 = iconst.i64 0
 return v6
{extra_block}}}
"
    )
}

#[test]
fn caught_types_keep_their_names_in_the_caller() {
    // `@f` already refers to `@other`, so the callee's data handles differ
    // from the ones its copy gets in `@f`.
    let source = format!(
        "{DECLS}decl data @other
{}func @f(i64) -> i64 {{
block0(v0: i64):
 v1 = symbol_addr @other
 v2 = load.i64 v1
 v3 = call @h(v2)
 return v3
}}
",
        typed("")
    );
    let (m, outcomes) = inline(&source);
    assert_eq!(outcome(&outcomes, "h"), "inlined");
    let text = function(&m, "f").to_string();
    assert!(
        text.contains("landingpad catch @second, catch @first"),
        "{text}"
    );
    assert!(text.contains("eh_typeid @first"), "{text}");
}

#[test]
fn a_selector_test_needs_every_block_of_its_callee() {
    // A copy holds reachable blocks only. An unreachable landing pad could
    // be the one that catches the type of a reachable `eh_typeid`.
    let source = format!(
        "{DECLS}{}func @f(i64) -> i64 {{
block0(v0: i64):
 v1 = call @h(v0)
 return v1
}}
",
        typed("block5:\n v7 = iconst.i64 1\n return v7\n")
    );
    let (m, outcomes) = inline(&source);
    assert_eq!(
        outcome(&outcomes, "h"),
        "callee_unreachable_block_with_typeid"
    );
    assert_eq!(calls(&m, "h"), 1);
}

#[test]
fn a_selector_test_outlives_the_landing_pad_that_inlining_strands() {
    // `@h` cannot unwind, so its copy leaves block4 without a predecessor.
    // block4 is the only pad that catches `@B`, and block5 still asks for
    // the selector of `@B`.
    let source = format!(
        "{DECLS}decl data @A
decl data @B
func @h(i64) -> i64 local {{
block0(v0: i64):
 v1 = iconst.i64 1
 v2 = iadd v0, v1
 return v2
}}
func @f(i64) -> i64 personality @personality {{
block0(v0: i64):
 v1 = invoke @may(v0), block1, block3
block1:
 v2 = invoke @h(v1), block2, block4
block2:
 return v2
block3:
 v3, v4 = landingpad catch @A, catch null
 jump block5(v4)
block4:
 v5, v6 = landingpad catch @B, catch null
 jump block5(v6)
block5(v7: i32):
 v8 = eh_typeid @B
 v9 = icmp.eq v7, v8
 brif v9, block6, block7
block6:
 v10 = iconst.i64 100
 return v10
block7:
 v11 = iconst.i64 200
 return v11
}}
"
    );
    let mut m = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&m).unwrap();
    keel_opt::Pipeline::named(&["inline", "simplify-cfg"])
        .unwrap()
        .run(&mut m)
        .unwrap();
    keel_ir::verify_module(&m).unwrap();
    let text = function(&m, "f").to_string();
    assert!(!text.contains("@h("), "{text}");
    assert_eq!(landing_pads(function(&m, "f")), 1, "{text}");
    assert!(text.contains("landingpad catch @A, catch null"), "{text}");
    assert!(!text.contains("eh_typeid"), "{text}");
    assert!(text.contains("iconst.i32 -1"), "{text}");
}

#[test]
fn one_function_catches_at_most_63_types() {
    // Code generation rejects a longer type table, so the inliner must not
    // build one from two functions that each fit.
    let catcher = |name: &str, attrs: &str, types: std::ops::Range<usize>, body: &str| {
        let clauses: Vec<_> = types.map(|n| format!("catch @t{n}")).collect();
        format!(
            "func @{name}(i64) -> i64 {attrs} personality @personality {{
block0(v0: i64):
 {body}
 v2 = invoke @may(v0), block1, block2
block1:
 return v2
block2:
 v3, v4 = landingpad {}
 trap
}}
",
            clauses.join(", ")
        )
    };
    let types: String = (0..64).map(|n| format!("decl data @t{n}\n")).collect();
    for (first, expected) in [(31, "inlined"), (32, "caught_type_limit")] {
        // `@f` and `@h` share one type and name 63 or 64 between them.
        let source = format!(
            "{DECLS}{types}{}{}",
            catcher("h", "local", 0..32, "v1 = iconst.i64 0"),
            catcher("f", "", first..first + 32, "v1 = call @h(v0)")
        );
        let (_, outcomes) = inline(&source);
        assert_eq!(outcome(&outcomes, "h"), expected);
    }
}

#[test]
fn an_invoke_of_a_returns_twice_callee_keeps_its_function_out_of_line() {
    let source = format!(
        "{DECLS}decl @again(i64) -> i64 returns_twice
{}func @f(i64, ptr) -> i64 {{
block0(v0: i64, v1: ptr):
 v2 = call @h(v0, v1)
 return v2
}}
",
        GUARDED.replace("invoke @may", "invoke @again")
    );
    let (m, outcomes) = inline(&source);
    assert_eq!(outcome(&outcomes, "h"), "callee_calls_returns_twice");
    assert_eq!(calls(&m, "h"), 1);
}
