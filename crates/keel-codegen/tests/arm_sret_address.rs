#[allow(dead_code)]
#[path = "common/codegen.rs"]
mod codegen;

use codegen::{Case, EMPTY};
use keel_codegen::{
    SelectionTier,
    regalloc::{AllocationTier, Pools},
};

const SOURCE: &str = include_str!("fixtures/sret_address.keel");

fn compile(
    m: &keel_ir::Module,
    sel: SelectionTier,
    alloc: AllocationTier,
    pools: &Pools,
) -> (String, Vec<u8>) {
    keel_ir::verify_module(m).unwrap();
    let out = Case::aarch64(m)
        .selector(&sel)
        .allocator(&alloc)
        .pools(pools)
        .compile();
    (out.text, out.object)
}

fn after_call<'a>(text: &'a str, function: &str, callee: &str) -> &'a str {
    let body = text.split(&format!("_{function}:")).nth(1).unwrap();
    body.split(&format!("bl\t_{callee}"))
        .nth(1)
        .unwrap()
        .trim_start()
}

#[test]
fn size_prefers_abi_registers_for_two_word_results() {
    use keel_codegen::{CodegenGoal, CodegenPipeline, EmissionOptions, Request, Target};
    let module = codegen::parse(
        r#"
decl @pair() -> (i64, i64) cc(c)
func @receive() -> i64 cc(c) {
block0:
 v0, v1 = call @pair()
 v2 = xor v0, v1
 return v2
}
func @make(ptr, ptr) -> (i64, i64) cc(c) {
block0(v0: ptr, v1: ptr):
 v2 = load.i64 v0
 v3 = load.i64 v1
 return v2, v3
}
"#,
    );
    let allocator = keel_codegen::regalloc::CallSiteAllocator {
        base: AllocationTier::Compact,
    };
    let mut options = EmissionOptions::default();
    options.goal = CodegenGoal::Size;
    let request = Request::new(
        Target::Aarch64AppleDarwin,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &allocator,
        },
    )
    .emission(options);
    let text = request.text(&module).unwrap();
    assert!(
        after_call(&text, "receive", "pair").contains("eor\tx0, x0, x1"),
        "{text}"
    );
    let make = text.split_once("_make:").unwrap().1;
    assert!(
        make.contains("ldr\tx0, [x0]") && make.contains("ldr\tx1, [x1]"),
        "{text}"
    );
}

#[test]
fn size_stores_two_word_struct_results_with_a_pair() {
    use keel_codegen::{CodegenGoal, CodegenPipeline, EmissionOptions, Request, Target};

    let source = format!(
        "decl @observe(ptr) cc(c)\n{}",
        SOURCE.replace(
            "\n call @make_pair(v1,v0)\n",
            "\n call @make_pair(v1,v0)\n call @observe(v1)\n",
        )
    );
    let module = codegen::parse(&source);
    let mut emission = EmissionOptions::default();
    emission.goal = CodegenGoal::Size;
    let target = Target::Aarch64AppleDarwin;
    let request = Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Compact,
        },
    )
    .emission(emission);
    let text = request.text(&module).unwrap();
    assert!(
        after_call(&text, "fixed_pair", "make_pair").starts_with("stp\tx0, x1, [sp"),
        "{text}"
    );
    assert!(
        after_call(&text, "dynamic", "make_pair").starts_with("stp\tx0, x1, [x19"),
        "{text}"
    );
    let external = after_call(&text, "external", "make_pair");
    assert!(
        external.starts_with("ldr\tx16,") && external.contains("stp\tx0, x1, [x16]"),
        "{text}"
    );
    let narrow = after_call(&text, "fixed_nine", "make_nine");
    assert!(
        narrow.starts_with("add\tx16,") && narrow.contains("strb\tw1, [x16, #8]"),
        "{text}"
    );
    let program = request.program(&module).unwrap();
    assert_eq!(
        keel_asm::assemble_program_for(target, &program).unwrap(),
        keel_asm::assemble_source_for(target, &text).unwrap()
    );
}

#[test]
fn fixed_destinations_recompute_addresses_and_dynamic_destinations_keep_the_save() {
    let m = keel_ir::parse(SOURCE).unwrap();
    for (sel, alloc, pools) in codegen::matrix(
        &[SelectionTier::Baseline, SelectionTier::Full],
        &[&EMPTY, &keel_codegen::aarch64::REGISTERS],
    ) {
        let (text, _) = compile(&m, sel, alloc, pools);
        for (f, callee, base) in [
            ("fixed_nine", "make_nine", "sp"),
            ("overlap", "increment", "sp"),
        ] {
            assert!(
                after_call(&text, f, callee).starts_with(&format!("add\tx16, {base},")),
                "{text}"
            );
        }
        assert!(
            after_call(&text, "external", "make_pair").starts_with("ldr\tx16,"),
            "{text}"
        );
    }
}

#[test]
fn small_and_float_structs_stay_in_registers() {
    use keel_codegen::{CodegenPipeline, EmissionOptions, Request, Target};
    let module = codegen::parse(include_str!("fixtures/struct_registers.keel"));
    let mut emission = EmissionOptions::default();
    emission.pressure_schedule = true;
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Full,
    };
    for target in [Target::Aarch64AppleDarwin, Target::Aarch64LinuxGnu] {
        let request = Request::new(target, pipeline).emission(emission);
        let text = request.text(&module).unwrap();
        assert!(!text.contains("sub\tsp, sp"), "{text}");
        let program = request.program(&module).unwrap();
        let object = keel_asm::assemble_program_for(target, &program).unwrap();
        #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
        if target == Target::Aarch64AppleDarwin {
            run_with_c(include_str!("fixtures/struct_registers.c"), &object);
        }
        #[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
        drop(object);
    }
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn run_with_c(oracle: &str, object: &[u8]) {
    use std::{fs, process::Command};
    let dir = keel_test_support::TempDir::new("struct-registers");
    fs::write(dir.join("oracle.c"), oracle).unwrap();
    fs::write(dir.join("test.o"), object).unwrap();
    let status = Command::new("/usr/bin/clang")
        .arg("-O2")
        .arg(dir.join("oracle.c"))
        .arg(dir.join("test.o"))
        .arg("-o")
        .arg(dir.join("run"))
        .status()
        .unwrap();
    assert!(status.success());
    assert!(Command::new(dir.join("run")).status().unwrap().success());
}

#[test]
fn inline_assembly_and_replaced_stack_definitions_retain_the_save() {
    use keel_ir::EntityRef;
    let original = keel_ir::parse(SOURCE).unwrap();
    let src = "decl @make_pair(ptr sret {i64,i64},i64) cc(c)\nfunc @aliased(ptr,i64)->i64 cc(c) {\n ss0 = stack_slot 16, align 8\nblock0(v0:ptr,v1:i64):\n v2 = stack_addr ss0\n call @make_pair(v2,v1)\n v3 = load.i64 v2\n return v3\n}";
    let mut m = keel_ir::parse(src).unwrap();
    let f = &mut m.functions[0];
    f.replace_all_uses(keel_ir::Value::new(2), keel_ir::Value::new(0));
    let (text, _) = compile(&m, SelectionTier::Full, AllocationTier::Full, &EMPTY);
    assert!(
        after_call(&text, "aliased", "make_pair").starts_with("ldr\tx16,"),
        "{text}"
    );
    let mut m =
        keel_ir::parse(&src.replace(" call @make_pair", " asm \"\", \"\"()\n call @make_pair"))
            .unwrap();
    let (text, _) = compile(&m, SelectionTier::Full, AllocationTier::Full, &EMPTY);
    assert!(
        after_call(&text, "aliased", "make_pair").starts_with("ldr\tx16,"),
        "{text}"
    );
    // A debug source location does not change the fixed destination identity.
    m = original;
    m.files.push("sret.c".into());
    let f = &mut m.functions[0];
    let call = f
        .layout_insts()
        .find_map(|(_, i)| matches!(f.inst_data(i), keel_ir::InstData::Call { .. }).then_some(i))
        .unwrap();
    f.set_inst_loc(
        call,
        Some(keel_ir::SourceLoc {
            file: keel_ir::SourceFile::new(0),
            line: 10,
            col: 1,
            scope: None,
        }),
    );
    let (text, _) = compile(&m, SelectionTier::Full, AllocationTier::Full, &EMPTY);
    assert!(
        after_call(&text, "fixed_pair", "make_pair").starts_with("add\tx16,"),
        "{text}"
    );
}

#[test]
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn native_register_results_dynamic_frames_overlap_and_indirect_calls() {
    let m = keel_ir::parse(SOURCE).unwrap();
    for (sel, alloc, pools) in codegen::matrix(
        &[SelectionTier::Baseline, SelectionTier::Full],
        &[&EMPTY, &keel_codegen::aarch64::REGISTERS],
    ) {
        let (_, obj) = compile(&m, sel, alloc, pools);
        run_with_c(include_str!("fixtures/sret_address.c"), &obj);
    }
}
