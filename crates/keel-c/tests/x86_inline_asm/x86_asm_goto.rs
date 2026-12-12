use keel_codegen::{
    CodegenPipeline, SelectionTier,
    regalloc::{AllocationTier, Pools},
    x86_features::{CpuLevel, FeatureSelector, Features},
};
use keel_ir::{AsmOperand, InstData, Target};

const SOURCE: &str = include_str!("../fixtures/x86_asm_goto.c");

fn compile(source: &str) -> Result<keel_ir::Module, String> {
    keel_c::compile(
        source,
        "asm-goto.c",
        keel_c::Options {
            target: Target::X86_64LinuxGnu,
            debug_info: false,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())
}

#[test]
fn restoration_trampolines_use_ordinary_cfg_and_survive_codegen() {
    check_codegen(
        SOURCE,
        "goto",
        include_str!("../fixtures/x86_asm_goto_runner.c"),
        Some("asm-goto PASS\n"),
    );
}

#[test]
fn goto_outputs_reach_all_successors_after_register_restoration() {
    check_codegen(
        include_str!("../fixtures/x86_asm_goto_outputs.c"),
        "outputs",
        include_str!("../fixtures/x86_asm_goto_outputs_main.c"),
        None,
    );
}

#[test]
fn size_goto_branches_directly_with_register_or_spilled_inputs() {
    use keel_codegen::{CodegenGoal, EmissionOptions, Request};

    let module = compile(
        r#"
        long store_if_positive(long value, long *dst, long live) {
            asm goto("testq %1,%1; js %l[negative]; movq %1,%0"
                     : "=m"(*dst) : "r"(value) : "cc" : negative);
            return *dst + live;
        negative:
            return *dst - live;
        }
        long writeback(long value) {
            asm goto("addq $7,%0; js %l[negative]"
                     : "+r"(value) : : "cc" : negative);
            return value + 3;
        negative:
            return value - 2;
        }
        "#,
    )
    .unwrap();
    let empty = Pools {
        caller_saved: &[],
        callee_saved: &[],
        float_caller_saved: &[],
        float_callee_saved: &[],
    };
    let features = Features::for_level(CpuLevel::V1);
    let selector = FeatureSelector {
        inner: &SelectionTier::Full,
        features,
    };
    let pipeline = CodegenPipeline {
        selector: &selector,
        allocator: &AllocationTier::Compact,
    };
    let mut emission = EmissionOptions::default();
    emission.goal = CodegenGoal::Size;
    for (label, pools) in [
        ("registers", &keel_codegen::x86_64::REGISTERS),
        ("spills", &empty),
    ] {
        let request = Request::new(Target::X86_64LinuxGnu, pipeline)
            .pools(pools)
            .emission(emission);
        let text = request.text(&module).unwrap();
        let (store, writeback) = text.split_once("\"writeback\":").unwrap();
        assert!(store.contains("js \".Lstore_if_positive_block"), "{store}");
        let trampoline =
            |line: &str| line.starts_with(".Lkeel_asm_goto_") && line.ends_with("_end:");
        assert!(!store.lines().any(trampoline), "{store}");
        assert!(writeback.lines().any(trampoline), "{writeback}");
        let object = keel_asm::x86::assemble_program_object_with_features(
            &request.program(&module).unwrap(),
            features,
        )
        .unwrap();
        assert_eq!(
            object,
            keel_asm::x86::assemble_object_with_features(&text, features).unwrap()
        );
        let name = format!("size-goto-{label}");
        keel_test_support::native_program!(name)
            .file(
                "main.c",
                r#"
                long store_if_positive(long, long *, long);
                long writeback(long);
                int main(void) {
                    long dst = 17;
                    if (store_if_positive(-4, &dst, 8) != 9 || dst != 17) return 1;
                    if (store_if_positive(4, &dst, 8) != 12 || dst != 4) return 2;
                    if (writeback(-10) != -5 || writeback(2) != 12) return 3;
                    return 0;
                }
                "#,
            )
            .file("goto.o", object)
            .link(["-O2", "-no-pie", "main.c", "goto.o"])
            .check();
    }
}

/// Checks object parity across codegen choices and links each distinct
/// object with `main`, which must exit zero and print `stdout` if given.
fn check_codegen(source: &str, prefix: &str, main: &str, stdout: Option<&str>) {
    let empty = Pools {
        caller_saved: &[],
        callee_saved: &[],
        float_caller_saved: &[],
        float_callee_saved: &[],
    };
    let features = Features::for_level(CpuLevel::V1);
    let mut distinct = std::collections::HashSet::new();
    for optimize in [false, true] {
        let mut module = compile(source).unwrap();
        if optimize {
            keel_opt::optimize(&mut module).unwrap();
        }
        keel_ir::verify_module(&module).unwrap();
        for function in &module.functions {
            for (_, inst) in function.layout_insts() {
                if let InstData::InlineAsm { asm, .. } = function.inst_data(inst) {
                    assert_eq!(asm.outputs[0], (AsmOperand::Reg, keel_ir::Type::I32));
                    assert!(asm.early_clobbers.contains(&0));
                    assert!(asm.template.contains(".Lkeel_asm_goto_%=_end:"));
                }
            }
        }
        let printed = module.to_string();
        keel_ir::verify_module(&keel_ir::parse(&printed).unwrap()).unwrap();
        for selection in [
            SelectionTier::Baseline,
            SelectionTier::Trees,
            SelectionTier::Full,
        ] {
            let selector = FeatureSelector {
                inner: &selection,
                features,
            };
            for allocator in [AllocationTier::Fast, AllocationTier::Full] {
                let pipeline = CodegenPipeline {
                    selector: &selector,
                    allocator: &allocator,
                };
                for (pool, pools) in [
                    ("normal", &keel_codegen::x86_64::REGISTERS),
                    ("empty", &empty),
                ] {
                    let program = keel_codegen::x86_64::compile_program_with_pipeline(
                        &module, pools, &pipeline,
                    )
                    .unwrap();
                    let object =
                        keel_asm::x86::assemble_program_object_with_features(&program, features)
                            .unwrap();
                    let text =
                        keel_codegen::x86_64::compile_with_pipeline(&module, pools, &pipeline)
                            .unwrap();
                    assert_eq!(
                        object,
                        keel_asm::x86::assemble_object_with_features(&text, features).unwrap()
                    );
                    let mut chunks = keel_asm::x86::ProgramAssembler::new(features);
                    keel_codegen::x86_64::compile_program_chunks_with_pipeline(
                        &module,
                        pools,
                        &pipeline,
                        &mut |p| chunks.push(p),
                    )
                    .unwrap();
                    assert_eq!(object, chunks.finish().unwrap());
                    if distinct.insert(object.clone()) {
                        let name =
                            format!("{prefix}-{selection:?}-{allocator:?}-{pool}-opt{optimize}");
                        let file = format!("{name}.o");
                        let mut program = keel_test_support::native_program!(name)
                            .file("main.c", main)
                            .file(&*file, object)
                            .link(["-O2", "main.c", &file]);
                        if let Some(expected) = stdout {
                            program = program.stdout(expected);
                        }
                        program.check();
                    }
                }
            }
        }
    }
}

#[test]
fn unsupported_goto_contracts_are_diagnosed() {
    for (source, expected) in [
        (
            "int f(void){asm goto(\"\"::::hit,hit); hit:return 0;}",
            "duplicate asm operand",
        ),
        (
            "int f(int x){asm goto(\"\"::[hit]\"r\"(x)::hit); hit:return 0;}",
            "duplicate asm operand",
        ),
        (
            "int f(void){asm goto(\"\"::::); return 0;}",
            "at least one label",
        ),
        (
            "int f(void){asm goto(\"jmp %l[absent]\"::::hit); hit:return 0;}",
            "unknown asm label",
        ),
        (
            "int f(int x){asm goto(\"jmp %l0\"::\"r\"(x)::hit); hit:return 0;}",
            "label operand number",
        ),
        (
            "int f(void){asm goto(\"jmp %l1\"::::hit); hit:return 0;}",
            "label operand number",
        ),
        (
            "int f(void){asm goto(\"jmp %l[hit\"::::hit); hit:return 0;}",
            "unclosed asm label",
        ),
        (
            "int f(void){asm goto(\"jmp %l0\"::::absent); return 0;}",
            "undefined label",
        ),
        (
            "int f(void){asm(\"\"::::hit); hit:return 0;}",
            "goto qualifier",
        ),
        (
            "int f(int n){asm goto(\"\"::::hit); int a[n]; hit:return 0;}",
            "goto enters the scope",
        ),
        (
            "int f(int n){(void)sizeof(({asm goto(\"\"::::hit); 1;})); int a[n]; hit:return 0;}",
            "goto enters the scope",
        ),
    ] {
        let error = compile(source).unwrap_err();
        assert!(
            error.contains(expected),
            "{source}: expected {expected}: {error}"
        );
    }
    let error = keel_c::compile(
        "void f(void){asm goto(\"\"::::hit); hit:;}",
        "aarch64.c",
        keel_c::Options {
            target: Target::Aarch64AppleDarwin,
            debug_info: false,
            ..Default::default()
        },
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("asm goto requires x86-64 Linux"), "{error}");
}
