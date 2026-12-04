use keel_ir::{InstData, parse, verify_module};

const SOURCE: &str = "decl @panic(ptr, i64, i64)
func @f(i64, i64) -> i64 cc(fast) local {
 ss0 = stack_slot 64, align 16
block0(v0: i64, v1: i64):
 v2 = iconst.i64 8
 v3 = icmp.ult v0, v1
 brif v3, block1, block2
block1:
 return v0
block2:
 v4 = stack_addr ss0
 store v2, v4
 call @panic(v4, v1, v0)
 trap
}";
fn apply(src: &str) -> keel_ir::Module {
    let mut m = parse(src).unwrap();
    verify_module(&m).unwrap();
    keel_opt::run_passes(&mut m, &["outline-cold"]).unwrap();
    verify_module(&m).unwrap();
    m
}
#[test]
fn outlines_private_stack_records_with_ordered_liveins_and_local_literals() {
    let mut m = apply(SOURCE);
    assert_eq!(m.functions.len(), 2);
    let helper = &m.functions[1];
    assert!(helper.local && helper.attrs.cold && helper.attrs.noinline && helper.attrs.noreturn);
    assert_eq!(helper.sig.params.len(), 2, "literal is cloned, not passed");
    assert!(helper.to_string().contains("iconst.i64 8"));
    assert!(
        !m.functions[0]
            .layout_insts()
            .any(|(_, i)| matches!(m.functions[0].inst_data(i), InstData::StackAddr { .. }))
    );
    let once = m.to_string();
    keel_opt::run_passes(&mut m, &["outline-cold"]).unwrap();
    assert_eq!(once, m.to_string());
}
#[test]
fn helpers_of_hidden_functions_stay_local() {
    let m = apply(&SOURCE.replace("local", "noninterposable hidden"));
    let [f, helper] = m.functions.as_slice() else {
        panic!("{m}");
    };
    assert!(f.hidden && !f.local);
    assert!(helper.local && !helper.hidden);
}
#[test]
fn shared_stack_objects_and_frame_observers_prevent_outlining() {
    let shared = SOURCE.replace(
        "block1:\n return v0",
        "block1:\n v5 = stack_addr ss0\n store v0, v5\n return v0",
    );
    assert_eq!(apply(&shared).functions.len(), 1);
    let observed = SOURCE.replace(
        " store v2, v4",
        " intrinsic lifetime_start(v4)\n store v2, v4",
    );
    assert_eq!(apply(&observed).functions.len(), 1);
}
#[test]
fn preserves_ordinary_c_functions_and_existing_names() {
    assert_eq!(
        apply(&SOURCE.replace("cc(fast)", "cc(c)")).functions.len(),
        1
    );
    let collision = format!("{SOURCE}\nfunc @f.cold.block2() {{\nblock0:\n return\n}}");
    assert_eq!(apply(&collision).functions.len(), 2);
    let declared = format!("decl @f.cold.block2()\n{SOURCE}");
    assert_eq!(apply(&declared).functions.len(), 1);
}

#[test]
fn caller_frame_addresses_cannot_escape_through_a_tail_outlined_helper() {
    let src = SOURCE
        .replace(
            "ss0 = stack_slot 64, align 16",
            "ss0 = stack_slot 64, align 16\n ss1 = stack_slot 8, align 8",
        )
        .replace(
            " v2 = iconst.i64 8",
            " v8 = stack_addr ss1\n store v0, v8\n v2 = iconst.i64 8",
        )
        .replace("call @panic(v4, v1, v0)", "call @panic(v8, v1, v0)");
    let m = apply(&src);
    assert_eq!(m.functions.len(), 1);
    assert!(!m.to_string().contains("return_call"));
}

/// The helper compiles the parent's code, so it keeps the parent's placement
/// and register limits. Its parameters are new, so `restrict` indices are not.
#[test]
fn the_helper_inherits_codegen_limits_but_not_parameter_promises() {
    let source = SOURCE
        .replace(
            "@f(i64, i64) -> i64 cc(fast) local",
            "@f(ptr, i64) -> i64 cc(fast) x86_no_sse section \".boot.text\" restrict_params(0) local",
        )
        .replace("v0: i64", "v0: ptr")
        .replace("return v0", "return v1")
        .replace("icmp.ult v0, v1", "icmp.ult v1, v2")
        .replace("call @panic(v4, v1, v0)", "v5 = load.i64 v0\n call @panic(v4, v5, v1)");
    let m = apply(&source);
    let [f, helper] = m.functions.as_slice() else {
        panic!("{m}");
    };
    assert_eq!(f.restrict_params, [0]);
    assert!(helper.restrict_params.is_empty());
    assert!(helper.attrs.x86_no_sse);
    assert_eq!(helper.attrs.section, f.attrs.section);
}

#[test]
fn shared_branches_stay_in_their_functions_section() {
    let mut source = String::new();
    for (section, names) in [("", "abc"), (" section \".boot.text\"", "def")] {
        for name in names.chars() {
            source += &format!(
                "func @{name}(ptr, i64) -> i64{section} {{
block0(v0: ptr, v1: i64):
 v2 = iconst.i64 100
 v3 = icmp.ult v1, v2
 brif v3, block1, block2
block1:
 v4 = iconst.i64 3
 v5 = shl v1, v4
 v6 = ptradd v0, v5
 v7 = iconst.i64 17
 store notrap v7, v6
 v8 = iadd v5, v7
 jump block3(v8)
block2:
 v9 = iconst.i64 5
 v10 = xor v1, v9
 v11 = iconst.i64 9
 v12 = iadd v10, v11
 jump block3(v12)
block3(v13: i64):
 return v13
}}
"
            );
        }
    }
    let mut m = parse(&source).unwrap();
    verify_module(&m).unwrap();
    keel_opt::run_passes_for_target(
        &mut m,
        &["x86-outline-diamonds"],
        keel_opt::VectorTarget::X86Sse2,
    )
    .unwrap();
    verify_module(&m).unwrap();
    assert_eq!(m.functions.len(), 8, "{m}");
    for f in &m.functions[..6] {
        let callee = f.callees().next().expect("a shared branch").1;
        let helper = m.functions.iter().find(|h| h.name == callee.name).unwrap();
        assert_eq!(helper.attrs.section, f.attrs.section, "{m}");
    }
}
