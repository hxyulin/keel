//! LLVM importer translation contract.
#[path = "import/contracts.rs"]
mod contracts;
#[path = "import/definedness.rs"]
mod definedness;
#[path = "import/value_facts.rs"]
mod value_facts;

use std::path::PathBuf;
const HEADER: &str = "target triple = \"arm64-apple-macosx11.0.0\"\ntarget datalayout = \"e-m:o-i64:64-i128:128-n32:64-S128-Fn32\"\n";
fn translated(importer: &keel_llvm::import::Importer, body: &str) -> keel_ir::Module {
    let text = importer
        .translate(format!("{HEADER}{body}").as_bytes(), Default::default())
        .unwrap();
    keel_ir::parse(&text).unwrap()
}
/// The LLVM 23 importer from `KEEL_TEST_LIBLLVM`, or `None` after recording a
/// skip.
fn importer() -> Option<keel_llvm::import::Importer> {
    let Some(path) = std::env::var_os("KEEL_TEST_LIBLLVM") else {
        keel_test_support::skip_part!("LLVM 23 not found; set KEEL_TEST_LIBLLVM");
        return None;
    };
    // SAFETY: the test environment supplies the trusted LLVM 23 runtime.
    Some(
        unsafe { keel_llvm::import::Importer::load(&PathBuf::from(path)) }
            .expect("load trusted test LLVM"),
    )
}
#[test]
fn scalar_flags_and_boolean_refinement() {
    let Some(i) = importer() else {
        return;
    };
    let src =
        format!("{HEADER}define i64 @f(i64 %a, i64 %b) {{ %r = add nsw i64 %a, %b\nret i64 %r }}");
    let text = i.translate(src.as_bytes(), Default::default()).unwrap();
    assert!(text.contains("iadd"));
    assert!(!text.contains("nsw"));
    let dynamic_alloca = "define void @f(i64 %n) { %p = alloca i64, i64 %n\nret void }";
    assert!(
        i.translate(
            format!("{HEADER}{dynamic_alloca}").as_bytes(),
            Default::default()
        )
        .is_err(),
        "dynamic alloca remains unsupported"
    );
}
#[test]
fn local_and_odr_freeze_definitions_keep_attributes_and_contracts() {
    let Some(importer) = importer() else {
        return;
    };
    for linkage in ["internal", "linkonce_odr"] {
        let source = format!(
            "{HEADER}define {linkage} ptr @f(ptr noalias noundef nonnull %p) noinline nounwind {{ %r = freeze ptr %p\nret ptr %r }}"
        );
        let text = importer
            .translate(source.as_bytes(), Default::default())
            .unwrap();
        let module = keel_ir::parse(&text).unwrap();
        let function = &module.functions[0];
        assert!(function.attrs.noinline && function.attrs.nounwind, "{text}");
        assert_eq!(function.local, linkage == "internal", "{text}");
        assert_eq!(function.weak_odr, linkage == "linkonce_odr", "{text}");
        assert_eq!(function.restrict_params, [0], "{text}");
        assert!(function.attrs.contract.parameters[0].1.nonnull, "{text}");
    }
}

#[test]
fn memory_alignment_and_volatility_survive_import() {
    let Some(i) = importer() else {
        return;
    };
    let source = format!(
        "{HEADER}define i32 @aligned(ptr %p) {{\n\
         %a = load i32, ptr %p, align 32\n\
         store volatile i32 %a, ptr %p, align 16\n\
         %b = load volatile i32, ptr %p, align 1\n\
         store i32 %b, ptr %p, align 1\n\
         %c = load i32, ptr %p\n\
         ret i32 %c\n}}"
    );
    let text = i.translate(source.as_bytes(), Default::default()).unwrap();
    let module = keel_ir::parse(&text).unwrap();
    let f = &module.functions[0];
    let flags = f
        .layout_insts()
        .filter_map(|(_, inst)| match f.inst_data(inst) {
            keel_ir::InstData::Load { flags, .. } | keel_ir::InstData::Store { flags, .. } => {
                Some((flags.align, flags.volatile, flags.notrap))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        flags,
        [
            (32, false, false),
            (16, true, false),
            (1, true, false),
            (1, false, false),
            (4, false, false)
        ],
        "explicit alignment, LLVM's ABI-default alignment and volatility must survive independently"
    );
    let llvm = keel_llvm::export(&module, keel_llvm::TargetProfile::AppleArm64).unwrap();
    assert!(llvm.contains("load i32, ptr %v0, align 32"), "{llvm}");
    assert!(llvm.contains("store volatile i32"), "{llvm}");
    assert!(llvm.contains("align 16"), "{llvm}");
}

#[test]
fn function_and_declaration_attributes_survive_import() {
    let Some(i) = importer() else {
        return;
    };
    let source = format!(
        "{HEADER}\
         declare void @external() noinline nounwind cold\n\
         define i32 @preferred() #0 {{ ret i32 3 }}\n\
         define void @never() noreturn nounwind {{ unreachable }}\n\
         define i32 @plain() {{ ret i32 4 }}\n\
         define i32 @unoptimized(i32 %x) noinline optnone {{ ret i32 %x }}\n\
         attributes #0 = {{ alwaysinline inlinehint nounwind hot }}\n"
    );
    let text = i.translate(source.as_bytes(), Default::default()).unwrap();
    let module = keel_ir::parse(&text).unwrap();
    let external = &module
        .decls
        .iter()
        .find(|d| d.name == "external")
        .unwrap()
        .attrs;
    assert!(
        external.noinline && external.nounwind && external.cold,
        "{external:?}"
    );
    let preferred = &module
        .functions
        .iter()
        .find(|f| f.name == "preferred")
        .unwrap()
        .attrs;
    assert!(
        preferred.alwaysinline && preferred.inlinehint && preferred.nounwind && preferred.hot,
        "{preferred:?}"
    );
    let never = &module
        .functions
        .iter()
        .find(|f| f.name == "never")
        .unwrap()
        .attrs;
    assert!(never.noreturn && never.nounwind, "{never:?}");
    let plain = &module
        .functions
        .iter()
        .find(|f| f.name == "plain")
        .unwrap()
        .attrs;
    assert_eq!(*plain, keel_ir::FunctionAttrs::default());
    let unoptimized = &module
        .functions
        .iter()
        .find(|f| f.name == "unoptimized")
        .unwrap()
        .attrs;
    assert!(
        unoptimized.optnone && unoptimized.noinline,
        "{unoptimized:?}"
    );
}

#[test]
fn call_site_attributes_do_not_become_callee_promises() {
    let Some(i) = importer() else {
        return;
    };
    let source = format!(
        "{HEADER}declare void @callee()\n\
         define void @caller() {{ call void @callee() nounwind\n ret void }}"
    );
    let text = i.translate(source.as_bytes(), Default::default()).unwrap();
    let module = keel_ir::parse(&text).unwrap();
    let callee = module.decls.iter().find(|d| d.name == "callee").unwrap();
    assert!(
        !callee.attrs.nounwind,
        "call-site nounwind must not strengthen other calls"
    );
    assert!(
        !module.functions[0].attrs.nounwind,
        "call-site nounwind must not become a caller promise"
    );
}

#[test]
fn contradictory_frequency_hints_do_not_reject_valid_llvm() {
    let Some(i) = importer() else {
        return;
    };
    let source = format!("{HEADER}define void @mixed() cold hot {{ ret void }}");
    let text = i.translate(source.as_bytes(), Default::default()).unwrap();
    let module = keel_ir::parse(&text).unwrap();
    assert!(!module.functions[0].attrs.cold && !module.functions[0].attrs.hot);
}

#[test]
fn unreachable_blocks_with_cyclic_values_are_dropped() {
    let Some(importer) = importer() else {
        return;
    };
    for dead in [
        "%x = freeze i32 %y\n%y = freeze i32 %x\n%z = add i32 %x, %y",
        "%x = add i32 %x, 1",
    ] {
        let module = translated(
            &importer,
            &format!(
                "define i32 @f(i32 %a) {{\nentry:\nbr label %exit\ndead:\n{dead}\nbr label %exit\n\
                 exit:\n%r = phi i32 [ %a, %entry ], [ %x, %dead ]\nret i32 %r\n}}\n"
            ),
        );
        keel_ir::verify_module(&module).unwrap();
        assert_eq!(module.functions[0].blocks().count(), 2);
    }
}

#[test]
fn local_copy_errors_name_the_first_function_in_module_order() {
    let Some(importer) = importer() else {
        return;
    };
    let source = format!(
        "{HEADER}$b = comdat any\n@p = global ptr @a\n\
         define linkonce_odr void @a() {{ ret void }}\n\
         define linkonce_odr void @b() comdat {{ ret void }}\n"
    );
    let options = keel_llvm::import::Options {
        localize_odr_functions: true,
        ..Default::default()
    };
    for _ in 0..8 {
        let error = importer
            .translate(source.as_bytes(), options)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("a: local ODR copy: address escape"),
            "{error}"
        );
    }
}
