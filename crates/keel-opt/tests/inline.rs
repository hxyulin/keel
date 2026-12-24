/// Units of one program divide what a Balanced round may add to it.
#[test]
fn a_round_adds_at_most_the_growth_it_is_given() {
    let body: String = (1..20)
        .map(|n| format!(" v{n} = iadd v{}, v0\n", n - 1))
        .collect();
    let calls_of_h: String = (1..=100)
        .map(|n| format!(" v{n} = call @h(v{})\n", n - 1))
        .collect();
    let source = format!(
        "func @h(i64) -> i64 local {{\nblock0(v0: i64):\n{body} return v19\n}}\n\
         func @f(i64) -> i64 {{\nblock0(v0: i64):\n{calls_of_h} return v100\n}}"
    );
    let left = |growth: Option<usize>| {
        let mut module = keel_ir::parse(&source).unwrap();
        keel_opt::Pipeline::named(&["inline-noninterposable"])
            .unwrap()
            .inline_allowance(keel_opt::InlineBudget::allowance(&module))
            .inline_round_growth(growth)
            .run(&mut module)
            .unwrap();
        calls(&module, "f")
    };
    assert_eq!(left(None), 0);
    let some = left(Some(500));
    assert!((70..100).contains(&some), "{some} calls left");
}

#[path = "inline/call_specialization.rs"]
mod call_specialization;
#[path = "inline/cold_site.rs"]
mod cold_site;
#[path = "inline/guard_prefix.rs"]
mod guard_prefix;
#[path = "inline/leaf_switch_inline.rs"]
mod leaf_switch_inline;
#[path = "inline/public_required_inline.rs"]
mod public_required_inline;
#[path = "inline/required_frame_observers.rs"]
mod required_frame_observers;
#[path = "inline/required_inline_discard.rs"]
mod required_inline_discard;
#[path = "inline/size_cost.rs"]
mod size_cost;
#[path = "inline/unwind.rs"]
mod unwind;
#[path = "inline/weak_odr.rs"]
mod weak_odr;

use keel_ir::{InstData, Module};
fn run(s: &str, passes: &[&str]) -> Module {
    let mut m = keel_ir::parse(s).unwrap();
    keel_ir::verify_module(&m).unwrap();
    keel_opt::run_passes(&mut m, passes).unwrap();
    keel_ir::verify_module(&m).unwrap();
    m
}
/// Instructions that emit code: everything but lifetime markers.
fn code_size(f: &keel_ir::Function) -> usize {
    f.layout_insts()
        .filter(|&(_, i)| !f.inst_data(i).is_lifetime_marker())
        .count()
}

fn calls(m: &Module, name: &str) -> usize {
    m.functions
        .iter()
        .find(|f| f.name == name)
        .unwrap()
        .layout_insts()
        .filter(|(_, i)| {
            matches!(
                m.functions
                    .iter()
                    .find(|f| f.name == name)
                    .unwrap()
                    .inst_data(*i),
                InstData::Call { .. } | InstData::ReturnCall { .. }
            )
        })
        .count()
}
#[test]
fn branches_multiple_results_and_repeated_calls() {
    let m = run(
        "func @pick(i8, i64, i64) -> (i64, i64) local {
block0(v0: i8, v1: i64, v2: i64):
 brif v0, block1, block2
block1:
 return v1, v2
block2:
 return v2, v1
}
func @test(i8, i64, i64) -> i64 {
block0(v0: i8, v1: i64, v2: i64):
 v3, v4 = call @pick(v0, v1, v2)
 v5, v6 = call @pick(v0, v3, v4)
 v7 = iadd v5, v6
 return v7
}",
        &["inline", "simplify-cfg", "dce"],
    );
    assert_eq!(calls(&m, "test"), 0);
}
#[test]
fn snapshots_and_callee_slots_are_distinct_per_site() {
    let m = run(
        "func @mut(ptr byval {i64}) -> i64 local {
 ss0 = stack_slot 8, align 8
block0(v0: ptr):
 v1 = iconst.i64 4
 store v1, v0
 v2 = stack_addr ss0
 store v1, v2
 v3 = load.i64 v0
 return v3
}
func @f(ptr) -> i64 {
block0(v0: ptr):
 v1 = call @mut(v0)
 v2 = call @mut(v0)
 v3 = iadd v1, v2
 return v3
}",
        &["inline"],
    );
    let f = &m.functions[1];
    assert_eq!(f.num_stack_slots(), 4);
    assert_eq!(calls(&m, "f"), 0);
    assert_eq!(
        f.layout_insts()
            .filter(|(_, i)| matches!(f.inst_data(*i), InstData::Load { .. }))
            .count(),
        4
    );
}
#[test]
fn rejects_recursion_variadics_dynamic_frames_and_public_definitions() {
    for (signature, body, local) in [
        (
            "(i64) -> i64",
            "v1 = call @helper(v0)\n return v1",
            " local",
        ),
        ("(i64, ...) -> i64", "return v0", " local"),
        (
            "(i64) -> i64",
            "v1 = intrinsic stack_alloc(v0)\n return v0",
            " local",
        ),
        (
            "(i64) -> i64",
            "v1 = intrinsic frame_address()\n return v0",
            " local",
        ),
        ("(i64) -> i64", "return v0", ""),
    ] {
        let s = format!(
            "func @helper{signature}{local} {{\nblock0(v0: i64):\n {body}\n}}\nfunc @f(i64) -> i64 {{\nblock0(v0: i64):\n v1 = call @helper(v0)\n return v1\n}}"
        );
        let m = run(&s, &["inline"]);
        assert_eq!(calls(&m, "f"), 1, "{s}");
    }
    let m = run(
        "func @a(i64) -> i64 local {\nblock0(v0: i64):\n v1 = call @b(v0)\n return v1\n }
func @b(i64) -> i64 local {\nblock0(v0: i64):\n v1 = call @a(v0)\n return v1\n }
func @f(i64) -> i64 {\nblock0(v0: i64):\n v1 = call @a(v0)\n return v1\n}",
        &["inline"],
    );
    assert_eq!(calls(&m, "f"), 1);
}
#[test]
fn handles_out_of_layout_order_and_loop_block_parameters() {
    let m = run(
        "func @sum(i64) -> i64 local {
block0(v0: i64):
 v1 = iconst.i64 0
 jump block2(v1, v1)
block1(v2: i64):
 return v2
block2(v3: i64, v4: i64):
 v5 = icmp.ult v3, v0
 brif v5, block3, block1(v4)
block3:
 v6 = iconst.i64 1
 v7 = iadd v3, v6
 v8 = iadd v4, v3
 jump block2(v7, v8)
}
func @f(i64) -> i64 {
block0(v0: i64):
 v1 = call @sum(v0)
 return v1
}",
        &["inline"],
    );
    assert_eq!(calls(&m, "f"), 0);
}
#[test]
fn deterministic_growth_budget_and_frozen_templates() {
    let mut s = String::from(
        "func @tiny(i64) -> i64 local {\nblock0(v0: i64):\n v1 = iconst.i64 1\n v2 = iadd v0, v1\n v3 = iadd v2, v1\n v4 = iadd v3, v1\n v5 = iadd v4, v1\n v6 = iadd v5, v1\n v7 = iadd v6, v1\n return v7\n}\nfunc @f(i64) -> i64 {\nblock0(v0: i64):\n",
    );
    for n in 1..=140 {
        s.push_str(&format!("v{n} = call @tiny(v{})\n", n - 1));
    }
    s.push_str("return v140\n }");
    let m = run(&s, &["inline"]);
    assert_eq!(calls(&m, "f"), 12);
    let m = run(
        "func @a(i64) -> i64 local {\nblock0(v0: i64):\n\n return v0\n}
func @b(i64) -> i64 local {\nblock0(v0: i64):\n v1 = call @a(v0)\n return v1\n}
func @f(i64) -> i64 {\nblock0(v0: i64):\n v1 = call @b(v0)\n return v1\n}",
        &["inline"],
    );
    assert_eq!(
        calls(&m, "f"),
        1,
        "Only original callsites expand in one invocation"
    );
}
#[test]
fn full_only_and_explicit_ablation() {
    let source = "func @id(i64) -> i64 local {\nblock0(v0: i64):\n\n return v0\n}\nfunc @f(i64) -> i64 {\nblock0(v0: i64):\n v1 = call @id(v0)\n return v1\n}";
    for tier in [
        keel_opt::OptimizationTier::None,
        keel_opt::OptimizationTier::Basic,
    ] {
        assert_eq!(calls(&run(source, tier.pipeline()), "f"), 1);
    }
    assert_eq!(calls(&run(source, keel_opt::DEFAULT_PIPELINE), "f"), 0);
    let off: Vec<_> = keel_opt::DEFAULT_PIPELINE
        .iter()
        .copied()
        .filter(|p| !matches!(*p, "inline-noninterposable" | "inline-cheap-reserve"))
        .collect();
    assert_eq!(calls(&run(source, &off), "f"), 1);
}

#[test]
fn full_revisits_calls_exposed_by_earlier_inline_rounds() {
    // Frozen templates expose successively deeper callees. Two complete rounds
    // still leave the entry calling a helper; the third exposes its constant.
    let mut source = String::new();
    for i in 0..7 {
        let linkage = if i == 0 { "" } else { " local" };
        source.push_str(&format!(
            "func @chain{i}() -> i64{linkage} {{\nblock0:\n v0 = call @chain{}()\n return v0\n}}\n",
            i + 1
        ));
    }
    source.push_str("func @chain7() -> i64 local {\nblock0:\n v0 = iconst.i64 42\n return v0\n}\n");
    let pipeline = keel_opt::DEFAULT_PIPELINE;
    // Find actual round ends so a one-time prefix is not counted twice.
    let round_ends = pipeline
        .iter()
        .enumerate()
        .filter(|(_, p)| **p == "loop-reduce")
        .map(|(i, _)| i + 1);
    for end in round_ends.take(2) {
        assert_eq!(calls(&run(&source, &pipeline[..end]), "chain0"), 1);
    }
    let optimized = run(&source, pipeline);
    assert_eq!(calls(&optimized, "chain0"), 0);
    let entry = &optimized.functions[0];
    assert!(
        entry
            .layout_insts()
            .any(|(_, i)| matches!(entry.inst_data(i), InstData::Iconst { imm: 42, .. }))
    );
}

#[test]
fn callees_without_debug_data_add_no_lexical_scope() {
    let m = run(
        "func @leaf(i32) -> i32 local {\nblock0(v0: i32):\n v1 = iadd v0, v0\n return v1\n}
         func @f(i32) -> i32 {\nblock0(v0: i32):\n v1 = call @leaf(v0)\n return v1\n}",
        &["inline"],
    );
    let f = m.functions.iter().find(|f| f.name == "f").unwrap();
    assert_eq!(calls(&m, "leaf"), 0);
    assert!(f.debug_scopes.is_empty());
}

#[test]
fn remaps_debug_scopes_slots_and_callee_tables() {
    use keel_ir::{
        DebugScope, DebugTypeData, DebugVar, Encoding, EntityRef, Function, InsertPoint, Signature,
        SourceLoc, Type,
    };
    let mut m = Module::default();
    let file = m.add_file("inline.c");
    m.debug_types.push(DebugTypeData::Base {
        name: "int".into(),
        encoding: Encoding::Signed,
        size: 4,
    });
    let mut helper = Function::new("helper", Signature::new(&[Type::I32], &[Type::I32]));
    helper.local = true;
    let block = helper.create_block();
    let arg = helper.append_block_param(block, Type::I32);
    let slot = helper.create_stack_slot(4, 4);
    helper.debug_scopes.push(None);
    helper.debug_vars.push(DebugVar {
        name: "x".into(),
        ty: keel_ir::DebugType::new(0),
        slot,
        indirect: false,
        param: true,
        scope: Some(DebugScope::new(0)),
    });
    // A debugger-visible home survives even when no instruction addresses it.
    let mut optimized_var = helper.debug_vars[0].clone();
    optimized_var.name = "optimized".into();
    optimized_var.slot = helper.create_stack_slot(4, 4);
    optimized_var.param = false;
    helper.debug_vars.push(optimized_var);
    helper.create_stack_slot(16, 8); // No instruction or debugger reference.
    let address = helper.ins(InsertPoint::End(block)).stack_addr(slot);
    helper.ins(InsertPoint::End(block)).store(arg, address);
    let result = helper.ins(InsertPoint::End(block)).load(Type::I32, address);
    let ret = helper.append_inst(block, InstData::Return { args: vec![result] });
    helper.set_inst_loc(
        ret,
        Some(SourceLoc {
            file,
            line: 4,
            col: 2,
            scope: Some(DebugScope::new(0)),
        }),
    );
    let mut caller = Function::new("caller", Signature::new(&[], &[Type::I32]));
    let block = caller.create_block();
    let decl = caller.import_function("helper", helper.sig.clone());
    let value = caller.ins(InsertPoint::End(block)).iconst(Type::I32, 12);
    let call = caller.append_inst(
        block,
        InstData::Call {
            func: decl,
            args: (vec![value]).into(),
        },
    );
    let value = caller.first_result(call);
    caller.append_inst(block, InstData::Return { args: vec![value] });
    m.functions = vec![helper, caller];
    keel_ir::verify_module(&m).unwrap();
    keel_opt::run_passes(&mut m, &["inline"]).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let f = &m.functions[1];
    assert_eq!(f.debug_scopes.len(), 2);
    assert_eq!(f.debug_vars.len(), 2);
    assert_eq!(f.num_stack_slots(), 2);
    assert_ne!(f.debug_vars[0].slot, f.debug_vars[1].slot);
    assert!(!f.debug_vars[0].param);
    assert_eq!(f.debug_vars[0].scope, Some(DebugScope::new(1)));
    let text = m.to_string();
    keel_ir::verify_module(&keel_ir::parse(&text).unwrap()).unwrap();
}

fn large_helper(insts: usize, attrs: &str, callers: usize, sites: usize) -> String {
    let mut s = format!("func @helper(i64) -> i64 {attrs} local {{\nblock0(v0: i64):\n");
    for n in 1..insts {
        s.push_str(&format!("v{n} = iadd v{}, v0\n", n - 1));
    }
    s.push_str(&format!("return v{}\n}}\n", insts - 1));
    for caller in 0..callers {
        s.push_str(&format!(
            "func @f{caller}(i64) -> i64 {{\nblock0(v0: i64):\n"
        ));
        for n in 1..=sites {
            s.push_str(&format!("v{n} = call @helper(v{})\n", n - 1));
        }
        s.push_str(&format!("return v{sites}\n}}\n"));
    }
    s
}

#[test]
fn inline_policies_at_instruction_thresholds() {
    for (insts, attrs, remaining) in [
        (64, "", 0),
        (65, "", 1),
        (128, "inlinehint", 0),
        (129, "inlinehint", 1),
        (129, "alwaysinline", 0),
        (1, "noinline", 1),
        (1, "inlinehint noinline", 1),
        (2048, "alwaysinline", 0),
        (2049, "alwaysinline", 1),
    ] {
        let m = run(&large_helper(insts, attrs, 1, 1), &["inline"]);
        assert_eq!(calls(&m, "f0"), remaining, "{insts} {attrs}");
    }
}

#[test]
fn explicit_requests_report_unsupported_recursion_and_external_sites() {
    for (helper, reason) in [
        (
            "decl @helper(i64) -> i64 alwaysinline\n",
            "no private definition",
        ),
        (
            "func @helper(i64) -> i64 alwaysinline {\nblock0(v0: i64):\n return v0\n}\n",
            "unsupported callee or hard stack bound",
        ),
        (
            "func @helper(i64) -> i64 alwaysinline local {\nblock0(v0: i64):\n v1 = call @helper(v0)\n return v1\n}\n",
            "recursive callee",
        ),
        (
            "func @helper(i64) -> i64 alwaysinline local {\nblock0(v0: i64):\n v1 = intrinsic stack_alloc(v0)\n return v0\n}\n",
            "unsupported callee or hard stack bound",
        ),
    ] {
        let source = format!(
            "{helper}func @f(i64) -> i64 {{\nblock0(v0: i64):\n v1 = call @helper(v0)\n return v1\n}}\n"
        );
        let mut m = keel_ir::parse(&source).unwrap();
        keel_ir::verify_module(&m).unwrap();
        let report = keel_opt::inline_with_report(&mut m);
        keel_ir::verify_module(&m).unwrap();
        assert_eq!(calls(&m, "f"), 1);
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.caller == "f" && s.reason == reason),
            "{report:?}"
        );
    }
    let mut m = keel_ir::parse("func @helper(i64) -> i64 alwaysinline local {\nblock0(v0: i64):\n return v0\n}\nfunc @f(i64) -> i64 returns_twice {\nblock0(v0: i64):\n v1 = call @helper(v0)\n return v1\n}\n").unwrap();
    let report = keel_opt::inline_with_report(&mut m);
    assert_eq!(report.skipped[0].reason, "unsupported caller");
    keel_ir::verify_module(&m).unwrap();
}

#[test]
fn alwaysinline_obeys_the_call_count_but_not_the_module_budget() {
    // Cost 8 is above the call's own cost of 7, so the call-count cap applies.
    let mut m = keel_ir::parse(&large_helper(8, "alwaysinline", 1, 140)).unwrap();
    let report = keel_opt::inline_with_report(&mut m);
    assert_eq!(calls(&m, "f0"), 12);
    assert_eq!(report.skipped.len(), 12);
    assert!(
        report
            .skipped
            .iter()
            .all(|s| s.reason == "hard growth safeguard")
    );
    // 18,288 instructions, more than the module budget of 16,384.
    let mut m = keel_ir::parse(&large_helper(254, "alwaysinline", 9, 8)).unwrap();
    let report = keel_opt::inline_with_report(&mut m);
    keel_ir::verify_module(&m).unwrap();
    for n in 0..9 {
        assert_eq!(calls(&m, &format!("f{n}")), 0);
    }
    assert!(report.skipped.is_empty());
}

#[test]
fn alwaysinline_still_excludes_mutual_recursion_and_tail_sites() {
    let mut m = keel_ir::parse("func @a(i64) -> i64 alwaysinline local {\nblock0(v0: i64):\n v1 = call @b(v0)\n return v1\n}\nfunc @b(i64) -> i64 alwaysinline local {\nblock0(v0: i64):\n v1 = call @a(v0)\n return v1\n}\n").unwrap();
    let report = keel_opt::inline_with_report(&mut m);
    assert!(!report.changed);
    assert_eq!(report.skipped.len(), 2);
    assert!(
        report
            .skipped
            .iter()
            .all(|s| s.reason == "recursive callee")
    );
    let mut m = keel_ir::parse("func @h(i64) -> i64 alwaysinline local {\nblock0(v0: i64):\n return v0\n}\nfunc @f(i64) -> i64 {\nblock0(v0: i64):\n return_call @h(v0)\n}\n").unwrap();
    keel_ir::verify_module(&m).unwrap();
    let report = keel_opt::inline_with_report(&mut m);
    assert_eq!(report.skipped[0].reason, "unsupported call instruction");
    keel_ir::verify_module(&m).unwrap();
}

#[test]
fn block_stack_thresholds_and_hard_stack_budget() {
    for (blocks, attrs, remaining) in [
        (8, "", 0),
        (9, "", 1),
        (16, "inlinehint", 0),
        (17, "inlinehint", 1),
        (17, "alwaysinline", 0),
    ] {
        let mut source = format!("func @h() {attrs} local {{\n");
        for n in 0..blocks {
            source.push_str(&format!("block{n}:\n"));
            if n + 1 < blocks {
                source.push_str(&format!("jump block{}\n", n + 1));
            } else {
                source.push_str("return\n");
            }
        }
        source.push_str("}\nfunc @f() {\nblock0:\n call @h()\n return\n}\n");
        assert_eq!(
            calls(&run(&source, &["inline"]), "f"),
            remaining,
            "{blocks} {attrs}"
        );
    }
    for (size, attrs, remaining) in [
        (512, "", 0),
        (513, "", 2),
        (1024, "inlinehint", 0),
        (1025, "inlinehint", 2),
        (1025, "alwaysinline", 0),
        (32768, "alwaysinline", 0),
        (32769, "alwaysinline", 1),
        (65537, "alwaysinline", 2),
    ] {
        let source = format!(
            "func @h() {attrs} local {{\n ss0 = stack_slot {size}, align 1\nblock0:\n v0 = stack_addr ss0\n return\n}}\nfunc @f() {{\nblock0:\n call @h()\n call @h()\n return\n}}\n"
        );
        assert_eq!(
            calls(&run(&source, &["inline"]), "f"),
            remaining,
            "{size} {attrs}"
        );
    }
}

#[test]
fn cloning_keeps_external_callee_promises_and_indirect_calls() {
    let m = run(
        "decl @external() nounwind noinline\nfunc @h(ptr) alwaysinline local {\nblock0(v0: ptr):\n call @external()\n call_indirect v0() : ()\n return\n}\nfunc @f(ptr) {\nblock0(v0: ptr):\n call @h(v0)\n return\n}\n",
        &["inline"],
    );
    let f = m.functions.iter().find(|f| f.name == "f").unwrap();
    let external = f.callees().find(|(_, d)| d.name == "external").unwrap().1;
    assert!(external.attrs.nounwind && external.attrs.noinline);
    assert!(
        f.layout_insts()
            .any(|(_, i)| matches!(f.inst_data(i), InstData::CallIndirect { .. }))
    );
    keel_ir::verify_module(&keel_ir::parse(&m.to_string()).unwrap()).unwrap();
}

fn detailed_report(source: &str) -> keel_opt::OptimizationReport {
    let mut module = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let mut plain = module.clone();
    keel_opt::run_passes(&mut plain, &["inline"]).unwrap();
    let mut report = keel_opt::OptimizationReport::default();
    keel_opt::run_passes_for_target_with_report(
        &mut module,
        &["inline"],
        keel_opt::VectorTarget::Portable,
        &mut report,
    )
    .unwrap();
    assert_eq!(plain.to_string(), module.to_string());
    keel_ir::verify_module(&module).unwrap();
    report
}

#[test]
fn byval_copy_cost_admits_sites_up_to_unchanged_budgets() {
    for (size, site_count, inlined, reason) in [
        (16, 140, 128, "caller_call_count_budget"),
        (128, 30, 25, "caller_instruction_growth_budget"),
    ] {
        let fields = vec!["i8"; size].join(", ");
        let mut source = format!(
            "func @h(ptr byval {{{fields}}}) local {{\nblock0(v0: ptr):\n return\n}}\nfunc @f(ptr) {{\nblock0(v0: ptr):\n"
        );
        for _ in 0..site_count {
            source.push_str(" call @h(v0)\n");
        }
        source.push_str(" return\n}\n");
        // Also verifies that observation leaves the resulting IR identical.
        let report = detailed_report(&source);
        let sites = &report.invocations[0].inline_sites;
        assert_eq!(sites.len(), site_count);
        assert!(sites[..inlined].iter().all(|s| s.outcome == "inlined"));
        assert!(sites[inlined..].iter().all(|s| s.outcome == reason));
    }
}

// This oracle asks whether a nonempty path returns to its starting vertex.
// It deliberately uses transitive closure rather than SCC traversal.
fn graph_recursion(edges: &[Vec<usize>]) -> Vec<bool> {
    let n = edges.len();
    let mut reach = vec![vec![false; n]; n];
    for (from, tos) in edges.iter().enumerate() {
        for &to in tos {
            reach[from][to] = true;
        }
    }
    for via in 0..n {
        for from in 0..n {
            for to in 0..n {
                reach[from][to] |= reach[from][via] && reach[via][to];
            }
        }
    }
    (0..n).map(|i| reach[i][i]).collect()
}

fn graph_source(edges: &[Vec<usize>], attrs: &[&str]) -> String {
    let mut source = String::new();
    for (from, tos) in edges.iter().enumerate() {
        source.push_str(&format!("func @g{from}() {} {{\nblock0:\n", attrs[from]));
        for to in tos {
            source.push_str(&format!(" call @g{to}()\n"));
        }
        source.push_str(" return\n}\n");
    }
    source.push_str("func @probe() {\nblock0:\n");
    for to in 0..edges.len() {
        source.push_str(&format!(" call @g{to}()\n"));
    }
    source.push_str(" return\n}\n");
    source
}

fn check_graph(edges: &[Vec<usize>], attrs: &[&str]) {
    let report = detailed_report(&graph_source(edges, attrs));
    let recursive = graph_recursion(edges);
    let sites: Vec<_> = report.invocations[0]
        .inline_sites
        .iter()
        .filter(|s| s.caller == "probe")
        .collect();
    assert_eq!(sites.len(), edges.len());
    for (i, site) in sites.iter().enumerate() {
        let expected = if attrs[i].contains("noinline") {
            "noinline"
        } else if recursive[i] {
            "recursive_callee"
        } else if !attrs[i].contains("local") {
            "public_definition"
        } else {
            "inlined"
        };
        assert_eq!(site.callee, format!("g{i}"));
        assert_eq!(site.outcome, expected, "{edges:?}, {attrs:?}");
    }
}

#[test]
fn recursion_matches_independent_reachability_on_generated_graphs() {
    // Exhaust all directed graphs on three vertices (including self edges).
    for bits in 0..1u32 << 9 {
        let edges: Vec<Vec<_>> = (0..3)
            .map(|from| {
                (0..3)
                    .filter(|to| bits & (1 << (from * 3 + to)) != 0)
                    .collect()
            })
            .collect();
        check_graph(&edges, &["alwaysinline local"; 3]);
    }
    // Larger deterministic graphs exercise shared suffixes and disconnected SCCs.
    let mut seed = 0x4b65_656cu32;
    for _ in 0..48 {
        let edges: Vec<Vec<_>> = (0..9)
            .map(|_| {
                (0..9)
                    .filter(|_| {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        seed >> 28 == 0
                    })
                    .collect()
            })
            .collect();
        check_graph(&edges, &["local"; 9]);
    }
}

#[test]
fn recursion_includes_ineligible_intermediates_but_not_incoming_callers() {
    // Diamond/shared suffix, incoming acyclic caller, two-node cycle, self
    // cycle and disconnected leaf. Duplicate edges must not affect membership.
    let edges = vec![
        vec![1, 2, 1],
        vec![3],
        vec![3],
        vec![4],
        vec![3],
        vec![5],
        vec![],
    ];
    for intermediate in ["noinline local", "", "local"] {
        check_graph(
            &edges,
            &[
                "local",
                "local",
                "local",
                "alwaysinline local",
                intermediate,
                "local",
                "local",
            ],
        );
    }
    check_graph(&[vec![1, 2], vec![3], vec![3], vec![]], &["local"; 4]);
}

#[test]
fn an_out_of_line_panic_path_is_not_recursion() {
    for (attrs, expected) in [
        ("noinline noreturn local", "inlined"),
        ("noinline local", "recursive_callee"),
        ("noreturn local", "recursive_callee"),
    ] {
        let source = format!(
            "func @get() alwaysinline local {{\nblock0:\n call @fail()\n trap\n}}\nfunc @fail() {attrs} {{\nblock0:\n call @get()\n trap\n}}\nfunc @probe() {{\nblock0:\n call @get()\n return\n}}"
        );
        let report = detailed_report(&source);
        let site = report.invocations[0]
            .inline_sites
            .iter()
            .find(|s| s.caller == "probe")
            .unwrap();
        assert_eq!(site.outcome, expected, "{attrs}");
    }
}

#[test]
fn recursion_membership_includes_tail_and_invoke_edges() {
    for (body, attrs, extra) in [
        (" return_call @a()\n", "local", ""),
        (
            " invoke @a(), block1, block2\nblock1:\n return\nblock2:\n v0, v1 = landingpad cleanup\n trap\n",
            "local personality @personality",
            "decl @personality()\n",
        ),
    ] {
        let source = format!(
            "{extra}func @a() alwaysinline local {{\nblock0:\n call @b()\n return\n}}\nfunc @b() {attrs} {{\nblock0:\n{body}}}\nfunc @probe() {{\nblock0:\n call @a()\n return\n}}"
        );
        let report = detailed_report(&source);
        let site = report.invocations[0]
            .inline_sites
            .iter()
            .find(|s| s.caller == "probe")
            .unwrap();
        assert_eq!(site.outcome, "recursive_callee");
    }
}

#[test]
fn long_acyclic_chain_uses_frozen_templates() {
    let n = 2048;
    let edges: Vec<Vec<_>> = (0..n)
        .map(|i| if i + 1 < n { vec![i + 1] } else { vec![] })
        .collect();
    // Public definitions prevent cloning, while still requiring recursion
    // analysis. This keeps the test focused on traversing a deep call graph.
    let report = detailed_report(&graph_source(&edges, &vec![""; n]));
    assert!(
        report.invocations[0]
            .inline_sites
            .iter()
            .all(|s| s.outcome == "public_definition")
    );
}

#[test]
fn detailed_reports_identify_each_budget_without_changing_decisions() {
    for (source, reason, skipped) in [
        (large_helper(8, "", 1, 140), "caller_call_count_budget", 12),
        (large_helper(8, "alwaysinline", 1, 140), "caller_call_count_budget", 12),
        (large_helper(64, "", 1, 33), "caller_instruction_growth_budget", 1),
        (large_helper(2049, "alwaysinline", 1, 1), "caller_instruction_growth_budget", 1),
        (large_helper(64, "", 9, 32), "module_instruction_growth_budget", 32),
        ("func @h() alwaysinline local {\n ss0 = stack_slot 32769, align 1\nblock0:\n v0 = stack_addr ss0\n return\n}\nfunc @f() {\nblock0:\n call @h()\n call @h()\n return\n}".into(), "caller_stack_growth_budget", 1),
    ] {
        let report = detailed_report(&source);
        let sites = &report.invocations[0].inline_sites;
        assert_eq!(sites.iter().filter(|s| s.outcome == reason).count(), skipped, "{reason}: {sites:?}");
        assert!(sites.iter().all(|s| s.outcome == "inlined" || s.outcome == reason));
    }
}

#[test]
fn detailed_profitability_and_legality_rejections_are_specific() {
    for (source, expected) in [
        (large_helper(65, "", 1, 1), "profitability_instructions"),
        (large_helper(129, "inlinehint", 1, 1), "profitability_instructions"),
        ("func @helper() local {\n ss0 = stack_slot 513, align 1\nblock0:\n return\n}\nfunc @f() {\nblock0:\n call @helper()\n return\n}".into(), "profitability_stack_declaration_bytes"),
        ("func @helper() alwaysinline local {\n ss0 = stack_slot 65537, align 1\nblock0:\n return\n}\nfunc @f() {\nblock0:\n call @helper()\n return\n}".into(), "callee_hard_stack_declaration_bytes"),
        ("func @helper(i64, ...) -> i64 local {\nblock0(v0: i64):\n return v0\n}\nfunc @f(i64) -> i64 {\nblock0(v0: i64):\n v1 = call @helper(v0)\n return v1\n}".into(), "variadic_callee"),
    ] {
        let report = detailed_report(&source);
        assert_eq!(report.invocations[0].inline_sites.last().unwrap().outcome, expected);
    }
    let mut source = String::from("func @helper() local {\n");
    for n in 0..9 {
        source.push_str(&format!("block{n}:\n"));
        if n < 8 {
            source.push_str(&format!("jump block{}\n", n + 1));
        } else {
            source.push_str("return\n");
        }
    }
    source.push_str("}\nfunc @f() {\nblock0:\n call @helper()\n return\n}");
    assert_eq!(
        detailed_report(&source).invocations[0].inline_sites[0].outcome,
        "profitability_blocks"
    );
}

// Growth is the increase in layout instructions, before any cleanup pass.
// The entry jump replaces the call; return-to-jump rewrites are one-for-one.
#[test]
fn growth_budget_counts_emitted_instructions_at_the_boundary() {
    let source = large_helper(64, "", 1, 33);
    let before = keel_ir::parse(&source).unwrap();
    let m = run(&source, &["inline"]);
    assert_eq!(calls(&m, "f0"), 1);
    assert_eq!(
        m.functions[1].layout_insts().count() - before.functions[1].layout_insts().count(),
        2048,
    );
    // The same limit applies even to an explicit alwaysinline request.
    let m = run(&large_helper(2048, "alwaysinline", 1, 2), &["inline"]);
    assert_eq!(calls(&m, "f0"), 1);
    let m = run(&large_helper(2049, "alwaysinline", 1, 1), &["inline"]);
    assert_eq!(calls(&m, "f0"), 1);
}

#[test]
fn module_growth_budget_remains_bounded_before_cleanup() {
    let source = large_helper(64, "", 9, 32);
    let before = keel_ir::parse(&source).unwrap();
    let before_count: usize = before
        .functions
        .iter()
        .map(|f| f.layout_insts().count())
        .sum();
    let m = run(&source, &["inline"]);
    let after_count: usize = m.functions.iter().map(|f| f.layout_insts().count()).sum();
    assert_eq!(after_count - before_count, 16384);
    for n in 0..8 {
        assert_eq!(calls(&m, &format!("f{n}")), 0);
    }
    assert_eq!(calls(&m, "f8"), 32);
}

#[test]
fn direct_api_aliases_and_restrict_contracts_stay_local_to_the_callee() {
    let mut m = keel_ir::parse("func @h(i64, i64) -> i64 local {\nblock0(v0: i64, v1: i64):\n v2 = iadd v0, v1\n return v2\n}\nfunc @f(i64, i64) -> i64 {\nblock0(v0: i64, v1: i64):\n v2 = call @h(v0, v1)\n return v2\n}").unwrap();
    // Mutate the Function API directly: printing/reparsing would erase aliases.
    let h = &mut m.functions[0];
    let params = h.block_params(h.entry_block().unwrap()).to_vec();
    h.replace_all_uses(params[0], params[1]);
    let add = h.layout_insts().next().unwrap().1;
    h.replace_all_uses(h.first_result(add), params[1]);
    h.remove_inst(add);
    let f = &mut m.functions[1];
    let params = f.block_params(f.entry_block().unwrap()).to_vec();
    f.replace_all_uses(params[0], params[1]);
    keel_ir::verify_module(&m).unwrap();
    assert!(keel_opt::inline_with_report(&mut m).changed);
    keel_ir::verify_module(&m).unwrap();
    assert_eq!(calls(&m, "f"), 0);
    keel_opt::run_passes(&mut m, &["simplify-cfg", "dce"]).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let f = &m.functions[1];
    let ret = f.layout_insts().last().unwrap().1;
    let InstData::Return { args } = f.inst_data(ret) else {
        panic!("missing return")
    };
    assert_eq!(f.resolve(args[0]), f.resolve(params[1]));

    let mut m = keel_ir::parse("func @h(ptr, ptr) local {\nblock0(v0: ptr, v1: ptr):\n v2 = load.i64 v0\n store v2, v1\n return\n}\nfunc @f(ptr, ptr) {\nblock0(v0: ptr, v1: ptr):\n call @h(v0, v1)\n return\n}").unwrap();
    m.functions[0].restrict_params = vec![0];
    keel_ir::verify_module(&m).unwrap();
    assert!(keel_opt::inline_with_report(&mut m).changed);
    keel_ir::verify_module(&m).unwrap();
    assert!(m.functions[1].restrict_params.is_empty());
    assert_eq!(m.functions[0].restrict_params, vec![0]);
}

#[test]
fn quickjs_dup_value_reducer_uses_the_same_bounded_growth() {
    let mut source = include_str!("fixtures/inline-js-dup-value.keel").to_owned();
    source.push_str("func @f(ptr, ptr, ptr) {\nblock0(v0: ptr, v1: ptr, v2: ptr):\n");
    for _ in 0..80 {
        source.push_str(" call @JS_DupValue(v0, v1, v2)\n");
    }
    source.push_str(" return\n}\n");
    let before = keel_ir::parse(&source).unwrap();
    let helper_insts = before.functions[0].layout_insts().count();
    assert_eq!(helper_insts, 20);
    let m = run(&source, &["inline"]);
    // A 16-byte byval snapshot emits 8 instructions. At 28 instructions per
    // expansion, 73 fit; the old 30-instruction estimate admitted only 68.
    assert_eq!(calls(&m, "f"), 7);
    assert_eq!(
        code_size(&m.functions[1]) - code_size(&before.functions[1]),
        2044,
    );
    // Each expansion retains its real byval snapshot, but not the unused
    // declaration in the historical helper inspection fixture.
    assert_eq!(m.functions[1].num_stack_slots(), 73);
    let report = detailed_report(&source);
    let sites = &report.invocations[0].inline_sites;
    assert!(sites[..73].iter().all(|s| s.outcome == "inlined"));
    assert!(
        sites[73..]
            .iter()
            .all(|s| s.outcome == "caller_instruction_growth_budget")
    );
}

#[test]
fn emitted_growth_covers_cfg_shapes_and_multiple_snapshots() {
    for (source, snapshot_ir, omitted_ir) in [
        // Multiple returns and multiple return values keep one jump per return.
        (
            "func @h(i8, i64) -> (i64, i64) local {\nblock0(v0: i8, v1: i64):\n brif v0, block1, block2\nblock1:\n return v1, v1\nblock2:\n return v1, v1\n}\nfunc @f(i8, i64) -> i64 {\nblock0(v0: i8, v1: i64):\n v2, v3 = call @h(v0, v1)\n v4 = iadd v2, v3\n return v4\n}",
            0,
            0,
        ),
        // Loop backedges and block parameters add no instructions of their own.
        (
            "func @h(i8) local {\nblock0(v0: i8):\n jump block1(v0)\nblock1(v1: i8):\n brif v1, block1(v1), block2\nblock2:\n return\n}\nfunc @f(i8) {\nblock0(v0: i8):\n call @h(v0)\n return\n}",
            0,
            0,
        ),
        // The frozen estimate counts unreachable instructions conservatively.
        (
            "func @h() local {\nblock0:\n return\nblock1:\n return\n}\nfunc @f() {\nblock0:\n call @h()\n return\n}",
            0,
            1,
        ),
        // A non-returning helper still leaves only the entry jump as glue.
        (
            "func @h() noreturn local {\nblock0:\n trap\n}\nfunc @f() {\nblock0:\n call @h()\n trap\n}",
            0,
            0,
        ),
        // Every byval parameter gets its own snapshot before callee effects.
        (
            "func @h(ptr byval {i64}, ptr byval {i64}) local {\nblock0(v0: ptr, v1: ptr):\n v2 = load.i64 v0\n store v2, v1\n return\n}\nfunc @f(ptr) {\nblock0(v0: ptr):\n call @h(v0, v0)\n return\n}",
            6,
            0,
        ),
    ] {
        let before = keel_ir::parse(source).unwrap();
        let estimate = before.functions[0].layout_insts().count() + snapshot_ir;
        let m = run(source, &["inline"]);
        assert_eq!(calls(&m, "f"), 0, "{source}");
        assert_eq!(
            code_size(&m.functions[1]) - code_size(&before.functions[1]),
            estimate - omitted_ir,
            "{source}",
        );
    }
}

#[test]
fn inlining_keeps_contracts_on_existing_calls_to_imported_callees() {
    let mut m = keel_ir::parse(
        "decl @ext(ptr) -> i64
func @helper(ptr) -> i64 local {
block0(v0: ptr):
 v1 = call @ext(v0)
 return v1
}
func @f(ptr) -> i64 {
block0(v0: ptr):
 v1 = call @ext(v0)
 v2 = call @helper(v0)
 v3 = iadd v1, v2
 return v3
}",
    )
    .unwrap();
    let contract = keel_ir::CallContract {
        nofree: true,
        nosync: true,
        ..Default::default()
    };
    let f = m.functions.iter_mut().find(|f| f.name == "f").unwrap();
    let call = f
        .layout_insts()
        .map(|(_, i)| i)
        .find(|&i| matches!(f.inst_data(i), InstData::Call { .. }))
        .unwrap();
    f.set_call_contract(call, contract.clone()).unwrap();
    keel_opt::run_passes(&mut m, &["inline"]).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let f = m.functions.iter().find(|f| f.name == "f").unwrap();
    assert_eq!(calls(&m, "f"), 2, "helper inlined, both ext calls remain");
    assert_eq!(f.call_contract(call), Some(&contract));
}
#[test]
fn x86_limits_repeated_expansion_in_recursive_callers() {
    use keel_opt::VectorTarget::{Aarch64Neon, X86Sse2};
    for (target, sites, size, attrs, nested, kept) in [
        (X86Sse2, 8, 24, "", true, true),
        (X86Sse2, 7, 24, "", true, false),
        (X86Sse2, 8, 23, "", true, false),
        (X86Sse2, 8, 24, "", false, false),
        (X86Sse2, 8, 24, "inlinehint", true, false),
        (X86Sse2, 8, 24, "alwaysinline", true, false),
        (Aarch64Neon, 8, 24, "", true, false),
    ] {
        let adds = size - 1 - usize::from(nested);
        let mut source = format!(
            "decl @observe(i64)\nfunc @helper(i64) -> i64 {attrs} local {{\nblock0(v0: i64):\n"
        );
        for i in 0..adds {
            source.push_str(&format!(" v{} = iadd v{i}, v0\n", i + 1));
        }
        if nested {
            source.push_str(&format!(" call @observe(v{adds})\n"));
        }
        source.push_str(&format!(" return v{adds}\n}}\n"));
        for (name, count) in [("rec", sites - 1), ("plain", 1)] {
            source.push_str(&format!("func @{name}(i64) {{\nblock0(v0: i64):\n"));
            for i in 1..=count {
                source.push_str(&format!(" v{i} = call @helper(v0)\n"));
            }
            if name == "rec" {
                source.push_str(" call @rec(v1)\n");
            }
            source.push_str(" return\n}\n");
        }
        let mut module = keel_ir::parse(&source).unwrap();
        keel_opt::run_passes_for_target(&mut module, &["inline-cheap-reserve"], target).unwrap();
        keel_ir::verify_module(&module).unwrap();
        for caller in module.functions.iter().skip(1) {
            let remaining = caller
                .layout_insts()
                .filter(|&(_, i)| match caller.inst_data(i) {
                    InstData::Call { func, .. } => caller.callee(*func).name == "helper",
                    _ => false,
                })
                .count();
            let expected = if caller.name == "rec" && kept {
                sites - 1
            } else {
                0
            };
            assert_eq!(remaining, expected, "{caller}");
        }
    }
}

#[test]
fn recursive_callers_cap_inlined_stack() {
    let sites = |caller: &str, tail: &str| {
        let calls: String = (0..8)
            .map(|n| format!(" v{} = call @h(v0)\n", n + 1))
            .collect();
        format!("func @{caller}(i64) -> i64 {{\nblock0(v0: i64):\n{calls}{tail}\n return v8\n}}\n")
    };
    let s = format!(
        "func @h(i64) -> i64 local {{
 ss0 = stack_slot 400, align 1
block0(v0: i64):
 v1 = stack_addr ss0
 store v0, v1
 v2 = load.i64 v1
 return v2
}}
{}{}",
        sites("rec", " v9 = call @rec(v8)"),
        sites("flat", "")
    );
    let m = run(&s, &["inline"]);
    let frame = |name: &str| {
        let f = m.functions.iter().find(|f| f.name == name).unwrap();
        f.stack_slots().map(|(_, s)| u64::from(s.size)).sum::<u64>()
    };
    // Two 400-byte copies fit in 1024 bytes; a third does not.
    assert_eq!(frame("rec"), 800);
    assert_eq!(calls(&m, "rec"), 7);
    assert_eq!(frame("flat"), 3200);
    assert_eq!(calls(&m, "flat"), 0);
}
#[test]
fn dead_callee_slots_do_not_block_stack_free_inlining_in_recursive_callers() {
    let source = "func @helper(i64) -> i64 local {
 ss0 = stack_slot 32, align 8
block0(v0: i64):
 return v0
}
func @rec(i64) -> i64 {
 ss0 = stack_slot 2048, align 8
block0(v0: i64):
 v1 = stack_addr ss0
 store v0, v1
 v2 = call @helper(v0)
 v3 = call @rec(v2)
 return v3
}";
    let module = run(source, &["inline"]);
    let rec = module.functions.iter().find(|f| f.name == "rec").unwrap();
    assert_eq!(calls(&module, "rec"), 1, "only the recursive call remains");
    assert_eq!(rec.num_stack_slots(), 1, "no dead callee home is cloned");
    assert_eq!(rec.stack_slots().next().unwrap().1.size, 2048);
}

#[test]
fn inlining_clones_referenced_slots_without_dead_declaration_gaps() {
    let source = "func @helper(i64) -> i64 local {
 ss0 = stack_slot 16, align 8
 ss1 = stack_slot 8, align 8
 ss2 = stack_slot 16, align 8
block0(v0: i64):
 v1 = stack_addr ss1
 store v0, v1
 v2 = load.i64 v1
 return v2
}
func @caller(i64) -> i64 {
block0(v0: i64):
 v1 = call @helper(v0)
 v2 = call @helper(v1)
 return v2
}";
    let module = run(source, &["inline"]);
    let caller = module
        .functions
        .iter()
        .find(|f| f.name == "caller")
        .unwrap();
    assert_eq!(calls(&module, "caller"), 0);
    assert_eq!(
        caller.num_stack_slots(),
        2,
        "each inline owns one fresh live home"
    );
    assert!(caller.stack_slots().all(|(_, slot)| slot.size == 8));
}

#[test]
fn callees_no_larger_than_their_call_skip_the_call_count_cap() {
    // One argument and one result: a call costs 5 + 1 + 1 = 7.
    let source = |extra: usize| {
        let body: String = (0..extra)
            .map(|n| format!(" v{} = iadd v{}, v0\n", n + 2, n + 1))
            .collect();
        let calls: String = (0..200)
            .map(|n| format!(" v{} = call @h(v{n})\n", n + 1))
            .collect();
        format!(
            "func @h(i64) -> i64 local {{\nblock0(v0: i64):\n v1 = iadd v0, v0\n{body} return v{}\n}}\nfunc @f(i64) -> i64 {{\nblock0(v0: i64):\n{calls} return v200\n}}",
            extra + 1
        )
    };
    // Cost 7: every site is inlined.
    assert_eq!(calls(&run(&source(5), &["inline"]), "f"), 0);
    // Cost 8: the cap still stops at 128 sites.
    assert_eq!(calls(&run(&source(6), &["inline"]), "f"), 72);
}
#[test]
fn asm_callees_inline_unless_their_labels_would_repeat() {
    for (template, inlined) in [
        ("1:\\n\\tadd %0, %0, %1", true),
        ("lbl_%=: add %0, %0, %1", true),
        ("lbl: add %0, %0, %1", false),
    ] {
        let m = run(
            &format!(
                "func @add(i64, i64) -> i64 local {{
block0(v0: i64, v1: i64):
 v2 = asm \"{template}\", \"=r,0,r\"(v0, v1) -> i64
 return v2
}}
func @test(i64, i64) -> i64 {{
block0(v0: i64, v1: i64):
 v2 = call @add(v0, v1)
 v3 = call @add(v2, v1)
 return v3
}}"
            ),
            &["inline"],
        );
        assert_eq!(calls(&m, "test"), if inlined { 0 } else { 2 }, "{template}");
    }
}

/// Each used callee slot gets one lifetime per inlined call: a start before
/// its first write and an end where the call returned. The interpreter then
/// traps on any access outside those lifetimes.
#[test]
fn inlined_slots_live_from_the_call_to_its_return() {
    let source = "decl @use(ptr)
func @h(i64) -> i64 local {
 ss0 = stack_slot 8, align 8
block0(v0: i64):
 v1 = stack_addr ss0
 store v0, v1
 v2 = load.i64 v1
 return v2
}
func @marked(i64) -> i64 local {
 ss0 = stack_slot 8, align 8
block0(v0: i64):
 v1 = stack_addr ss0
 intrinsic lifetime_start(v1)
 store v0, v1
 v2 = load.i64 v1
 intrinsic lifetime_end(v1)
 return v2
}
func @late(i64, i8) -> i64 local {
 ss0 = stack_slot 8, align 8
block0(v0: i64, v5: i8):
 brif v5, block1, block2
block1:
 v1 = stack_addr ss0
 store v0, v1
 v2 = load.i64 v1
 return v2
block2:
 return v0
}
func @f(i64) -> i64 {
block0(v0: i64):
 v1 = call @h(v0)
 v2 = call @h(v1)
 v3 = call @marked(v2)
 v4 = iadd v1, v3
 return v4
}
func @g(i64, i8) -> i64 {
block0(v0: i64, v2: i8):
 v1 = call @late(v0, v2)
 return v1
}";
    let m = run(source, &["inline"]);
    let f = m.functions.iter().find(|f| f.name == "f").unwrap();
    assert_eq!(calls(&m, "f"), 0);
    let count = |f: &keel_ir::Function, id| {
        f.layout_insts()
            .filter(
                |&(_, i)| matches!(f.inst_data(i), InstData::Intrinsic { id: x, .. } if *x == id),
            )
            .count()
    };
    // Two copies of @h get a pair each; @marked keeps its own pair.
    assert_eq!(count(f, keel_ir::Intrinsic::LifetimeStart), 3);
    assert_eq!(count(f, keel_ir::Intrinsic::LifetimeEnd), 3);
    // @late addresses its slot only after a branch, so the start goes before
    // the jump into the copy, with an address of its own.
    let g = m.functions.iter().find(|f| f.name == "g").unwrap();
    let entry = g.entry_block().unwrap();
    let starts: Vec<_> = g
        .layout_insts()
        .filter(|&(_, i)| g.inst_data(i).is_lifetime_marker())
        .map(|(b, _)| b == entry)
        .collect();
    assert_eq!(starts, [true, false], "{g}");
    let mut interp = keel_ir_interp::Interpreter::new(&m);
    use keel_ir_interp::{Outcome, Val};
    assert_eq!(
        interp.call("f", &[Val::I64(5)]),
        Outcome::Return(vec![Val::I64(10)])
    );
    for flag in [0, 1] {
        assert_eq!(
            interp.call("g", &[Val::I64(3), Val::I8(flag)]),
            Outcome::Return(vec![Val::I64(3)])
        );
    }
}

#[test]
fn x86_no_sse_and_x86_no_x87_mismatches_block_inlining_and_specialization() {
    for attr in ["x86_no_sse", "x86_no_x87"] {
        for (callee_attr, caller_attr) in [(attr, ""), ("", attr)] {
            // Schedule & specialization gate (constant arg triggers specialize::Cache).
            let src = format!(
                "func @h(i64) -> i64 {callee_attr} local {{
block0(v0: i64):
 v1 = iadd v0, v0
 return v1
}}
func @f() -> i64 {caller_attr} {{
block0:
 v0 = iconst.i64 7
 v1 = call @h(v0)
 return v1
}}"
            );
            let m = run(&src, &["inline"]);
            assert_eq!(calls(&m, "f"), 1, "schedule {callee_attr}/{caller_attr}");

            // Required inliner gate must fail cleanly on mismatch.
            let req = src.replace(" local {", " alwaysinline local {");
            let mut m = keel_ir::parse(&req).unwrap();
            keel_ir::verify_module(&m).unwrap();
            let err = keel_opt::required_inline_asm(&mut m).unwrap_err();
            assert!(
                err.contains("x86 FP/SIMD ABI mismatch"),
                "{callee_attr}/{caller_attr}: {err}"
            );
        }

        // Matching attributes still inline normally.
        let matching = format!(
            "func @h(i64) -> i64 {attr} local {{
block0(v0: i64):
 v1 = iadd v0, v0
 return v1
}}
func @f() -> i64 {attr} {{
block0:
 v0 = iconst.i64 7
 v1 = call @h(v0)
 return v1
}}"
        );
        let m = run(&matching, &["inline"]);
        assert_eq!(calls(&m, "f"), 0, "matching {attr}");
    }
}

/// Two units' views of `helper` and `large`: bodies that only the inliner may
/// read, and that another unit emits.
fn inline_only_module() -> keel_ir::Module {
    let mut module = keel_ir::parse(
        "func @helper(i64) -> i64 noninterposable hidden {
block0(v0: i64):
    v1 = iconst.i64 3
    v2 = imul v0, v1
    return v2
}
func @large(i64, i64) -> i64 noninterposable noinline hidden {
block0(v0: i64, v1: i64):
    v2 = iadd v0, v1
    return v2
}
func @caller(i64) -> i64 {
block0(v0: i64):
    v1 = call @helper(v0)
    v2 = iconst.i64 7
    v3 = call @large(v1, v2)
    return v3
}
func @address() -> ptr {
block0:
    v0 = symbol_addr @helper
    return v0
}
",
    )
    .unwrap();
    for name in ["helper", "large"] {
        let f = module.functions.iter_mut().find(|f| f.name == name);
        f.unwrap().unit_role = keel_ir::UnitRole::InlineOnly;
    }
    module
}

#[test]
fn inline_only_bodies_inline_and_leave_declarations() {
    let mut module = inline_only_module();
    keel_opt::run_passes(&mut module, keel_opt::DEFAULT_PIPELINE).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let names: Vec<_> = module.functions.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["caller", "address"]);
    let text = module.to_string();
    assert!(!text.contains("call @helper"), "{text}");
    // The literal argument is common to every call in this unit only.
    assert!(text.contains("call @large"), "{text}");
    assert!(text.contains("symbol_addr @helper"), "{text}");
    for name in ["helper", "large"] {
        let decl = module.decls.iter().find(|d| d.name == name).unwrap();
        assert!(decl.attrs.noninterposable);
    }
}

#[test]
fn passes_keep_the_body_and_signature_of_inline_only_functions() {
    let mut module = inline_only_module();
    let before = module.functions[1].to_string();
    let passes = [
        "constant-args",
        "constant-returns",
        "private-aggregate-cleanup",
        "internal-fast-calls",
        "tail-calls",
        "call-load-reuse",
    ];
    keel_opt::run_passes(&mut module, &passes).unwrap();
    assert_eq!(module.functions[1].to_string(), before);
}
