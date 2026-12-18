//! Full reserve bounds and fairness, without relying on cleanup or names.
use keel_ir::Module;
use keel_opt::{InlineSite, OptimizationReport};

const PASS: &str = "inline-cheap-reserve";
fn run(source: &str, pass: &str) -> (Module, Vec<InlineSite>) {
    run_for_target(source, pass, keel_opt::VectorTarget::Portable)
}

fn run_for_target(
    source: &str,
    pass: &str,
    target: keel_opt::VectorTarget,
) -> (Module, Vec<InlineSite>) {
    let mut m = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let mut report = OptimizationReport::default();
    keel_opt::run_passes_for_target_with_report(&mut m, &[pass], target, &mut report).unwrap();
    keel_ir::verify_module(&m).unwrap();
    (m, report.invocations.remove(0).inline_sites)
}

#[test]
fn balanced_reserve_retries_small_hinted_helpers_after_ordinary_inlining() {
    let source = saturated()
        + &leaf("larger", 24, "inlinehint local", true)
        + &leaf("smaller", 16, "inlinehint local", true)
        + &leaf("unhinted", 16, "local", true)
        + &caller("first", "larger", 1)
        + &caller("second", "smaller", 1)
        + &caller("third", "unhinted", 1);
    for target in [
        keel_opt::VectorTarget::Aarch64Neon,
        keel_opt::VectorTarget::X86Sse2,
    ] {
        let (_, baseline) = run_for_target(&source, "inline-noninterposable", target);
        let (_, sites) = run_for_target(&source, "inline-balanced-reserve", target);
        assert!(baseline.iter().zip(&sites).all(|(a, b)| {
            (&a.caller, &a.callee, a.site, a.outcome) == (&b.caller, &b.callee, b.site, b.outcome)
        }));
        assert_eq!(
            admitted(&sites)
                .iter()
                .map(|s| s.callee.as_str())
                .collect::<Vec<_>>(),
            ["smaller", "larger"],
        );
    }
    let (_, portable) = run(&source, "inline-balanced-reserve");
    assert!(admitted(&portable).is_empty());
}

#[test]
fn balanced_reserve_keeps_the_call_on_the_recursive_wrapper_slow_edge() {
    let source = "func @wrap(i32) inlinehint local {
 ss0 = stack_slot 16, align 8
block0(v0: i32):
 v1 = iconst.i32 0
 v2 = icmp.ne v0, v1
 brif v2, block1, block2
block1:
 v3 = stack_addr ss0
 call @slow(v0, v3)
 return
block2:
 return
}
func @slow(i32, ptr) noinline local {
block0(v0: i32, v1: ptr):
 call @outer(v0)
 return
}
func @outer(i32) {
 ss0 = stack_slot 1024, align 8
block0(v0: i32):
 call @wrap(v0)
 return
}";
    let (module, sites) = run_for_target(
        source,
        "inline-balanced-reserve",
        keel_opt::VectorTarget::X86Sse2,
    );
    let outer = &module.functions[2];
    assert_eq!(outer.num_stack_slots(), 1);
    assert!(outer.to_string().contains("call @wrap"));
    assert_eq!(
        sites
            .iter()
            .filter(|s| s.caller == "outer")
            .map(|s| s.outcome)
            .collect::<Vec<_>>(),
        ["recursive_caller_stack_budget", "guard_prefix_inlined"],
    );
}
fn leaf(name: &str, cost: usize, attrs: &str, predicate: bool) -> String {
    let mut s = format!("func @{name}() {attrs} {{\nblock0:\n v0 = iconst.i32 0\n");
    if predicate {
        s += " v1 = icmp.eq v0, v0\n";
    }
    for i in (if predicate { 2 } else { 1 })..cost - 1 {
        s += &format!(" v{i} = iconst.i32 {i}\n");
    }
    s + " return\n}\n"
}
fn caller(name: &str, callee: &str, count: usize) -> String {
    format!(
        "func @{name}() {{\nblock0:\n{} return\n}}\n",
        format!(" call @{callee}()\n").repeat(count)
    )
}
fn saturated() -> String {
    let mut s = leaf("constructor", 16, "inlinehint local", false);
    for i in 0..96 {
        s += &caller(&format!("budget{i}"), "constructor", 128);
    }
    s
}
fn count(m: &Module) -> usize {
    m.functions.iter().map(|f| f.layout_insts().count()).sum()
}
fn admitted(sites: &[InlineSite]) -> Vec<&InlineSite> {
    sites
        .iter()
        .filter(|s| s.outcome == "cheap_reserve_inlined")
        .collect()
}

#[test]
fn module_growth_is_exactly_bounded_and_late_callers_get_a_turn() {
    let source = saturated()
        + &leaf("predicate", 32, "local", true)
        + &caller("early", "predicate", 100)
        + &caller("late", "predicate", 1)
        + &caller("middle", "predicate", 100);
    let before = keel_ir::parse(&source).unwrap();
    let (baseline, _) = run(&source, "inline-noninterposable");
    let (m, sites) = run(&source, PASS);
    let reserve = admitted(&sites);
    assert_eq!(reserve.len(), 128);
    assert_eq!(reserve[0].caller, "early");
    assert_eq!(reserve[1].caller, "late");
    assert!(
        reserve
            .iter()
            .all(|s| s.experimental_net_growth == Some(32))
    );
    assert_eq!(count(&baseline) - count(&before), 16_384);
    assert_eq!(count(&m) - count(&before), 196_608 + 4096);
    assert_eq!(
        sites
            .iter()
            .filter(|s| s.callee == "constructor" && s.outcome != "inlined")
            .count(),
        0
    );
}

#[test]
fn balanced_merged_inputs_scale_the_round_budget() {
    let mut source = leaf("helper", 16, "local", false);
    for i in 0..16 {
        source += &caller(&format!("caller{i}"), "helper", 128);
    }
    let pass = "inline-noninterposable";
    let original = keel_ir::parse(&source).unwrap();
    let (split_budget, _) = run(&source, pass);
    let mut merged = original.clone();
    let allowance = 2 * keel_opt::InlineBudget::allowance(&original);
    keel_opt::Pipeline::named(&[pass])
        .unwrap()
        .inline_allowance(allowance)
        .run(&mut merged)
        .unwrap();
    keel_ir::verify_module(&merged).unwrap();
    assert_eq!(count(&split_budget) - count(&original), 16_384);
    assert_eq!(count(&merged) - count(&original), 2 * 16_384);
}

#[test]
fn full_merged_round_leaves_room_for_guards() {
    let source = saturated()
        + "func @guard(i32) local {
block0(v0: i32):
 v1 = iconst.i32 0
 v2 = icmp.ne v0, v1
 brif v2, block1, block2
block1:
 call @guard(v1)
 jump block2
block2:
 return
}
func @run(i32) {
block0(v0: i32):
 call @guard(v0)
 return
}";
    let mut module = keel_ir::parse(&source).unwrap();
    let allowance = keel_opt::InlineBudget::allowance(&module);
    let mut report = OptimizationReport::default();
    keel_opt::Pipeline::named(&[PASS, "inline-guards"])
        .unwrap()
        .inline_allowance(allowance)
        .report(&mut report)
        .run(&mut module)
        .unwrap();
    keel_ir::verify_module(&module).unwrap();
    assert!(report.invocations[0].inline_sites.iter().any(|site| {
        site.callee == "constructor" && site.outcome == "module_instruction_growth_budget"
    }));
    assert!(
        report.invocations[1]
            .inline_sites
            .iter()
            .any(|site| site.caller == "run" && site.outcome == "guard_prefix_inlined")
    );
}

#[test]
fn module_site_count_is_a_separate_exact_bound() {
    // Six instructions: more than the call, so each site grows the module.
    let mut source = saturated() + &leaf("predicate", 6, "local", true);
    for i in 0..257 {
        source += &caller(&format!("late{i}"), "predicate", 1);
    }
    let (_, sites) = run(&source, PASS);
    assert_eq!(admitted(&sites).len(), 256);
    assert_eq!(
        sites
            .iter()
            .find(|s| s.caller == "late256")
            .unwrap()
            .outcome,
        "module_instruction_growth_budget"
    );
}

#[test]
fn reserve_has_no_caller_growth_count_or_stack_exemption() {
    for (cost, calls, reason) in [
        (16, 128, "caller_call_count_budget"),
        (32, 64, "caller_instruction_growth_budget"),
    ] {
        // A 6-instruction predicate costs more than its call, so the
        // call-count cap applies to it.
        let source = leaf("constructor", cost, "alwaysinline local", false)
            + &leaf("predicate", 6, "local", true)
            + &caller("caller", "constructor", calls)
                .replace(" return\n}", " call @predicate()\n return\n}");
        let (_, sites) = run(&source, PASS);
        assert_eq!(sites.last().unwrap().outcome, reason);
        assert!(admitted(&sites).is_empty());
    }
    // Stack ledger is independent of instruction growth: 64 * 1024 bytes.
    let source = leaf("stack", 3, "alwaysinline local", false)
        .replace("block0:", " ss0 = stack_slot 1024, align 8\nblock0:")
        .replace(" v1 = iconst.i32 1", " v1 = stack_addr ss0")
        + &leaf("predicate", 3, "local", true)
            .replace("block0:", " ss0 = stack_slot 1, align 1\nblock0:")
            .replace(" return", " v2 = stack_addr ss0\n return")
        + &caller("caller", "stack", 64).replace(" return\n}", " call @predicate()\n return\n}");
    let (_, sites) = run(&source, PASS);
    // Count and instruction growth still have room.
    assert_eq!(sites.last().unwrap().outcome, "caller_stack_growth_budget");
    assert!(admitted(&sites).is_empty());
}

#[test]
fn structural_boundary_and_definition_binding_are_required() {
    for (cost, attrs, predicate, expected) in [
        (48, "local", true, true),
        (49, "local", true, false),
        (16, "local", false, false),
        (16, "", true, false),
        (16, "noninterposable", true, true),
        (16, "noinline local", true, false),
    ] {
        let source =
            saturated() + &leaf("helper", cost, attrs, predicate) + &caller("late", "helper", 1);
        assert_eq!(
            !admitted(&run(&source, PASS).1).is_empty(),
            expected,
            "{cost} {attrs} {predicate}"
        );
    }
    for body in [
        "func @helper() local {\nblock0:\n v0 = iconst.i32 0\n v1 = icmp.eq v0, v0\n call @helper()\n return\n}\n",
        "func @helper() local {\nblock0:\n v0 = iconst.i32 0\n v1 = icmp.eq v0, v0\n jump block1\nblock1:\n brif v1, block1, block2\nblock2:\n return\n}\n",
    ] {
        let source = saturated() + body + &caller("late", "helper", 1);
        assert!(admitted(&run(&source, PASS).1).is_empty());
    }
}

#[test]
fn full_uses_the_reserve_and_smaller_tiers_keep_their_pipelines() {
    for tier in [
        keel_opt::OptimizationTier::Fast,
        keel_opt::OptimizationTier::Basic,
    ] {
        assert!(!tier.pipeline().contains(&PASS));
    }
    assert!(keel_opt::OptimizationTier::Full.pipeline().contains(&PASS));
    let source = saturated() + &leaf("helper", 16, "local", true) + &caller("late", "helper", 1);
    assert!(admitted(&run(&source, "inline-noninterposable").1).is_empty());
}

#[test]
fn deferred_clones_resolve_api_aliases_and_keep_definitions() {
    let source = saturated()
        + "func @helper(i64, i64) -> i64 local {\nblock0(v0: i64, v1: i64):\n v2 = icmp.eq v0, v1\n v3 = iadd v0, v1\n v4 = iconst.i64 4\n v5 = iconst.i64 5\n v6 = iconst.i64 6\n v7 = iconst.i64 7\n v8 = iconst.i64 8\n v9 = iconst.i64 9\n v10 = iconst.i64 10\n return v3\n}\nfunc @late(i64, i64) -> i64 {\nblock0(v0: i64, v1: i64):\n v2 = call @helper(v0, v1)\n return v2\n}\n";
    let mut m = keel_ir::parse(&source).unwrap();
    let helper = m.functions.len() - 2;
    let late = helper + 1;
    let h = &mut m.functions[helper];
    let params = h.block_params(h.entry_block().unwrap()).to_vec();
    let add = h.layout_insts().nth(1).unwrap().1;
    h.replace_all_uses(params[0], params[1]);
    h.replace_all_uses(h.first_result(add), params[1]);
    h.remove_inst(add);
    let original = h.to_string();
    let f = &mut m.functions[late];
    let params = f.block_params(f.entry_block().unwrap()).to_vec();
    f.replace_all_uses(params[0], params[1]);
    keel_ir::verify_module(&m).unwrap();
    let mut report = OptimizationReport::default();
    keel_opt::run_passes_for_target_with_report(
        &mut m,
        &[PASS],
        keel_opt::VectorTarget::Portable,
        &mut report,
    )
    .unwrap();
    assert_eq!(admitted(&report.invocations[0].inline_sites).len(), 1);
    assert_eq!(m.functions[helper].to_string(), original);
    keel_opt::run_passes(&mut m, &["simplify-cfg", "dce"]).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let f = &m.functions[late];
    let ret = f.layout_insts().last().unwrap().1;
    let keel_ir::InstData::Return { args } = f.inst_data(ret) else {
        panic!()
    };
    assert_eq!(f.resolve(args[0]), f.resolve(params[1]));
}

#[test]
fn legality_rejections_match_full_even_when_module_is_saturated() {
    for body in [
        "func @helper() local {\nblock0:\n v0 = intrinsic frame_address()\n return\n}\n",
        "func @helper() returns_twice local {\nblock0:\n return\n}\n",
    ] {
        let source = saturated() + body + &caller("late", "helper", 1);
        let (_, ordinary) = run(&source, "inline-noninterposable");
        let (_, candidate) = run(&source, PASS);
        assert_eq!(
            ordinary.last().unwrap().outcome,
            candidate.last().unwrap().outcome
        );
        assert!(admitted(&candidate).is_empty());
    }
}

#[test]
fn full_contracts_only_private_single_use_aggregate_edges_in_a_cycle() {
    let pair = "decl @touch()
func @step(i64) -> (i64, i64) cc(fast) inlinehint local {
block0(v0: i64):
 call @touch()
 v1, v2 = call @walk(v0)
 return v1, v2
}
func @walk(i64) -> (i64, i64) noinline {
block0(v0: i64):
 v1, v2 = call @step(v0)
 return v1, v2
}";
    let slot = "decl @touch()
func @step(ptr sret [4 x i64]) cc(fast) inlinehint local {
block0(v0: ptr):
 call @touch()
 call @walk(v0)
 return
}
func @walk(ptr) noinline {
block0(v0: ptr):
 call @step(v0)
 return
}";
    for target in [
        keel_opt::VectorTarget::Aarch64Neon,
        keel_opt::VectorTarget::X86Sse2,
    ] {
        for source in [pair, slot] {
            let (module, _) = run_for_target(source, PASS, target);
            let walk = module
                .functions
                .iter()
                .find(|f| f.name == "walk")
                .unwrap()
                .to_string();
            assert_eq!(walk.matches("call @touch()").count(), 1, "{walk}");
            assert_eq!(walk.matches("call @walk(").count(), 1, "{walk}");
            assert!(!walk.contains("call @step"), "{walk}");
        }
        for source in [
            pair.replace("inlinehint ", ""),
            pair.replace("cc(fast)", "cc(c)"),
            pair.replace("inlinehint", "noinline"),
            pair.replace(
                " v1, v2 = call @step",
                " v3, v4 = call @step(v0)\n v1, v2 = call @step",
            ),
            format!("module_asm \".set alias, step\"\n{pair}"),
            pair.replace("(i64, i64)", "i64").replace("v1, v2", "v1"),
        ] {
            let (module, _) = run_for_target(&source, PASS, target);
            let walk = module
                .functions
                .iter()
                .find(|f| f.name == "walk")
                .unwrap()
                .to_string();
            assert!(
                walk.contains("call @step") && !walk.contains("call @touch"),
                "{walk}"
            );
        }
    }
}

#[test]
fn snapshot_cost_stack_and_scc_caller_guard_remain_bounded() {
    for (bytes, expected) in [(64, true), (65, false)] {
        let source = saturated()
            + &leaf("helper", 16, "local", true)
                .replace(
                    "block0:",
                    &format!(" ss0 = stack_slot {bytes}, align 1\nblock0:"),
                )
                .replace(" v2 = iconst.i32 2", " v2 = stack_addr ss0")
            + &caller("late", "helper", 1);
        assert_eq!(!admitted(&run(&source, PASS).1).is_empty(), expected);
    }
    // A 16-byte byval snapshot costs 8 IR instructions, which is charged
    // before admission rather than hoping later cleanup removes the copy.
    for (cost, expected) in [(40, true), (41, false)] {
        let helper = leaf("helper", cost, "local", true)
            .replace("@helper()", "@helper(ptr byval [2 x i64])")
            .replace("block0:", "block0(v100: ptr):");
        let source = saturated()
            + &helper
            + "func @late(ptr) {\nblock0(v0: ptr):\n call @helper(v0)\n return\n}\n";
        assert_eq!(!admitted(&run(&source, PASS).1).is_empty(), expected);
    }
    let wrapper = "func @wrap() inlinehint local {\nblock0:\n call @slow()\n return\n}\nfunc @slow() noinline {\nblock0:\n return_call @wrap()\n}\n";
    for (size, expected) in [(8192, "inlined"), (8193, "recursive_wrapper_caller_size")] {
        let mut source = wrapper.to_owned() + "func @large() {\nblock0:\n call @wrap()\n";
        for i in 0..size - 2 {
            source += &format!(" v{i} = iconst.i32 0\n");
        }
        source += " return\n}\n";
        let (_, sites) = run(&source, PASS);
        assert_eq!(
            sites.iter().find(|s| s.caller == "large").unwrap().outcome,
            expected
        );
    }
}

#[test]
fn guarded_hinted_leaves_precede_ordinary_growth_without_expanding_budgets() {
    let helper = "func @value_helper(ptr) inlinehint local {\nblock0(v0: ptr):\n v1 = load.i32 v0\n v2 = iconst.i32 1\n v3 = icmp.ne v1, v2\n brif v3, block1, block2\nblock1:\n v4 = iadd v1, v2\n store v4, v0\n jump block2\nblock2:\n return\n}\n";
    let late = "func @late(ptr) {\nblock0(v0: ptr):\n call @value_helper(v0)\n return\n}\n";
    let source = saturated().replace("inlinehint local", "local") + helper + late;
    let before = keel_ir::parse(&source).unwrap();
    let (_, baseline_sites) = run(&source, "inline-noninterposable");
    assert_eq!(
        baseline_sites.last().unwrap().outcome,
        "module_instruction_growth_budget"
    );
    let (m, sites) = run(&source, PASS);
    assert_eq!(sites.first().unwrap().caller, "late");
    assert_eq!(sites.first().unwrap().outcome, "inlined");
    assert!(count(&m) - count(&before) <= 196_608);
    assert!(admitted(&sites).is_empty());
    let source = helper.to_owned()
        + &late.replace(
            " call @value_helper(v0)\n",
            &" call @value_helper(v0)\n".repeat(129),
        );
    let (_, sites) = run(&source, PASS);
    assert_eq!(sites.last().unwrap().outcome, "caller_call_count_budget");
}

fn run_pipeline(source: &str, passes: &[&str]) -> (Module, OptimizationReport) {
    let mut module = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let mut report = OptimizationReport::default();
    keel_opt::run_passes_for_target_with_report(
        &mut module,
        passes,
        keel_opt::VectorTarget::Portable,
        &mut report,
    )
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    (module, report)
}

#[test]
fn ordinary_full_sites_take_turns_before_module_exhaustion() {
    let source = saturated().replace("inlinehint local", "local")
        + &leaf("late_helper", 16, "local", false)
        + &caller("late_user", "late_helper", 1);
    let (_, sites) = run(&source, PASS);
    let late = sites.iter().position(|s| s.caller == "late_user").unwrap();
    assert_eq!(sites[late].outcome, "inlined");
    assert_eq!(
        late, 96,
        "each earlier caller gets one turn before the late caller"
    );
    assert!(
        sites
            .iter()
            .any(|s| s.outcome == "module_instruction_growth_budget")
    );
}

#[test]
fn full_rounds_share_charges_even_when_cleanup_removes_cloned_ir() {
    // The stores keep the denied callee larger than its call after cleanup.
    let mut sink = "func @sink(ptr) inlinehint local {\nblock0(v0: ptr):\n".to_owned();
    for i in 1..9 {
        sink += &format!(" v{i} = iconst.i64 {i}\n store v{i}, v0\n");
    }
    let source = saturated()
        + &sink
        + " return\n}\nfunc @overflow(ptr) {\nblock0(v0: ptr):\n"
        + &" call @sink(v0)\n".repeat(128)
        + " return\n}\n";
    let (expanded, once) = run_pipeline(&source, &[PASS]);
    let (module, repeated) = run_pipeline(&source, &[PASS, "dce", PASS, "dce", PASS]);
    let first = once.inline_budget.unwrap();
    let budget = repeated.inline_budget.as_ref().unwrap();
    assert_eq!(budget.limit, first.limit);
    assert_eq!(
        budget.used, first.used,
        "cleanup must not refund clone work"
    );
    assert!(budget.used <= budget.limit);
    assert!(
        count(&module) < count(&expanded),
        "the cleanup must actually remove IR in this regression"
    );
    assert!(
        module.functions.iter().any(|f| f
            .layout_insts()
            .any(|(_, i)| matches!(f.inst_data(i), keel_ir::InstData::Call { .. }))),
        "later rounds must leave calls denied by the exhausted shared allowance"
    );
    let unobserved = {
        let mut module = keel_ir::parse(&source).unwrap();
        keel_opt::run_passes(&mut module, &[PASS, "dce", PASS, "dce", PASS]).unwrap();
        module
    };
    assert_eq!(module.to_string(), unobserved.to_string());
    assert!(repeated.to_json().contains("\"inline_budget\""));
}

#[test]
fn full_allowance_uses_entry_ir_not_definition_count_or_later_growth() {
    let source = saturated();
    let (_, baseline) = run_pipeline(&source, &[PASS]);
    let mut padded = source.clone();
    for i in 0..8192 {
        padded += &caller(&format!("empty{i}"), "constructor", 0);
    }
    let (_, empty) = run_pipeline(&padded, &[PASS]);
    assert_eq!(
        baseline.inline_budget.as_ref().unwrap().limit,
        empty.inline_budget.as_ref().unwrap().limit
    );

    // This body is removed by DCE, but its pipeline-entry size remains the basis.
    let mut input = keel_ir::parse(&(source + &leaf("large_input", 2, "noinline", false))).unwrap();
    let large = input
        .functions
        .iter_mut()
        .find(|f| f.name == "large_input")
        .unwrap();
    // Bound per-block cleanup work while exercising a module above the floor.
    for _ in 0..450 {
        let block = large.create_block();
        for i in 0..1000 {
            large
                .ins(keel_ir::InsertPoint::End(block))
                .iconst(keel_ir::Type::I32, i);
        }
        large.ins(keel_ir::InsertPoint::End(block)).return_(&[]);
    }
    let expected = count(&input) / 2;
    let mut report = OptimizationReport::default();
    keel_opt::run_passes_for_target_with_report(
        &mut input,
        &["dce", PASS, PASS],
        keel_opt::VectorTarget::Portable,
        &mut report,
    )
    .unwrap();
    keel_ir::verify_module(&input).unwrap();
    let budget = report.inline_budget.unwrap();
    assert_eq!(budget.limit, expected);
    assert!(budget.limit > 196_608);
    assert!(budget.used <= budget.limit);
}

#[test]
fn inline_limits_replace_the_default_callee_and_caller_sizes() {
    // Ten blocks, past the default of eight.
    let mut callee =
        String::from("func @callee(i32) -> i32 local {\nblock0(v0: i32):\n jump block1\n");
    for block in 1..9 {
        let (v, w) = (block * 2, block * 2 + 1);
        callee += &format!(
            "block{block}:\n v{v} = iconst.i32 {block}\n v{w} = icmp.eq v0, v{v}\n brif v{w}, block9, block{}\n",
            block + 1
        );
    }
    callee += "block9:\n return v0\n}\n";
    let source = callee
        + "func @caller(i32) -> i32 {\nblock0(v0: i32):\n v1 = call @callee(v0)\n v2 = call @callee(v1)\n return v2\n}\n";
    let calls = |limits: keel_opt::InlineLimits| {
        let mut module = keel_ir::parse(&source).unwrap();
        keel_opt::Pipeline::named(&[PASS])
            .unwrap()
            .inline_limits(limits)
            .run(&mut module)
            .unwrap();
        keel_ir::verify_module(&module).unwrap();
        module.to_string().matches("call @callee").count()
    };
    let default = keel_opt::InlineLimits::default();
    assert_eq!(calls(default), 2);
    let larger = keel_opt::InlineLimits {
        callee_blocks: 16,
        ..default
    };
    assert_eq!(calls(larger), 0);
    assert_eq!(
        calls(keel_opt::InlineLimits {
            caller_calls: 1,
            ..larger
        }),
        1
    );
    assert_eq!(
        calls(keel_opt::InlineLimits {
            caller_growth: 30,
            ..larger
        }),
        1
    );
    assert_eq!(
        calls(keel_opt::InlineLimits {
            callee_instructions: 20,
            ..larger
        }),
        2
    );
}

#[test]
fn an_invoke_site_is_charged_for_the_jump_its_continuation_adds() {
    let invoker = |name: &str, callee: &str| {
        format!(
            "func @{name}() personality @personality {{
block0:
 invoke @{callee}(), block1, block2
block1:
 return
block2:
 v0, v1 = landingpad cleanup
 trap
}}
"
        )
    };
    let source = saturated()
        + "decl @personality()\n"
        + &leaf("fits", 47, "local", true)
        + &leaf("over", 48, "local", true)
        + &invoker("invokes_fits", "fits")
        + &invoker("invokes_over", "over")
        + &caller("calls_over", "over", 1);
    let (_, sites) = run(&source, PASS);
    let of = |caller: &str| {
        let site = sites.iter().rev().find(|s| s.caller == caller).unwrap();
        (site.outcome, site.experimental_net_growth)
    };
    assert_eq!(of("invokes_fits"), ("cheap_reserve_inlined", Some(48)));
    assert_eq!(of("calls_over"), ("cheap_reserve_inlined", Some(48)));
    assert_eq!(
        of("invokes_over"),
        ("module_instruction_growth_budget", None)
    );
}
