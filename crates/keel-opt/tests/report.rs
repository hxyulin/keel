use keel_ir::{Function, InstData, Module};
use keel_opt::{OptimizationReport, Pass, VectorTarget};

fn observed(source: &str, passes: &[&str]) -> (Module, OptimizationReport) {
    let mut plain = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&plain).unwrap();
    let mut instrumented = plain.clone();
    keel_opt::run_passes_for_target(&mut plain, passes, VectorTarget::Portable).unwrap();
    let mut report = OptimizationReport::default();
    keel_opt::run_passes_for_target_with_report(
        &mut instrumented,
        passes,
        VectorTarget::Portable,
        &mut report,
    )
    .unwrap();
    assert_eq!(plain.to_string(), instrumented.to_string());
    keel_ir::verify_module(&instrumented).unwrap();
    (instrumented, report)
}
fn caller(helper: &str) -> String {
    format!("{helper}\nfunc @f(i64) -> i64 {{\nblock0(v0: i64):\n v1 = call @h(v0)\n return v1\n}}")
}
#[test]
fn direct_sites_record_actual_outcomes_and_categories() {
    for attrs in ["", "alwaysinline"] {
        for (helper, expected) in [
            (
                format!("func @h(i64) -> i64 {attrs} local {{\nblock0(v0: i64):\n return v0\n}}"),
                "inlined",
            ),
            (
                format!("func @h(i64) -> i64 {attrs} {{\nblock0(v0: i64):\n return v0\n}}"),
                "public_definition",
            ),
            (
                format!(
                    "func @h(i64) -> i64 {attrs} noinline local {{\nblock0(v0: i64):\n return v0\n}}"
                ),
                "noinline",
            ),
            (format!("decl @h(i64) -> i64 {attrs}"), "no_definition"),
            (
                format!(
                    "func @h(i64) -> i64 {attrs} local {{\nblock0(v0: i64):\n v1 = call @h(v0)\n return v1\n}}"
                ),
                "recursive_callee",
            ),
            (
                format!(
                    "func @h(i64) -> i64 {attrs} local {{\nblock0(v0: i64):\n v1 = intrinsic stack_alloc(v0)\n return v0\n}}"
                ),
                "unsupported_callee_intrinsic",
            ),
        ] {
            // Conflicting alwaysinline/noinline attributes are invalid IR.
            if !attrs.is_empty() && expected == "noinline" {
                continue;
            }
            let (_, report) = observed(&caller(&helper), &["inline"]);
            let p = &report.invocations[0];
            assert_eq!(p.function, None);
            assert_eq!(p.changed, expected == "inlined");
            let site = p.inline_sites.iter().find(|s| s.caller == "f").unwrap();
            assert_eq!(site.outcome, expected);
            assert_eq!(
                site.category,
                if attrs.is_empty() {
                    "ordinary"
                } else {
                    "alwaysinline"
                }
            );
        }
    }
}

struct Noop;
impl Pass for Noop {
    fn name(&self) -> &'static str {
        "noop"
    }
    fn description(&self) -> &'static str {
        "test canonical entry"
    }
    fn requires_canonical_form(&self) -> bool {
        true
    }
    fn run(&self, _: &mut Function, _: &keel_opt::OptimizationContext) -> bool {
        false
    }
}
#[test]
fn changed_false_is_separate_from_canonical_restoration() {
    let mut module = keel_ir::parse("func @f(i64, i64) -> i64 {\n ss0 = stack_slot 17, align 8\nblock0(v0: i64, v1: i64):\n v2 = iadd v1, v0\n return v2\n}").unwrap();
    let mut plain = module.clone();
    keel_opt::run_pipeline(&mut plain, &[&Noop, &Noop]).unwrap();
    let mut report = OptimizationReport::default();
    keel_opt::Pipeline::new(&[&Noop, &Noop])
        .context(VectorTarget::X86Sse2.into())
        .report(&mut report)
        .run(&mut module)
        .unwrap();
    assert_eq!(plain.to_string(), module.to_string());
    let p = &report.invocations[0];
    assert!(!p.changed);
    assert_eq!(p.restoration_changed, Some(true));
    assert_eq!(p.before, p.after);
    assert_eq!(p.before.instructions, 2);
    assert_eq!(p.before.block_parameters, 2);
    assert_eq!(p.before.stack_declarations, 1);
    assert_eq!(p.before.stack_declaration_bytes, 17);
    assert_eq!(p.target, VectorTarget::X86Sse2);
    assert_eq!(report.invocations[1].pipeline_index, 1);
    assert_eq!(report.invocations[1].restoration_changed, None);
    assert_eq!(report.invocations[1].restoration_ns, 0);
    let json = report.to_json();
    assert!(json.starts_with("{\"schema_version\":2,\"invocations\":["));
    assert!(json.contains("\"target\":\"x86-sse2\""));
    assert!(!json.contains("frame_bytes"));
}

struct Break;
impl Pass for Break {
    fn name(&self) -> &'static str {
        "break"
    }
    fn description(&self) -> &'static str {
        "test verification failure"
    }
    fn run(&self, f: &mut Function, _: &keel_opt::OptimizationContext) -> bool {
        let inst = f.layout_insts().last().unwrap().1;
        f.remove_inst(inst);
        true
    }
}
#[test]
fn errors_match_and_stop_pipeline_without_extra_passes() {
    let source = "func @f() {\nblock0:\n return\n}";
    let mut plain = keel_ir::parse(source).unwrap();
    let mut observed = plain.clone();
    let mut report = OptimizationReport::default();
    let options = keel_opt::OptimizeOptions {
        verification: keel_opt::VerificationPolicy::Enabled,
        ..Default::default()
    };
    let expected = keel_opt::Pipeline::new(&[&Break, &Noop])
        .options(options.clone())
        .run(&mut plain)
        .unwrap_err();
    let error = keel_opt::Pipeline::new(&[&Break, &Noop])
        .options(options)
        .report(&mut report)
        .run(&mut observed)
        .unwrap_err();
    assert_eq!(expected.to_string(), error.to_string());
    assert_eq!(report.invocations.len(), 1);
    assert!(report.invocations[0].changed);
    assert!(report.invocations[0].after.instructions < report.invocations[0].before.instructions);
    let mut unknown = OptimizationReport::default();
    assert!(
        keel_opt::run_passes_for_target_with_report(
            &mut observed,
            &["missing"],
            VectorTarget::Portable,
            &mut unknown
        )
        .is_err()
    );
    assert!(unknown.invocations.is_empty());
}

#[test]
fn signature_and_caller_restrictions_are_site_decisions() {
    let source = caller("func @h(i64) -> i64 local {\nblock0(v0: i64):\n return v0\n}");
    for (restriction, expected) in [
        (0, "abi_signature_mismatch"),
        (1, "returns_twice_caller"),
        // A personality alone does not restrict the caller.
        (2, "inlined"),
        (3, "unsupported_call_instruction"),
    ] {
        let mut module = keel_ir::parse(&source).unwrap();
        let f = &mut module.functions[1];
        match restriction {
            0 => {
                let r = f.callees().next().unwrap().0;
                f.callee_mut(r).sig.returns_twice = true;
            }
            1 => f.sig.returns_twice = true,
            2 => f.personality = Some("personality".into()),
            _ => {
                let call = f
                    .layout_insts()
                    .find(|(_, i)| matches!(f.inst_data(*i), InstData::Call { .. }))
                    .unwrap()
                    .1;
                let InstData::Call { func, args } = f.inst_data(call).clone() else {
                    unreachable!()
                };
                *f.inst_data_mut(call) = InstData::ReturnCall { func, args: (args) };
            }
        }
        // Exercise decisions directly: a deliberately mismatched ABI or replaced
        // tail call need not constitute valid whole-module input for verification.
        let mut report = OptimizationReport::default();
        keel_opt::Pipeline::named(&["inline"])
            .unwrap()
            .options(keel_opt::OptimizeOptions {
                verification: keel_opt::VerificationPolicy::Disabled,
                ..Default::default()
            })
            .report(&mut report)
            .run(&mut module)
            .unwrap();
        assert_eq!(report.invocations[0].inline_sites[0].outcome, expected);
    }
}

#[test]
fn schema_order_is_repeatable_when_timings_are_removed() {
    let source = caller("func @h(i64) -> i64 local {\nblock0(v0: i64):\n return v0\n}");
    let normalize = |mut report: OptimizationReport| {
        for p in &mut report.invocations {
            p.pass_ns = 0;
            p.verification_ns = 0;
            p.restoration_ns = 0;
            p.restoration_verification_ns = 0;
        }
        report.to_json()
    };
    let pipeline = &["inline", "instcombine", "dce", "inline"];
    assert_eq!(
        normalize(observed(&source, pipeline).1),
        normalize(observed(&source, pipeline).1)
    );
}

#[test]
fn selective_stack_cfg_is_one_composite_observation_for_every_target() {
    let source = "decl @yes() -> i64
func @f() -> i64 {
 ss0 = stack_slot 1, align 1
block0:
 v0 = stack_addr ss0
 v1 = iconst.i8 1
 store v1, v0
 v2 = load.i8 v0
 brif v2, block1, block2
block1:
 v3 = call @yes()
 return v3
block2:
 trap
}";
    for target in [
        VectorTarget::Portable,
        VectorTarget::X86Sse2,
        VectorTarget::Aarch64Neon,
    ] {
        for names in [
            &["stack-forward", "stack-forward"][..],
            keel_opt::OptimizationTier::Full.pipeline(),
        ] {
            let mut plain = keel_ir::parse(source).unwrap();
            keel_ir::verify_module(&plain).unwrap();
            let mut instrumented = plain.clone();
            keel_opt::run_passes_for_target(&mut plain, names, target).unwrap();
            let mut report = OptimizationReport::default();
            keel_opt::run_passes_for_target_with_report(
                &mut instrumented,
                names,
                target,
                &mut report,
            )
            .unwrap();
            keel_ir::verify_module(&instrumented).unwrap();
            assert_eq!(plain.to_string(), instrumented.to_string());
            assert_eq!(report.invocations.len(), names.len());
            for (index, p) in report.invocations.iter().enumerate() {
                assert_eq!(p.pipeline_index, index);
                assert_eq!(p.pass, names[index]);
                assert_eq!(p.target, target);
            }
            let mut sf = report
                .invocations
                .iter()
                .filter(|p| p.pass == "stack-forward");
            let first = sf.next().unwrap();
            assert_eq!(first.function.as_deref(), Some("f"));
            assert!(first.changed);
            assert_eq!(first.before.blocks, 3);
            assert_eq!(first.after.blocks, 3);
            assert!(first.after.instructions < first.before.instructions);
            assert_eq!(first.restoration_changed, None);
            for later in sf {
                assert!(!later.changed);
                assert_eq!(later.before, later.after);
            }
            assert_eq!(
                report
                    .invocations
                    .iter()
                    .filter(|p| p.pass == "simplify-cfg")
                    .count(),
                names.iter().filter(|&&name| name == "simplify-cfg").count()
            );
        }
    }
}

// Configured instances share a display name, but not their no-change cache.
#[test]
fn deterministic_cache_distinguishes_configured_pass_instances() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Rewrite {
        from: i64,
        to: i64,
        calls: AtomicUsize,
    }
    impl Pass for Rewrite {
        fn name(&self) -> &'static str {
            "configured-rewrite"
        }
        fn description(&self) -> &'static str {
            "rewrite a configured integer"
        }
        fn deterministic(&self) -> bool {
            true
        }
        fn run(&self, f: &mut Function, _: &keel_opt::OptimizationContext) -> bool {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let insts: Vec<_> = f.layout_insts().map(|(_, i)| i).collect();
            let mut changed = false;
            for inst in insts {
                if let InstData::Iconst { imm, .. } = f.inst_data_mut(inst)
                    && *imm == self.from
                {
                    *imm = self.to;
                    changed = true;
                }
            }
            changed
        }
    }
    for (observed, scoped) in [(false, false), (true, false), (false, true), (true, true)] {
        let a = Rewrite {
            from: 999,
            to: 1000,
            calls: AtomicUsize::new(0),
        };
        let b = Rewrite {
            from: 42,
            to: 43,
            calls: AtomicUsize::new(0),
        };
        let mut module =
            keel_ir::parse("func @f() -> i64 {\nblock0:\n v0 = iconst.i64 42\n return v0\n}\n")
                .unwrap();
        if scoped {
            module.functions.push(
                keel_ir::parse("func @off() optnone {\nblock0:\n return\n}\n")
                    .unwrap()
                    .functions
                    .remove(0),
            );
        }
        let passes: &[&dyn Pass] = &[&a, &a, &b];
        if observed {
            let mut report = OptimizationReport::default();
            keel_opt::Pipeline::new(passes)
                .report(&mut report)
                .run(&mut module)
                .unwrap();
            let skipped = &report.invocations[1];
            assert!(!skipped.changed);
            assert_eq!(skipped.before, skipped.after);
            assert_eq!(skipped.pass_ns, 0);
            assert_eq!(skipped.verification_ns, 0);
            assert_eq!(skipped.restoration_ns, 0);
            assert_eq!(skipped.restoration_verification_ns, 0);
            assert_eq!(skipped.restoration_changed, None);
        } else {
            keel_opt::run_pipeline(&mut module, passes).unwrap();
        }
        assert!(
            module.to_string().contains("iconst.i64 43"),
            "observed={observed}: {module}"
        );
        assert_eq!(
            a.calls.load(Ordering::Relaxed),
            1,
            "unchanged repeated instance should stay cached"
        );
        assert_eq!(
            b.calls.load(Ordering::Relaxed),
            1,
            "different configuration must run"
        );
    }
}

#[test]
fn module_changes_and_verification_failures_preserve_plain_report_parity() {
    struct ChangeModule {
        invalidate: bool,
    }
    impl Pass for ChangeModule {
        fn name(&self) -> &'static str {
            "change-module"
        }
        fn description(&self) -> &'static str {
            "test module mutation boundary"
        }
        fn run(&self, _: &mut Function, _: &keel_opt::OptimizationContext) -> bool {
            unreachable!("module hook handles the pass")
        }
        fn run_module(
            &self,
            module: &mut Module,
            _: &mut keel_opt::ModuleContext<'_>,
        ) -> Option<bool> {
            if self.invalidate {
                let f = &mut module.functions[0];
                let terminator = f.layout_insts().last().unwrap().1;
                f.remove_inst(terminator);
            } else {
                module.functions.push(
                    keel_ir::parse("func @added() {\nblock0:\n return\n}\n")
                        .unwrap()
                        .functions
                        .remove(0),
                );
            }
            Some(true)
        }
    }
    for invalidate in [false, true] {
        let pass = ChangeModule { invalidate };
        let mut plain = keel_ir::parse("func @f() {\nblock0:\n return\n}\n").unwrap();
        let mut observed = plain.clone();
        let mut report = OptimizationReport::default();
        let options = keel_opt::OptimizeOptions {
            verification: keel_opt::VerificationPolicy::Enabled,
            ..Default::default()
        };
        let a = keel_opt::Pipeline::new(&[&pass, &Noop])
            .options(options.clone())
            .run(&mut plain);
        let b = keel_opt::Pipeline::new(&[&pass, &Noop])
            .options(options)
            .report(&mut report)
            .run(&mut observed);
        assert_eq!(
            a.as_ref().err().map(ToString::to_string),
            b.as_ref().err().map(ToString::to_string)
        );
        assert_eq!(plain.to_string(), observed.to_string());
        let module_event = &report.invocations[0];
        assert_eq!(module_event.function, None);
        assert!(module_event.changed);
        assert_eq!(module_event.before.functions, 1);
        if invalidate {
            assert!(a.is_err());
            assert_eq!(report.invocations.len(), 1);
            assert_eq!(module_event.after.instructions, 0);
        } else {
            a.unwrap();
            assert_eq!(module_event.after.functions, 2);
            assert_eq!(report.invocations.len(), 3);
            assert_eq!(report.invocations[1].function.as_deref(), Some("f"));
            assert_eq!(report.invocations[2].function.as_deref(), Some("added"));
        }
    }
}

#[test]
fn failed_canonical_restoration_does_not_execute_or_report_the_requested_pass() {
    struct MustNotRun;
    impl Pass for MustNotRun {
        fn name(&self) -> &'static str {
            "must-not-run"
        }
        fn description(&self) -> &'static str {
            "restoration must fail first"
        }
        fn requires_canonical_form(&self) -> bool {
            true
        }
        fn run(&self, _: &mut Function, _: &keel_opt::OptimizationContext) -> bool {
            panic!("requested pass ran after failed restoration")
        }
    }
    // Deliberately bypass input verification to exercise a failing restoration boundary.
    let mut plain = keel_ir::parse("func @f() {\nblock0:\n return\n}\n").unwrap();
    let f = &mut plain.functions[0];
    let terminator = f.layout_insts().last().unwrap().1;
    f.remove_inst(terminator);
    let mut observed = plain.clone();
    let mut report = OptimizationReport::default();
    let options = keel_opt::OptimizeOptions {
        verification: keel_opt::VerificationPolicy::Enabled,
        ..Default::default()
    };
    let a = keel_opt::Pipeline::new(&[&MustNotRun])
        .options(options.clone())
        .run(&mut plain)
        .unwrap_err();
    let b = keel_opt::Pipeline::new(&[&MustNotRun])
        .options(options)
        .report(&mut report)
        .run(&mut observed)
        .unwrap_err();
    assert_eq!(a.to_string(), b.to_string());
    assert!(a.to_string().contains("canonicalize"));
    assert!(report.invocations.is_empty());
    assert_eq!(plain.to_string(), observed.to_string());
}

#[test]
fn instcombine_rule_hits_belong_to_their_invocation() {
    // @f: x + 0, then (x + 0) * 8. @g has nothing to combine.
    let source = "func @f(i64) -> i64 {\nblock0(v0: i64):\n v1 = iconst.i64 0\n v2 = iadd v0, v1\n v3 = iconst.i64 8\n v4 = imul v2, v3\n return v4\n}\n\
                  func @g(i64) -> i64 {\nblock0(v0: i64):\n return v0\n}";
    let (_, report) = observed(source, &["instcombine", "dce", "instcombine"]);
    let rules: Vec<_> = report
        .invocations
        .iter()
        .map(|p| (p.pass, p.function.as_deref().unwrap(), p.rules.clone()))
        .collect();
    assert_eq!(
        rules,
        [
            (
                "instcombine",
                "f",
                vec![("identity-zero", 1), ("power-of-two", 1)]
            ),
            ("instcombine", "g", vec![]),
            ("dce", "f", vec![]),
            ("dce", "g", vec![]),
            ("instcombine", "f", vec![]),
            ("instcombine", "g", vec![]),
        ]
    );
    let json = report.to_json();
    assert!(
        json.contains("\"rules\":{\"identity-zero\":1,\"power-of-two\":1}}"),
        "{json}"
    );
    assert_eq!(json.matches("\"rules\":{}").count(), 5);
}
