//! Call sites on a path that ends in a trap or in a call that does not return.
use keel_opt::{OptimizationReport, VectorTarget};

const DECLS: &str = "\
decl @abort() noreturn
decl @fail() -> i64 noreturn
decl @sink(i64)
decl @personality()
decl @may(i64) -> i64
decl @resume(ptr) noreturn
";

/// `@h` takes and returns one value, so its call costs 5 + 1 + 1 = 7. The
/// body has `instructions` instructions, the return among them.
fn helper(attrs: &str, instructions: usize) -> String {
    let body: String = (1..instructions)
        .map(|n| format!(" v{n} = iadd v{}, v0\n", n - 1))
        .collect();
    format!(
        "func @h(i64) -> i64 {attrs} local {{\nblock0(v0: i64):\n{body} return v{}\n}}\n",
        instructions - 1
    )
}

/// The outcome of each site of `@h` in `@f`, in layout order.
fn outcomes_for(source: &str, pass: &str, target: VectorTarget) -> Vec<&'static str> {
    let mut m = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let mut report = OptimizationReport::default();
    keel_opt::run_passes_for_target_with_report(&mut m, &[pass], target, &mut report).unwrap();
    keel_ir::verify_module(&m).unwrap();
    site_outcomes(&report)
}

fn site_outcomes(report: &OptimizationReport) -> Vec<&'static str> {
    report.invocations[0]
        .inline_sites
        .iter()
        .filter(|s| s.caller == "f" && s.callee == "h")
        .map(|s| s.outcome)
        .collect()
}

/// The outcomes of a round over merged inputs. Like Size, it knows which
/// private bodies have one reference.
fn merged_outcomes(source: &str) -> Vec<&'static str> {
    let mut m = keel_ir::parse(source).unwrap();
    let mut report = OptimizationReport::default();
    keel_opt::Pipeline::named(&["inline-noninterposable"])
        .unwrap()
        .inline_allowance(keel_opt::InlineBudget::allowance(&m))
        .report(&mut report)
        .run(&mut m)
        .unwrap();
    keel_ir::verify_module(&m).unwrap();
    site_outcomes(&report)
}

fn outcomes(source: &str) -> Vec<&'static str> {
    outcomes_for(source, "inline", VectorTarget::Portable)
}

/// `@f` runs `hot` when its flag is set and `cold` otherwise.
fn branch(helper: &str, hot: &str, cold: &str) -> String {
    format!(
        "{DECLS}{helper}func @f(i8, i64) -> i64 {{
block0(v0: i8, v1: i64):
 brif v0, block1, block2
block1:
{hot}
block2:
{cold}
}}
"
    )
}

const HOT: &str = " v2 = call @h(v1)\n return v2";
const COLD: &str = " v3 = call @h(v1)\n call @sink(v3)\n call @abort()\n trap";

#[test]
fn a_cold_site_keeps_its_call_beside_an_inlined_hot_site() {
    assert_eq!(
        outcomes(&branch(&helper("", 8), HOT, COLD)),
        ["inlined", "cold_call_site"]
    );
    // A hint asks for speed, which a cold block does not need.
    assert_eq!(
        outcomes(&branch(&helper("inlinehint", 8), HOT, COLD)),
        ["inlined", "cold_call_site"]
    );
}

#[test]
fn a_callee_no_larger_than_its_call_is_inlined_in_a_cold_block() {
    assert_eq!(
        outcomes(&branch(&helper("", 7), HOT, COLD)),
        ["inlined", "inlined"]
    );
}

#[test]
fn an_alwaysinline_callee_is_inlined_in_a_cold_block() {
    assert_eq!(
        outcomes(&branch(&helper("alwaysinline", 8), HOT, COLD)),
        ["inlined", "inlined"]
    );
    let flatten = branch(&helper("", 8), HOT, COLD).replace("-> i64 {", "-> i64 flatten {");
    assert_eq!(outcomes(&flatten), ["inlined", "inlined"]);
}

#[test]
fn every_end_that_does_not_return_makes_a_block_cold() {
    for cold in [
        // Before call-contracts, the call that does not return is not last.
        " v3 = call @h(v1)\n call @abort()\n return v3",
        " v3 = call @h(v1)\n call @sink(v3)\n return_call @fail()",
        // Every successor is cold.
        " v3 = call @h(v1)\n brif v0, block3, block4\nblock3:\n trap\nblock4:\n call @abort()\n trap",
        " v3 = call @h(v1)\n jump block3\nblock3:\n call @sink(v3)\n trap",
    ] {
        assert_eq!(
            outcomes(&branch(&helper("", 8), HOT, cold)),
            ["inlined", "cold_call_site"],
            "{cold}"
        );
    }
}

#[test]
fn a_path_that_can_return_or_repeat_is_not_cold() {
    for warm in [
        " v3 = call @h(v1)\n brif v0, block3, block4\nblock3:\n trap\nblock4:\n return v3",
        // A loop that only a panic leaves can run any number of times.
        " jump block3\nblock3:\n v3 = call @h(v1)\n v4 = trunc.i8 v3\n brif v4, block3, block4\nblock4:\n trap",
    ] {
        assert_eq!(
            outcomes(&branch(&helper("", 8), HOT, warm)),
            ["inlined", "inlined"],
            "{warm}"
        );
    }
}

#[test]
fn a_function_that_never_returns_has_no_cold_site() {
    // Both arms end in a trap, so neither is rarer than the other.
    let hot = " v2 = call @h(v1)\n call @sink(v2)\n call @abort()\n trap";
    assert_eq!(
        outcomes(&branch(&helper("", 8), hot, COLD)),
        ["inlined", "inlined"]
    );
}

fn owner(body: &str) -> String {
    format!(
        "{DECLS}{}func @f(i8, i64) -> i64 personality @personality {{
block0(v0: i8, v1: i64):
{body}
pad:
 v90, v91 = landingpad cleanup
 v92 = call @h(v1)
 call @sink(v92)
 call @resume(v90)
 trap
}}
",
        helper("", 8)
    )
}

#[test]
fn an_unwind_edge_does_not_warm_a_cold_invoke() {
    // The invoke of `@h` continues to a trap; its landing pad does not count.
    let cold = owner(
        " brif v0, block1, block2
block1:
 v2 = invoke @may(v1), block3, pad
block3:
 return v2
block2:
 v3 = invoke @h(v1), block4, pad
block4:
 call @sink(v3)
 call @abort()
 trap",
    );
    // The site in the pad is the last one in layout order.
    assert_eq!(outcomes(&cold), ["cold_call_site", "inlined"]);
    // A call ahead of an invoke that does not return is cold too.
    let before_panic = owner(
        " brif v0, block1, block2
block1:
 return v1
block2:
 v3 = call @h(v1)
 call @sink(v3)
 invoke @abort(), block4, pad
block4:
 trap",
    );
    assert_eq!(outcomes(&before_panic), ["cold_call_site", "inlined"]);
}

#[test]
fn a_cleanup_that_resumes_unwinding_is_not_cold() {
    // The pad ends in a call that does not return, yet it runs for every
    // exception that passes through `@f`.
    let source = owner(
        " v2 = invoke @may(v1), block1, pad
block1:
 v3 = call @h(v2)
 return v3",
    );
    assert_eq!(outcomes(&source), ["inlined", "inlined"]);
}

#[test]
fn size_inlines_the_only_call_of_a_private_body_in_a_cold_block() {
    // The body disappears with its only call, so the copy is the smaller
    // output. With a second call the body stays, and so does the cold call.
    let once = branch(&helper("", 8), " return v1", COLD);
    for target in [VectorTarget::Aarch64Neon, VectorTarget::X86Sse2] {
        assert_eq!(outcomes_for(&once, "inline-size", target), ["inlined"]);
    }
    assert_eq!(outcomes(&once), ["cold_call_site"]);
    assert_eq!(
        outcomes_for(
            &branch(&helper("inlinehint", 8), HOT, COLD),
            "inline-size",
            VectorTarget::Portable
        ),
        ["inlined", "cold_call_site"]
    );
    // Only Size trades the cold copy for the body. A merged round knows
    // that the body has one reference too, and keeps the call.
    assert_eq!(merged_outcomes(&once), ["cold_call_site"]);
    let hot_once = branch(&helper("", 8), HOT, " return v1");
    assert_eq!(merged_outcomes(&hot_once), ["inlined"]);
}
