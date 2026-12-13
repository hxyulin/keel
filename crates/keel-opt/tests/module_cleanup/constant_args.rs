use keel_ir::{Module, parse, verify_module};

const SOURCE: &str = "decl @missing()\nfunc @helper(i8) noinline local {\nblock0(v0: i8):\n brif v0, block1, block2\nblock1:\n call @missing()\n return\nblock2:\n return\n}\nfunc @entry() {\nblock0:\n v0 = iconst.i8 0\n call @helper(v0)\n return\n}";

fn optimize(source: &str) -> Module {
    let mut module = parse(source).unwrap();
    verify_module(&module).unwrap();
    let passes = ["constant-args", "simplify-cfg", "dce"];
    keel_opt::run_passes(&mut module, &passes).unwrap();
    verify_module(&module).unwrap();
    let once = module.to_string();
    keel_opt::run_passes(&mut module, &passes).unwrap();
    assert_eq!(once, module.to_string());
    module
}

#[test]
fn specializes_contained_noinline_body_without_changing_abi_or_calls() {
    let module = optimize(SOURCE);
    assert!(!module.functions[0].to_string().contains("call @missing"));
    assert_eq!(module.functions[0].sig.params.len(), 1);
    assert!(module.functions[0].attrs.noinline);
    assert!(module.functions[1].to_string().contains("call @helper"));
}

#[test]
fn only_arguments_shared_by_every_call_become_constants() {
    let module = optimize(
        "func @pair(i32, i32) -> i32 local {
block0(v0: i32, v1: i32):
 v2 = iadd v0, v1
 return v2
}
func @entry() -> i32 {
block0:
 v0 = iconst.i32 7
 v1 = iconst.i32 9
 v2 = call @pair(v0, v1)
 v3 = call @pair(v0, v2)
 v4 = call @pair(v0, v1)
 return v4
}",
    );
    let pair = module.functions[0].to_string();
    assert!(pair.contains("iconst.i32 7"), "{pair}");
    assert!(!pair.contains("iconst.i32 9"), "{pair}");
}

#[test]
fn conflicting_calls_addresses_and_assembly_keep_the_unknown_argument() {
    for extra in [
        "func @other(i8) {\nblock0(v0: i8):\n call @helper(v0)\n return\n}",
        "func @other() {\nblock0:\n v0 = iconst.i8 1\n call @helper(v0)\n return\n}",
        "data @callback = align 8 { ptr @helper }",
        "func @address() -> ptr {\nblock0:\n v0 = symbol_addr @helper\n return v0\n}",
        "module_asm \".macro call_it name\\n call \\\\name\\n.endm\\ncall_it helper\"",
        "module_asm \".macro call_it suffix\\n call hel\\\\suffix\\n.endm\\ncall_it per\"",
    ] {
        let module = optimize(&format!("{SOURCE}\n{extra}"));
        assert!(
            module.functions[0].to_string().contains("call @missing"),
            "{extra}"
        );
    }
    for attr in ["used", "retain", "weak"] {
        let source = if attr == "weak" {
            SOURCE.replace("noinline local", "noinline weak")
        } else {
            SOURCE.replace("noinline local", &format!("noinline {attr} local"))
        };
        assert!(
            optimize(&source).functions[0]
                .to_string()
                .contains("call @missing")
        );
    }
}

#[test]
fn ordinary_macro_substitution_does_not_keep_unrelated_bodies_or_arguments() {
    let assembly = "module_asm \".macro encode reg:req type:req\\n.ifc \\\\reg, %rax\\n.long \\\\type\\n.endif\\n.endm\\nencode reg=%rax,type=17\\n.long 17 /* numeric data */\"";
    let mut module = optimize(&format!(
        "{SOURCE}\n{assembly}\nfunc @unused() local {{\nblock0:\n call @missing()\n return\n}}"
    ));
    assert!(!module.functions[0].to_string().contains("call @missing"));
    keel_opt::run_passes(&mut module, &["unused-functions"]).unwrap();
    verify_module(&module).unwrap();
    assert!(!module.functions.iter().any(|f| f.name == "unused"));
}

#[test]
fn generated_labels_and_unknown_substitution_syntax_remain_conservative() {
    for assembly in [
        "module_asm \".macro invoke n\\n call \\\\n\\\\()\\n.endm\"",
        "module_asm \".altmacro\"",
        "module_asm \"call hel%=per\"",
    ] {
        let module = optimize(&format!("{SOURCE}\n{assembly}"));
        assert!(
            module.functions[0].to_string().contains("call @missing"),
            "{assembly}"
        );
    }
}

#[test]
fn operand_built_identifiers_and_bare_register_spellings_remain_roots() {
    for (assembly, name) in [
        ("call hel%c0per", "helper"),
        ("call $hel%c0per@PLT", "helper"),
        ("call hel%[operand]per", "helper"),
        ("call %0", "rax"),
        ("bl %0", "x0"),
    ] {
        let source = SOURCE.replace("helper", name);
        let source = format!("{source}\nmodule_asm \"{assembly}\"");
        let module = optimize(&source);
        assert!(
            module.functions[0].to_string().contains("call @missing"),
            "{assembly}"
        );
    }
}

fn recursive_dispatch() -> String {
    use std::fmt::Write as _;

    let mut source = String::from(
        "func @dispatch(i32, i32) -> i32 cc(c) local {
block0(v0: i32, v1: i32):
 v2 = iconst.i32 4
 v3 = and v1, v2
 brif v3, block1, block2
block1:
 return v1
block2:
",
    );
    let cases = (0..24)
        .map(|i| format!("{i}: block{}", i + 3))
        .collect::<Vec<_>>()
        .join(", ");
    writeln!(source, " switch v0, block27, [{cases}]").unwrap();
    source.push_str(
        "block3:
 return v1
block4:
 v4 = iconst.i32 0
 v5 = call @dispatch(v4, v4)
 v6 = iadd v5, v1
 return v6
block5:
 v7 = iconst.i32 0
 v8 = call @dispatch(v7, v7)
 v9 = isub v8, v1
 return v9
",
    );
    for block in 6..128 {
        writeln!(
            source,
            "block{block}:
 jump block{}",
            block + 1
        )
        .unwrap();
    }
    source.push_str(
        "block128:
 return v1
}
func @known(i32) -> i32 cc(c) {
block0(v0: i32):
 v1 = iconst.i32 0
 v2 = call @dispatch(v0, v1)
 return v2
}
func @dynamic(i32, i32) -> i32 cc(c) {
block0(v0: i32, v1: i32):
 v2 = call @dispatch(v0, v1)
 return v2
}
",
    );
    source
}

#[test]
fn recursive_zero_flags_version_preserves_the_call_abi_and_dynamic_entry() {
    use keel_ir::{InstData, Type};
    use keel_ir_interp::{Interpreter, Val};
    use keel_opt::VectorTarget;

    let original = parse(&recursive_dispatch()).unwrap();
    verify_module(&original).unwrap();
    let mut module = original.clone();
    let pass = ["specialize-zero-flags"];
    keel_opt::run_passes_for_target(&mut module, &pass, VectorTarget::X86Sse2).unwrap();
    verify_module(&module).unwrap();
    assert_eq!(module.functions.len(), original.functions.len() + 1);
    let clone = &module.functions[1];
    assert_eq!(clone.name, "dispatch.keel.flags0");
    assert_eq!(clone.sig, original.functions[0].sig);
    assert!(clone.local);
    assert!(clone.layout_insts().any(|(_, inst)| {
        matches!(
            clone.inst_data(inst),
            InstData::Call { func, .. } if clone.callee(*func).name == clone.name
        )
    }));
    assert!(
        module.functions[2]
            .to_string()
            .contains("call @dispatch.keel.flags0")
    );
    assert!(module.functions[3].to_string().contains("call @dispatch("));
    for depth in [0, 1, 2, 21, 31] {
        let depth = Val::int(Type::I32, depth);
        for flag in [0, 1, 4, 5, -1] {
            let flags = Val::int(Type::I32, flag);
            let args = [depth.clone(), flags];
            assert_eq!(
                Interpreter::new(&original).call("dynamic", &args),
                Interpreter::new(&module).call("dynamic", &args)
            );
        }
        let args = [depth];
        assert_eq!(
            Interpreter::new(&original).call("known", &args),
            Interpreter::new(&module).call("known", &args)
        );
    }
    let once = module.to_string();
    keel_opt::run_passes_for_target(&mut module, &pass, VectorTarget::X86Sse2).unwrap();
    assert_eq!(module.to_string(), once);
}

#[test]
fn recursive_versioning_requires_a_flag_branch_on_x86() {
    use keel_opt::VectorTarget;

    let source = recursive_dispatch();
    for (src, target) in [
        (source.clone(), VectorTarget::Aarch64Neon),
        (source.replace("brif v3", "brif v0"), VectorTarget::X86Sse2),
    ] {
        let mut module = parse(&src).unwrap();
        let before = module.to_string();
        keel_opt::run_passes_for_target(&mut module, &["specialize-zero-flags"], target).unwrap();
        assert_eq!(module.to_string(), before);
    }
}

#[test]
fn entry_block_backedge_prevents_constant_arg_propagation() {
    let source = "func @countdown(i32) -> i32 noinline local {
block0(v0: i32):
 v1 = iconst.i32 0
 v2 = icmp.eq v0, v1
 brif v2, block1, block2
block1:
 return v0
block2:
 v3 = iconst.i32 1
 v4 = isub v0, v3
 jump block0(v4)
}
func @entry() -> i32 {
block0:
 v0 = iconst.i32 3
 v1 = call @countdown(v0)
 return v1
}";
    let mut module = parse(source).unwrap();
    let before = module.functions[0].to_string();
    keel_opt::Pipeline::named(&["constant-args"])
        .unwrap()
        .options(keel_opt::OptimizeOptions {
            verification: keel_opt::VerificationPolicy::Disabled,
            ..Default::default()
        })
        .run(&mut module)
        .unwrap();
    assert_eq!(module.functions[0].to_string(), before);
}
