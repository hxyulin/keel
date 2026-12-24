#[path = "module_cleanup/constant_args.rs"]
mod constant_args;
#[path = "module_cleanup/constant_data.rs"]
mod constant_data;
#[path = "module_cleanup/constant_returns.rs"]
mod constant_returns;
#[path = "module_cleanup/devirtualize.rs"]
mod devirtualize;
#[path = "module_cleanup/outline_cold.rs"]
mod outline_cold;
#[path = "module_cleanup/switch_operand.rs"]
mod switch_operand;

use keel_ir::{Module, parse, verify_module};

#[test]
fn switch_value_tables_preserve_signed_payloads_holes_and_other_edges() {
    use keel_ir_interp::{Interpreter, Val};
    use std::fmt::Write;

    let keys = [-40, -39, -37, -36, -33, 43, 44, 45, 47, 49];
    let payloads = [-17, 2, 0, -128, 127, 16, -2, 4, -71, 39];
    let mut source = String::from(
        "data @.Lkeel.switch.values.0.0 = local const align 1 { i8 6 }\n\
         func @f(i32) -> i32 {\nblock0(v0: i32):\n    switch v0, block1, [46: block2",
    );
    for (i, key) in keys.into_iter().enumerate() {
        write!(source, ", {key}: block{}", i + 10).unwrap();
    }
    source.push_str("]\nblock1:\n    v1 = iconst.i32 -77\n    return v1\nblock2:\n    return v0\n");
    for (i, payload) in payloads.into_iter().enumerate() {
        let n = i + 10;
        writeln!(
            source,
            "block{n}:\n    v{n} = iconst.i32 {payload}\n    jump block99(v{n})"
        )
        .unwrap();
    }
    source.push_str("block99(v99: i32):\n    return v99\n}\n");
    let base = parse(&source).unwrap();
    let mut candidate = base.clone();
    let pass = ["x86-switch-values"];
    keel_opt::run_passes_for_target(&mut candidate, &pass, keel_opt::VectorTarget::X86Sse2)
        .unwrap();
    verify_module(&candidate).unwrap();
    assert_eq!(candidate.data.len(), 3, "{candidate}");
    assert_eq!(candidate.data[0], base.data[0]);
    for input in (-45..=55).chain([i32::MIN, i32::MAX]) {
        let args = [Val::I32(input as u32)];
        assert_eq!(
            Interpreter::new(&candidate).call("f", &args),
            Interpreter::new(&base).call("f", &args),
            "input {input}"
        );
    }
    let once = candidate.to_string();
    keel_opt::run_passes_for_target(&mut candidate, &pass, keel_opt::VectorTarget::X86Sse2)
        .unwrap();
    assert_eq!(candidate.to_string(), once);
}

#[test]
fn switch_value_tables_preserve_packed_stores_and_returns() {
    use keel_ir_interp::{Interpreter, Val};
    use std::fmt::Write;

    let mut source = String::from(
        "func @observe(i32) -> (i32, i32) {\n\
         ss0 = stack_slot 4, align 4\nblock0(v0: i32):\n\
         v1 = stack_addr ss0\n v2 = iconst.i32 -9\n store v2, v1\n\
         v3 = call @classify(v0, v1)\n v4 = load.i32 v1\n return v3, v4\n}\n\
         func @classify(i32, ptr) -> i32 local {\nblock0(v0: i32, v1: ptr):\n switch v0, block1, [",
    );
    let keys = [10, 11, 13, 14, 15, 48, 49, 50, 51, 54];
    for (i, key) in keys.into_iter().enumerate() {
        write!(source, "{key}: block{}, ", i + 10).unwrap();
    }
    source.push_str("12: block2]\nblock1:\n v2 = iconst.i32 6\n return v2\nblock2:\n return v0\n");
    for i in 0..keys.len() {
        let stored = 100 + 2 * i;
        let returned = stored + 1;
        writeln!(
            source,
            "block{}:\n v{stored} = iconst.i32 {}\n store trap_ub v{stored}, v1\n v{returned} = iconst.i32 {}\n return v{returned}",
            i + 10,
            if i == 9 { 15 } else { i },
            if i == 9 { 15 } else { 15 - i },
        ).unwrap();
    }
    source.push_str("}\n");
    let base = parse(&source).unwrap();
    let mut candidate = base.clone();
    keel_opt::run_passes_for_target(
        &mut candidate,
        &["x86-switch-values"],
        keel_opt::VectorTarget::X86Sse2,
    )
    .unwrap();
    verify_module(&candidate).unwrap();
    assert!(!candidate.data.is_empty(), "{candidate}");
    for input in [u32::MAX, 9, 55].into_iter().chain(10..=54) {
        let args = [Val::I32(input)];
        assert_eq!(
            Interpreter::new(&candidate).call("observe", &args),
            Interpreter::new(&base).call("observe", &args),
            "input {input}"
        );
    }
}

#[test]
fn switch_tables_load_constants_and_addresses() {
    use keel_ir_interp::{Interpreter, Val};
    use std::fmt::Write;

    // Two copies of one switch with a hole that takes the default's value, and
    // a switch whose hole leads elsewhere.
    let switch = |name: &str, values: [&str; 6], missing: &str| {
        let mut source = format!(
            "func @{name}(i32, i32) -> i32 {{\nblock0(v0: i32, v1: i32):\n switch v0, block1, ["
        );
        for i in 0..5 {
            write!(source, "{}: block{}, ", [-2, -1, 0, 1, 3][i], i + 2).unwrap();
        }
        source.truncate(source.len() - 2);
        writeln!(source, "]\nblock1:\n v9 = {}\n {missing}", values[5]).unwrap();
        for (i, value) in values[..5].iter().enumerate() {
            let v = i + 10;
            writeln!(
                source,
                "block{}:\n v{v} = {value}\n jump block8(v1, v{v})",
                i + 2
            )
            .unwrap();
        }
        source + "block8(v30: i32, v31: i32):\n v32 = isub v31, v30\n return v32\n}\n"
    };
    let values = [
        "iconst.i32 7",
        "iconst.i32 -1",
        "iconst.i32 70000",
        "iconst.i32 2",
        "iconst.i32 0",
        "iconst.i32 5",
    ];
    let source = switch("f", values, "jump block8(v1, v9)")
        + &switch("g", values, "jump block8(v1, v9)")
        + &switch("h", values, "return v9");
    let base = parse(&source).unwrap();
    let mut candidate = base.clone();
    let pass = ["switch-tables"];
    for target in [
        keel_opt::VectorTarget::X86Sse2,
        keel_opt::VectorTarget::Aarch64Neon,
    ] {
        candidate = base.clone();
        keel_opt::run_passes_for_target(&mut candidate, &pass, target).unwrap();
        verify_module(&candidate).unwrap();
        assert_eq!(candidate.data.len(), 1, "{candidate}");
    }
    let switches = |f: &keel_ir::Function| {
        f.layout_insts()
            .filter(|(_, i)| matches!(f.inst_data(*i), keel_ir::InstData::Switch { .. }))
            .count()
    };
    assert_eq!(
        candidate.functions.iter().map(switches).collect::<Vec<_>>(),
        [0, 0, 1]
    );
    for input in (-4..=5).chain([i32::MIN, i32::MAX]) {
        for name in ["f", "g", "h"] {
            let args = [Val::I32(input as u32), Val::I32(11)];
            assert_eq!(
                Interpreter::new(&candidate).call(name, &args),
                Interpreter::new(&base).call(name, &args),
                "{name} {input}"
            );
        }
    }

    let mut source = String::new();
    for i in 0..5 {
        writeln!(source, "data @s{i} = local const align 1 {{ i8 {i} }}").unwrap();
    }
    source.push_str("func @p(i64) -> ptr {\nblock0(v0: i64):\n switch v0, block9, [0: block1, 1: block2, 2: block3, 3: block4, 4: block5]\n");
    for i in 0..5 {
        writeln!(
            source,
            "block{}:\n v{} = symbol_addr @s{i}\n return v{}",
            i + 1,
            i + 1,
            i + 1
        )
        .unwrap();
    }
    source.push_str("block9:\n v9 = iconst.i64 0\n v10 = inttoptr.ptr v9\n return v10\n}\n");
    let mut module = parse(&source).unwrap();
    keel_opt::run_passes_for_target(&mut module, &pass, keel_opt::VectorTarget::X86Sse2).unwrap();
    verify_module(&module).unwrap();
    let table = module.data.last().unwrap().init.as_ref().unwrap();
    assert_eq!((table.align, table.items.len()), (8, 5), "{module}");
    assert!(
        table
            .items
            .iter()
            .all(|item| matches!(item, keel_ir::DataItem::Ptr { .. }))
    );
}

#[test]
fn outlines_matching_diamonds_and_preserves_call_site_contracts() {
    use keel_ir::{CallContract, InstData, IntegerRange, ValueFacts};

    let template = r#"
func @NAME(ptr) -> i32 {
block0(v0: ptr):
    v1 = load.i32 trap_ub v0
    v2 = iconst.i32 1
    v3 = isub v1, v2
    store trap_ub v3, v0
    v4 = iconst.i32 0
    v5 = icmp.eq v1, v4
    brif v5, block1, block2
block1:
    v6 = call @poll(v0)
    jump block3(v6)
block2:
    v7 = iadd v3, v2
    v8 = and v7, v3
    jump block3(v8)
block3(v9: i32):
    return v9
}
"#;
    let mut source = String::from("decl @poll(ptr) -> i32 cc(c) nounwind\n");
    for name in [
        "first",
        "second",
        "third",
        "different",
        "escaping",
        "volatile",
    ] {
        let mut body = template.replace("NAME", name);
        if name == "escaping" {
            body = body.replace("return v9", "v10 = iadd v9, v1\n    return v10");
        } else if name == "volatile" {
            body = body.replace("load.i32 trap_ub", "load.i32 volatile");
        }
        source.push_str(&body);
    }
    let mut module = parse(&source).unwrap();
    let contract = CallContract {
        nofree: true,
        ..CallContract::default()
    };
    let facts = ValueFacts {
        range: Some(IntegerRange {
            lower: 0,
            upper: 255,
        }),
        ..ValueFacts::default()
    };
    for f in &mut module.functions {
        if f.name != "different" {
            let call = f
                .layout_insts()
                .find_map(|(_, i)| matches!(f.inst_data(i), InstData::Call { .. }).then_some(i))
                .unwrap();
            f.set_call_contract(call, contract.clone()).unwrap();
            f.set_inst_facts(call, facts).unwrap();
        }
    }
    verify_module(&module).unwrap();
    let distinct: Vec<_> = module.functions[3..]
        .iter()
        .map(ToString::to_string)
        .collect();
    let pass = ["x86-outline-diamonds"];
    let original = module.to_string();
    keel_opt::run_passes_for_target(&mut module, &pass, keel_opt::VectorTarget::Aarch64Neon)
        .unwrap();
    assert_eq!(module.to_string(), original);
    keel_opt::run_passes_for_target(&mut module, &pass, keel_opt::VectorTarget::X86Sse2).unwrap();
    verify_module(&module).unwrap();
    let [first, second, third, different, escaping, volatile, helper] = &module.functions[..]
    else {
        panic!("expected one outlined region");
    };
    assert!(helper.local && helper.attrs.noinline);
    for f in [first, second, third] {
        assert_eq!(f.blocks().count(), 2, "{f}");
        assert!(f.callees().any(|(_, decl)| decl.name == helper.name));
    }
    for (f, before) in [different, escaping, volatile].into_iter().zip(distinct) {
        assert_eq!(f.to_string(), before);
    }
    let (call, callee) = helper
        .layout_insts()
        .find_map(|(_, i)| {
            let InstData::Call { func, .. } = *helper.inst_data(i) else {
                return None;
            };
            Some((i, helper.callee(func)))
        })
        .unwrap();
    assert_eq!(callee.name, "poll");
    assert!(callee.attrs.nounwind);
    assert_eq!(helper.call_contract(call), Some(&contract));
    assert_eq!(helper.inst_facts(call), Some(&facts));
    let once = module.to_string();
    keel_opt::run_passes_for_target(&mut module, &pass, keel_opt::VectorTarget::X86Sse2).unwrap();
    assert_eq!(module.to_string(), once);
}

fn clean(source: &str) -> Module {
    let mut module = parse(source).unwrap();
    verify_module(&module).unwrap();
    keel_opt::run_passes(
        &mut module,
        &["empty-calls", "dce", "compact-unused-functions"],
    )
    .unwrap();
    verify_module(&module).unwrap();
    let once = module.to_string();
    keel_opt::run_passes(
        &mut module,
        &["empty-calls", "dce", "compact-unused-functions"],
    )
    .unwrap();
    assert_eq!(once, module.to_string());
    module
}

#[test]
fn removes_dead_recursive_component_and_its_external_reference() {
    let module = clean(
        "decl @missing()\nfunc @dead() local {\nblock0:\n call @dead()\n call @missing()\n return\n}\nfunc @live() {\nblock0:\n return\n}",
    );
    assert_eq!(module.functions.len(), 1);
    assert_eq!(module.functions[0].name, "live");
}

#[test]
fn discarded_bodies_leave_ordered_declarations_without_section_placement() {
    let module = clean(
        r#"decl @ext()
func @first() noinline section ".cold" local {
block0:
 return
}
func @live() {
block0:
 return
}
func @last() local {
block0:
 return
}"#,
    );
    let names: Vec<_> = module.decls.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, ["ext", "first", "last"]);
    assert!(module.decls[1].attrs.noinline);
    assert!(module.decls[1].attrs.section.is_none());
}

#[test]
fn all_public_bodies_survive_and_stale_imports_are_compacted() {
    let mut module =
        parse("func @first() {\nblock0:\n return\n}\nfunc @second() {\nblock0:\n return\n}")
            .unwrap();
    let sig = module.functions[1].sig.clone();
    module.functions[0].import_function("second", sig);
    assert_eq!(module.functions[0].callees().count(), 1);
    keel_opt::run_passes(&mut module, &["compact-unused-functions"]).unwrap();
    verify_module(&module).unwrap();
    assert_eq!(module.functions.len(), 2);
    assert!(module.functions.iter().all(|f| !f.local));
    assert_eq!(module.functions[0].callees().count(), 0);
}

#[test]
fn removes_empty_noinline_call_but_preserves_argument_effects() {
    let module = clean(
        "decl @effect() -> ptr\nfunc @empty(ptr) noinline local {\nblock0(v0: ptr):\n return\n}\nfunc @live() {\nblock0:\n v0 = call @effect()\n call @empty(v0)\n return\n}",
    );
    let text = module.functions[0].to_string();
    assert!(!text.contains("call @empty"));
    assert!(text.contains("call @effect"));
    assert_eq!(module.functions[0].name, "live");
}

#[test]
fn body_substitution_requires_binding_proof_and_preserves_weak_calls() {
    for attrs in ["", "weak", "weak no_semantic_interposition"] {
        let source = format!(
            "func @empty() {attrs} {{\nblock0:\n return\n}}\nfunc @live() {{\nblock0:\n call @empty()\n return\n}}"
        );
        let module = clean(&source);
        assert!(
            module.functions[1].to_string().contains("call @empty"),
            "{attrs}"
        );
    }
    for attrs in ["noninterposable", "no_semantic_interposition"] {
        let source = format!(
            "func @empty() noinline {attrs} {{\nblock0:\n return\n}}\nfunc @live() {{\nblock0:\n call @empty()\n return\n}}"
        );
        let module = clean(&source);
        assert!(
            !module.functions[1].to_string().contains("call @empty"),
            "{attrs}"
        );
    }
}

#[test]
fn keeps_data_addresses_assembly_references_and_explicit_roots() {
    for root in [
        "data @address = align 8 { ptr @helper }",
        "module_asm \".set alias, helper\"",
        "func @address() -> ptr {\nblock0:\n v0 = symbol_addr @helper\n return v0\n}",
        "func @assembly() {\nblock0:\n asm \"call helper\", \"\"()\n return\n}",
    ] {
        let module = clean(&format!(
            "{root}\nfunc @helper() local {{\nblock0:\n return\n}}"
        ));
        assert!(
            module.functions.iter().any(|f| f.name == "helper"),
            "{root}"
        );
    }
    for attrs in ["used", "retain", "constructor", "destructor"] {
        let module = clean(&format!(
            "func @helper() {attrs} local {{\nblock0:\n return\n}}"
        ));
        assert_eq!(module.functions.len(), 1, "{attrs}");
    }
}

#[test]
fn keeps_nonempty_and_nonreturning_calls() {
    let module = clean(
        "decl @effect()\nfunc @helper() local {\nblock0:\n call @effect()\n return\n}\nfunc @live() {\nblock0:\n call @helper()\n return\n}",
    );
    assert_eq!(module.functions.len(), 2);
    assert!(module.functions[1].to_string().contains("call @helper"));
}

#[test]
fn does_not_discard_bodies_when_macros_can_construct_symbol_names() {
    let module = clean(
        "module_asm \".macro target name\\n call prefix\\\\name\\n.endm\"\nfunc @helper() local {\nblock0:\n return\n}",
    );
    assert_eq!(module.functions.len(), 1);
}

#[test]
fn removing_a_call_keeps_potentially_trapping_argument_reads() {
    let module = clean(
        "func @empty(i64) noinline local {\nblock0(v0: i64):\n return\n}\nfunc @live(ptr) {\nblock0(v0: ptr):\n v1 = load.i64 v0\n call @empty(v1)\n return\n}",
    );
    let text = module.functions[0].to_string();
    assert!(!text.contains("call @empty"));
    assert!(text.contains("load.i64"));
}

#[test]
fn discards_fast_definitions_after_compacting_stale_imports() {
    let module = clean(
        "func @helper() cc(fast) local {\nblock0:\n return\n}\nfunc @live() {\nblock0:\n call @helper()\n return\n}",
    );
    assert_eq!(module.functions.len(), 1);
    assert_eq!(module.functions[0].name, "live");
    assert_eq!(module.functions[0].callees().count(), 0);
}

#[test]
fn remaps_live_fast_calls_after_removing_an_earlier_import() {
    let module = clean(
        "decl @effect()\nfunc @empty() cc(fast) local {\nblock0:\n return\n}\nfunc @helper() cc(fast) local {\nblock0:\n call @effect()\n return\n}\nfunc @live() {\nblock0:\n call @empty()\n call @helper()\n return\n}",
    );
    assert_eq!(module.functions.len(), 2);
    assert!(
        module
            .functions
            .iter()
            .any(|function| function.name == "helper")
    );
    let live = module
        .functions
        .iter()
        .find(|function| function.name == "live")
        .unwrap();
    assert!(live.to_string().contains("call @helper"));
    assert!(
        !live
            .callees()
            .any(|(_, declaration)| declaration.name == "empty")
    );
}

#[test]
fn standard_cleanup_keeps_fast_definitions_without_compaction() {
    let mut module = parse(
        "func @helper() cc(fast) local {\nblock0:\n return\n}\nfunc @live() {\nblock0:\n return\n}",
    )
    .unwrap();
    keel_opt::run_passes(&mut module, &["unused-functions"]).unwrap();
    assert_eq!(module.functions.len(), 2);
    keel_opt::run_passes(&mut module, &["compact-unused-functions"]).unwrap();
    assert_eq!(module.functions.len(), 1);
    verify_module(&module).unwrap();
}

#[test]
fn byte_comparisons_share_a_lookup_and_keep_the_fallback() {
    use keel_ir_interp::{Interpreter, Val};
    use std::fmt::Write;

    // Direct arguments and blocks of constants can lead to the same join.
    // The last match carries a runtime payload and must keep its own branch.
    let mut source = String::from("func @pick(i8, i32) -> i32 {\nblock0(v0: i8, v1: i32):\n");
    for (i, key) in [110, 125, 101, -125, 109, 113, 105].into_iter().enumerate() {
        let n = 10 + i * 4;
        let (test, yes, no, arg, aux) = (n + 1, i + 10, i + 1, n + 2, n + 3);
        writeln!(source, " v{n} = iconst.i8 {key}").unwrap();
        writeln!(source, " v{test} = icmp.eq v0, v{n}").unwrap();
        if i % 2 == 0 {
            writeln!(source, " brif v{test}, block{yes}, block{no}\nblock{yes}:").unwrap();
        }
        writeln!(source, " v{arg} = iconst.i32 {i}\n v{aux} = iconst.i32 17").unwrap();
        if i % 2 == 0 {
            writeln!(source, " jump block20(v{arg}, v{aux})").unwrap();
        } else {
            writeln!(source, " brif v{test}, block20(v{arg}, v{aux}), block{no}").unwrap();
        }
        writeln!(source, "block{no}:").unwrap();
    }
    source += " v50 = iconst.i8 120
 v51 = icmp.eq v0, v50
 v52 = iconst.i32 42
 brif v51, block20(v52, v1), block21
block20(v53: i32, v54: i32):
 v55 = isub v53, v54
 return v55
block21:
 return v1
}";
    let optimize = |text: &str| {
        let mut m = parse(text).unwrap();
        verify_module(&m).unwrap();
        keel_opt::run_passes_for_target(
            &mut m,
            &["switch-tables"],
            keel_opt::VectorTarget::Aarch64Neon,
        )
        .unwrap();
        verify_module(&m).unwrap();
        m
    };
    // Neither a side effect nor a definition needed on the miss path can
    // be bypassed. A real code must never collide with the hole marker.
    let effect = source.replace("block3:\n", "block3:\n call @effect()\n");
    assert!(
        optimize(&format!("decl @effect()\n{effect}"))
            .data
            .is_empty()
    );
    assert!(
        optimize(&source.replace("return v1", "return v25"))
            .data
            .is_empty()
    );
    assert!(
        optimize(&source.replace("iconst.i32 3\n", "iconst.i32 -1\n"))
            .data
            .is_empty()
    );
    let original = parse(&source).unwrap();
    let m = optimize(&source);
    assert_eq!(m.data.len(), 1, "{m}");
    for byte in 0..=255 {
        let args = [Val::I8(byte), Val::I32(98)];
        assert_eq!(
            Interpreter::new(&m).call("pick", &args),
            Interpreter::new(&original).call("pick", &args),
            "input {byte}: {m}"
        );
    }
}
