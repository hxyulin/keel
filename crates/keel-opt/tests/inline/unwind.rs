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
