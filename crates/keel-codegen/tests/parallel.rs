use keel_codegen::{CodegenPipeline, SelectionTier, Target, parallel, regalloc::AllocationTier};
use std::num::NonZeroUsize;

#[test]
fn darwin_quoted_names_match_across_text_structured_and_compact_objects() {
    use object::{Object, ObjectSymbol};

    let module = keel_ir::parse(
        r#"
data @"zero: size" = align 8 { zero 8 }
data @"value: x,y" = align 8 { b"\x2a", zero 7 }
decl @"external: call"()
func @"get: value"(i32) -> ptr {
block0(v0: i32):
    brif v0, block1, block2
block1:
    call @"external: call"()
    v1 = symbol_addr @"value: x,y"
    return v1
block2:
    v2 = symbol_addr @"zero: size"
    return v2
}
"#,
    )
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    let target = Target::Aarch64AppleDarwin;
    let request = keel_codegen::Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Full,
        },
    );
    let text = request.text(&module).unwrap();
    let bytes = keel_asm::assemble_source_for(target, &text).unwrap();
    let program = request.program(&module).unwrap();
    assert_eq!(
        keel_asm::assemble_program_for(target, &program).unwrap(),
        bytes
    );
    let mut assembler = keel_asm::ProgramAssembler::new(Default::default());
    request
        .program_chunks(&module, &mut |p| assembler.push(p))
        .unwrap();
    assert_eq!(assembler.finish().unwrap(), bytes);
    let file = object::File::parse(bytes.as_slice()).unwrap();
    for name in [
        "_get: value",
        "_value: x,y",
        "_zero: size",
        "_external: call",
    ] {
        assert!(
            file.symbols().any(|sym| sym.name() == Ok(name)),
            "missing symbol {name:?}"
        );
    }
}

fn options<'a>(
    target: Target,
    selector: &'a (dyn keel_codegen::InstructionSelector + Sync),
    allocator: &'a AllocationTier,
    emission: keel_codegen::EmissionOptions,
    workers: usize,
    budget: usize,
) -> parallel::Options<'a> {
    parallel::Options {
        target,
        pipeline: parallel::Pipeline {
            selector,
            allocator,
        },
        emission,
        pools: None,
        workers: NonZeroUsize::new(workers).unwrap(),
        budget: NonZeroUsize::new(budget).unwrap(),
    }
}

/// [`parallel::program_chunks`] with each job on its own scoped thread.
fn threaded(
    module: &keel_ir::Module,
    options: parallel::Options<'_>,
    sink: &mut dyn FnMut(keel_asm_ir::Program),
) -> Result<(), keel_codegen::CodegenError> {
    std::thread::scope(|scope| {
        parallel::program_chunks(
            module,
            options,
            &|job| {
                scope.spawn(move || job.run());
            },
            sink,
        )
    })
}

#[test]
fn darwin_size_sequences_match_across_parallel_outputs() {
    use std::fmt::Write;

    let mut source = String::from("decl @side(i64) -> i64 cc(c)\n");
    for i in 0..24 {
        writeln!(
            source,
            "func @caller{i}(ptr, i64) -> i64 cc(c) frame_pointer {{
block0(v0:ptr, v1:i64):
 brif v1, block1, block2
block1:
 v2 = load.i64 trap_ub v0"
        )
        .unwrap();
        let mut accumulator = 2;
        // Exceed the translation-unit savings floor with shared loads and
        // arithmetic. The first worker owns sites before any other body.
        for step in 1..=120 {
            let offset = accumulator + 1;
            let pointer = offset + 1;
            let word = offset + 2;
            let result = offset + 3;
            writeln!(
                source,
                " v{offset} = iconst.i64 {bytes}
 v{pointer} = ptradd v0,v{offset}
 v{word} = load.i64 trap_ub v{pointer}
 v{result} = xor v{accumulator},v{word}",
                bytes = step * 8
            )
            .unwrap();
            accumulator = result;
        }
        let returned = accumulator + 1;
        let constant = accumulator + 2;
        writeln!(
            source,
            " v{returned} = call @side(v{accumulator})
 return v{returned}
block2:
 v{constant} = iconst.i64 {i}
 return v{constant}
}}"
        )
        .unwrap();
    }
    let module = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let target = Target::Aarch64AppleDarwin;
    let mut emission = keel_codegen::EmissionOptions::default();
    emission.goal = keel_codegen::CodegenGoal::Size;
    let config = options(
        target,
        &SelectionTier::Full,
        &AllocationTier::Full,
        emission,
        3,
        3,
    );
    let serial = keel_codegen::Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Full,
        },
    )
    .emission(emission);
    let text = serial.text(&module).unwrap();
    assert!(
        text.split_once("_caller1:")
            .unwrap()
            .0
            .contains("bl\t_keel$sequence_"),
        "{text}"
    );
    let bytes = keel_asm::assemble_source_for(target, &text).unwrap();
    assert_eq!(
        bytes,
        keel_asm::assemble_program_for(target, &serial.program(&module).unwrap()).unwrap()
    );
    let mut program = keel_asm_ir::Program::new();
    threaded(&module, config, &mut |part| program.append(part)).unwrap();
    assert_eq!(
        bytes,
        keel_asm::assemble_program_for(target, &program).unwrap()
    );
    let mut growing = keel_asm_ir::Program::new();
    let polls = std::cell::Cell::new(0);
    std::thread::scope(|scope| {
        parallel::program_chunks_growing(
            &module,
            config,
            &|job| {
                scope.spawn(move || job.run());
            },
            &|requested| {
                let poll = polls.get();
                polls.set(poll + 1);
                if poll == 0 { 0 } else { requested }
            },
            &mut |part| growing.append(part),
        )
    })
    .unwrap();
    assert_eq!(polls.get(), 2);
    assert_eq!(
        bytes,
        keel_asm::assemble_program_for(target, &growing).unwrap()
    );
    let mut threaded_text = String::new();
    std::thread::scope(|scope| {
        parallel::text_chunks(
            &module,
            config,
            &|job| {
                scope.spawn(move || job.run());
            },
            &mut |part| threaded_text.push_str(part),
        )
    })
    .unwrap();
    assert_eq!(text, threaded_text);
}

#[test]
fn ordered_chunks_match_serial_for_both_backends_and_tiers() {
    let module = keel_ir::parse(include_str!(
        "../../../suite/ir/llvm_import_fast_fixtures/fast.keel"
    ))
    .unwrap();
    for target in [
        Target::X86_64LinuxGnu,
        Target::Aarch64AppleDarwin,
        Target::Aarch64LinuxGnu,
    ] {
        for selector in [SelectionTier::Covers, SelectionTier::Full] {
            let pipeline = CodegenPipeline {
                selector: &selector,
                allocator: &AllocationTier::Full,
            };
            let mut reference = Vec::new();
            keel_codegen::Request::new(target, pipeline)
                .program_chunks(&module, &mut |p| reference.push(format!("{p:?}")))
                .unwrap();
            for (workers, budget) in [(1, 1), (3, 1), (3, 8)] {
                let mut actual = Vec::new();
                threaded(
                    &module,
                    options(
                        target,
                        &selector,
                        &AllocationTier::Full,
                        Default::default(),
                        workers,
                        budget,
                    ),
                    &mut |p| actual.push(format!("{p:?}")),
                )
                .unwrap();
                assert_eq!(
                    actual, reference,
                    "target {target:?}, {workers} workers, budget {budget}"
                );
            }
        }
    }
}

fn compare(source: &str, target: Target) {
    let module = keel_ir::parse(source).unwrap();
    compare_module(&module, target);
}

fn compare_module(module: &keel_ir::Module, target: Target) {
    compare_policy(module, target, Default::default(), AllocationTier::Full);
}

fn compare_policy(
    module: &keel_ir::Module,
    target: Target,
    emission: keel_codegen::EmissionOptions,
    allocator: AllocationTier,
) {
    let selector = SelectionTier::Full;
    let pipeline = CodegenPipeline {
        selector: &selector,
        allocator: &allocator,
    };
    let mut reference = Vec::new();
    let mut reference_program = keel_asm_ir::Program::new();
    let result = keel_codegen::Request::new(target, pipeline)
        .emission(emission)
        .program_chunks(module, &mut |p| {
            reference.push(format!("{p:?}"));
            reference_program.append(p);
        });
    for (workers, budget) in [(1, 1), (4, 2), (4, 8)] {
        let mut actual = Vec::new();
        let mut program = keel_asm_ir::Program::new();
        let got = threaded(
            module,
            options(target, &selector, &allocator, emission, workers, budget),
            &mut |p| {
                actual.push(format!("{p:?}"));
                program.append(p);
            },
        );
        assert_eq!(got, result, "error order on {target:?}");
        assert_eq!(actual, reference, "callback order on {target:?}");
        if got.is_ok() {
            assert_eq!(
                keel_asm::assemble_program_for(target, &program),
                keel_asm::assemble_program_for(target, &reference_program),
                "object output on {target:?}"
            );
        }
    }
    // Chunks that workers may map join to the same program. Their
    // boundaries may differ.
    for (workers, budget) in [(1, 1), (4, 2), (4, 64)] {
        let mut program = keel_asm_ir::Program::new();
        let got = std::thread::scope(|scope| {
            parallel::program_chunks_mapped(
                module,
                options(target, &selector, &allocator, emission, workers, budget),
                &|job| {
                    scope.spawn(move || job.run());
                },
                None,
                &|p| p,
                &mut |chunk| match chunk {
                    parallel::Chunk::Program(p) | parallel::Chunk::Mapped(p) => program.append(p),
                },
            )
        });
        assert_eq!(got, result, "mapped error order on {target:?}");
        assert_eq!(program, reference_program, "mapped items on {target:?}");
    }
    if target == Target::X86_64LinuxGnu {
        let streamed = keel_codegen::Request::new(target, pipeline)
            .emission(emission)
            .assemble_x86(
                module,
                keel_asm::x86::ProgramAssembler::new(Default::default()),
                Box::new(|name: &str| {
                    Err(format!(
                        ".incbin `{name}` requires an explicit binary-input resolver"
                    ))
                }),
            );
        match (&result, streamed) {
            (Ok(()), Ok(assembler)) => assert_eq!(
                assembler.finish(),
                keel_asm::assemble_program_for(target, &reference_program),
                "streamed object output"
            ),
            (Err(error), Err(streamed)) => assert_eq!(&streamed, error, "streamed error"),
            (result, streamed) => panic!("streamed {:?}, chunked {result:?}", streamed.err()),
        }
    }
    let mut reference_text = Vec::new();
    let text_result = keel_codegen::Request::new(target, pipeline)
        .emission(emission)
        .text_chunks(module, &mut |t| reference_text.push(t.to_owned()));
    for (workers, budget) in [(1, 1), (4, 2), (4, 8)] {
        let mut actual = Vec::new();
        let got = std::thread::scope(|scope| {
            parallel::text_chunks(
                module,
                options(target, &selector, &allocator, emission, workers, budget),
                &|job| {
                    scope.spawn(move || job.run());
                },
                &mut |t| actual.push(t.to_owned()),
            )
        });
        assert_eq!(got, text_result, "text error order on {target:?}");
        assert_eq!(actual, reference_text, "text pieces on {target:?}");
    }
}

#[test]
fn snapshot_corpus_preserves_chunks_errors_objects_and_text() {
    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/programs");
    let mut files: Vec<_> = std::fs::read_dir(directory)
        .unwrap()
        .map(|p| p.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "keel"))
        .collect();
    files.sort();
    for file in files {
        let source = std::fs::read_to_string(&file).unwrap();
        for target in [Target::X86_64LinuxGnu, Target::Aarch64AppleDarwin] {
            compare(&source, target);
        }
    }
}

#[test]
fn profile_capture_uses_serial_route() {
    let module = keel_ir::parse(include_str!(
        "../../../suite/ir/llvm_import_fast_fixtures/fast.keel"
    ))
    .unwrap();
    let (result, report) = keel_codegen::backend_profile::capture(|| {
        parallel::program_chunks(
            &module,
            options(
                Target::X86_64LinuxGnu,
                &SelectionTier::Full,
                &AllocationTier::Full,
                Default::default(),
                4,
                8,
            ),
            &|_| panic!("profile capture must remain serial"),
            &mut |_| {},
        )
    });
    result.unwrap();
    assert!(!report.functions.is_empty());
}

#[test]
fn earlier_source_error_wins_over_later_native_error() {
    compare(
        r#"
func @first() {
entry:
 asm "vpxord %zmm0,%zmm0,%zmm0", "~{xmm0}"()
 return
}
func @later() {
entry:
 asm "", "~{zmm31}"()
 return
}
"#,
        Target::X86_64LinuxGnu,
    );
}

#[test]
fn debug_lifecycle_weak_and_odr_remain_coordinator_owned() {
    let source = include_str!("../../../suite/ir/llvm_import_fast_fixtures/fast.keel");
    let mut module = keel_ir::parse(source).unwrap();
    module.functions[0].attrs.constructor = true;
    module.functions[0].local = false;
    module.functions[0].weak_odr = true;
    for debug in [false, true] {
        if debug {
            module.files.push("parallel.c".into());
        }
        for target in [Target::X86_64LinuxGnu, Target::Aarch64AppleDarwin] {
            compare_module(&module, target);
            let mut emission = keel_codegen::EmissionOptions::default();
            emission.function_sections = true;
            compare_policy(&module, target, emission, AllocationTier::Full);
        }
    }
}

#[test]
fn dwarf_subprogram_batches_match_contiguous_output() {
    use keel_asm_ir::{Directive, Item};

    let mut module = keel_ir::parse(
        r#"
file f0 = "locations.c"
dtype dt0 = base "long" signed 8
func @def(i64) -> i64 cc(c) {
    ss0 = stack_slot 8, align 8
    dscope ds0
    dparam "arg" dt0 ss0
    dvar "inner" dt0 ss0 in ds0
    dvalue "copy" dt0 v0 in ds0
block0(v0:i64):
    v1 = stack_addr ss0 !f0:1:5
    store v0,v1 !f0:2:5 ds0
    v2 = load.i64 v1 !f0:3:5 ds0
    v3 = iadd v0, v2 !f0:4:5
    return v3 !f0:4:5
}
"#,
    )
    .unwrap();
    let function = module.functions.pop().unwrap();
    module.functions = (0..257)
        .map(|index| {
            let mut function = function.clone();
            function.name = format!("subprogram{index}");
            function
        })
        .collect();
    keel_ir::verify_module(&module).unwrap();

    for target in [
        Target::Aarch64AppleDarwin,
        Target::Aarch64LinuxGnu,
        Target::X86_64LinuxGnu,
    ] {
        let request = keel_codegen::Request::new(
            target,
            CodegenPipeline {
                selector: &SelectionTier::Full,
                allocator: &AllocationTier::Full,
            },
        );
        let program = request.program(&module).unwrap();
        let bytes = keel_asm::assemble_program_for(target, &program).unwrap();
        let mut assembler = keel_asm::ObjectAssembler::for_target(target).unwrap();
        let mut debug_chunks = 0;
        request.program_chunks(&module, &mut |chunk| {
            debug_chunks += usize::from(chunk.items.iter().any(|item| {
                matches!(item, Item::Directive(Directive::CString(name)) if name.starts_with(b"subprogram"))
            }));
            assembler.push(chunk);
        }).unwrap();
        assert!(debug_chunks > 1, "{target:?}");
        assert_eq!(assembler.finish().unwrap(), bytes, "{target:?}");
        let mut text = String::new();
        request
            .text_chunks(&module, &mut |chunk| text.push_str(chunk))
            .unwrap();
        assert!(text.contains("debug_loc"));
        assert_eq!(text, request.text(&module).unwrap(), "{target:?}");
    }
}

#[test]
fn caller_owned_pool_can_run_the_workers() {
    use std::sync::{Arc, Mutex, mpsc};
    let module = keel_ir::parse(include_str!(
        "../../../suite/ir/llvm_import_fast_fixtures/fast.keel"
    ))
    .unwrap();
    std::thread::scope(|scope| {
        let (sender, receiver) = mpsc::channel::<parallel::Job<'_>>();
        let receiver = Arc::new(Mutex::new(receiver));
        // Fewer pool threads than workers: a queued worker starts late and
        // finds nothing left to compile.
        for _ in 0..2 {
            let receiver = Arc::clone(&receiver);
            scope.spawn(move || {
                loop {
                    let job = receiver.lock().unwrap().recv();
                    match job {
                        Ok(job) => job.run(),
                        Err(_) => break,
                    }
                }
            });
        }
        let mut chunks = 0;
        parallel::program_chunks(
            &module,
            options(
                Target::Aarch64AppleDarwin,
                &SelectionTier::Full,
                &AllocationTier::Full,
                Default::default(),
                3,
                2,
            ),
            &|job| sender.send(job).unwrap(),
            &mut |_| chunks += 1,
        )
        .unwrap();
        assert!(chunks > 2);
        drop(sender);
    });
}

#[test]
fn main_pressure_scheduler_and_adaptive_allocator_preserve_parallel_output() {
    let module = keel_ir::parse(include_str!("programs/compact_frame.keel")).unwrap();
    let mut emission = keel_codegen::EmissionOptions::default();
    emission.pressure_schedule = true;
    for target in [Target::X86_64LinuxGnu, Target::Aarch64AppleDarwin] {
        compare_policy(&module, target, emission, AllocationTier::Full);
        #[cfg(feature = "experimental-regalloc")]
        compare_policy(&module, target, emission, AllocationTier::Adaptive);
    }
}

#[test]
fn empty_module_keeps_final_callback() {
    compare("", Target::X86_64LinuxGnu);
    compare("", Target::Aarch64AppleDarwin);
}

#[test]
fn unused_signature_is_validated_before_dispatch_or_output() {
    let mut module = keel_ir::parse("func @main() {\nentry:\n return\n}\n").unwrap();
    let declaration = keel_ir::parse("decl @unused(i32x16)\n").unwrap();
    module.functions[0].import_signature(declaration.decls[0].sig.clone());
    for target in [Target::X86_64LinuxGnu, Target::Aarch64AppleDarwin] {
        let error = parallel::program_chunks(
            &module,
            options(
                target,
                &SelectionTier::Full,
                &AllocationTier::Full,
                Default::default(),
                4,
                8,
            ),
            &|_| panic!("invalid unused signatures must fail before dispatch"),
            &mut |_| panic!("invalid unused signatures must fail before output"),
        )
        .unwrap_err();
        assert!(error.message.contains("SIMD"), "{error}");
    }
}

/// Records which functions selection has started, and panics on one name.
struct Watch {
    started: std::sync::Mutex<std::collections::HashSet<String>>,
    panic_on: Option<&'static str>,
}
impl Watch {
    fn new(panic_on: Option<&'static str>) -> Self {
        Self {
            started: Default::default(),
            panic_on,
        }
    }
    fn start(&self, function: &keel_ir::Function) {
        assert_ne!(
            Some(function.name.as_str()),
            self.panic_on,
            "selector panic"
        );
        self.started.lock().unwrap().insert(function.name.clone());
    }
    fn count(&self) -> usize {
        self.started.lock().unwrap().len()
    }
}
impl std::fmt::Debug for Watch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Watch")
    }
}
impl keel_codegen::InstructionSelector for Watch {
    fn name(&self) -> &'static str {
        "watch"
    }
    fn select(
        &self,
        function: &keel_ir::Function,
        target: keel_codegen::select::Target,
        folds: &dyn Fn(&keel_ir::InstData) -> Vec<keel_ir::Value>,
    ) -> keel_codegen::select::Selection {
        self.start(function);
        keel_codegen::InstructionSelector::select(&SelectionTier::Full, function, target, folds)
    }
    fn select_with_uses(
        &self,
        function: &keel_ir::Function,
        target: keel_codegen::select::Target,
        folds: &dyn Fn(&keel_ir::InstData) -> Vec<keel_ir::Value>,
        uses: &[u8],
    ) -> keel_codegen::select::Selection {
        self.start(function);
        keel_codegen::InstructionSelector::select_with_uses(
            &SelectionTier::Full,
            function,
            target,
            folds,
            uses,
        )
    }
}

#[test]
fn workers_stay_within_the_budget_and_sinks_stay_on_the_caller() {
    let source: String = (0..17)
        .map(|i| format!("func @f{i}() {{\nentry:\n return\n}}\n"))
        .collect();
    let module = keel_ir::parse(&source).unwrap();
    let caller = std::thread::current().id();
    let watch = Watch::new(None);
    let spawned = std::cell::Cell::new(0);
    let mut chunks = 0;
    std::thread::scope(|scope| {
        parallel::program_chunks(
            &module,
            options(
                Target::X86_64LinuxGnu,
                &watch,
                &AllocationTier::Full,
                Default::default(),
                4,
                3,
            ),
            &|job| {
                assert_eq!(std::thread::current().id(), caller);
                spawned.set(spawned.get() + 1);
                scope.spawn(move || job.run());
            },
            &mut |_| {
                assert_eq!(std::thread::current().id(), caller);
                chunks += 1;
                // The sink's own function and up to 3 more have started.
                assert!(
                    watch.count() <= (chunks + 3).min(17),
                    "{} started after {chunks} chunks",
                    watch.count()
                );
            },
        )
        .unwrap();
    });
    assert_eq!(spawned.get(), 4);
    assert_eq!(watch.count(), 17);
    assert_eq!(
        chunks, 18,
        "one chunk per function and final module metadata"
    );
}

#[test]
fn mapped_chunks_stay_within_the_budget_and_workers_map_for_a_slow_sink() {
    const COUNT: usize = 96;
    const BUDGET: usize = 16;
    let source: String = (0..COUNT)
        .map(|i| format!("func @f{i}() {{\nentry:\n return\n}}\n"))
        .collect();
    let module = keel_ir::parse(&source).unwrap();
    let caller = std::thread::current().id();
    for target in [Target::X86_64LinuxGnu, Target::Aarch64AppleDarwin] {
        let watch = Watch::new(None);
        let mut reference = keel_asm_ir::Program::new();
        keel_codegen::Request::new(
            target,
            CodegenPipeline {
                selector: &SelectionTier::Full,
                allocator: &AllocationTier::Full,
            },
        )
        .program_chunks(&module, &mut |p| reference.append(p))
        .unwrap();
        let mut program = keel_asm_ir::Program::new();
        let mut chunks = 0;
        let mut on_workers = 0;
        // The jobs borrow the map, so it outlives their scope.
        let map = |p| {
            assert_ne!(std::thread::current().id(), caller);
            p
        };
        std::thread::scope(|scope| {
            parallel::program_chunks_mapped(
                &module,
                options(
                    target,
                    &watch,
                    &AllocationTier::Full,
                    Default::default(),
                    2,
                    BUDGET,
                ),
                &|job| {
                    scope.spawn(move || job.run());
                },
                None,
                &map,
                &mut |chunk| {
                    assert_eq!(std::thread::current().id(), caller);
                    let (chunk, mapped) = match chunk {
                        parallel::Chunk::Program(chunk) => (chunk, false),
                        parallel::Chunk::Mapped(chunk) => (chunk, true),
                    };
                    if chunks == 0 {
                        // Hold the first chunk until the workers have used
                        // the whole budget: finished functions then wait.
                        while watch.count() < BUDGET {
                            std::thread::yield_now();
                        }
                    }
                    chunks += 1;
                    on_workers += usize::from(mapped);
                    assert!(
                        watch.count() <= (chunks + BUDGET).min(COUNT),
                        "{} started after {chunks} chunks",
                        watch.count()
                    );
                    program.append(chunk);
                },
            )
            .unwrap();
        });
        assert_eq!(program, reference, "{target:?}");
        // More functions waited than there are workers, so on AArch64 a
        // worker mapped its own. x86-64 maps on the caller.
        assert_eq!(
            on_workers != 0,
            target == Target::Aarch64AppleDarwin,
            "{target:?}: {on_workers} of {chunks} chunks"
        );
    }
}

#[test]
fn dropped_jobs_and_worker_panics_propagate() {
    let module = keel_ir::parse("func @f() {\nentry:\n return\n}\n").unwrap();
    for drop_jobs in [false, true] {
        let watch = Watch::new(Some("f"));
        let mut chunks = 0;
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            std::thread::scope(|scope| {
                parallel::program_chunks(
                    &module,
                    options(
                        Target::X86_64LinuxGnu,
                        &watch,
                        &AllocationTier::Full,
                        Default::default(),
                        2,
                        3,
                    ),
                    &|job| {
                        if !drop_jobs {
                            scope.spawn(move || job.run());
                        }
                    },
                    &mut |_| chunks += 1,
                )
            })
        }))
        .unwrap_err();
        let message = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or_default();
        let expected = if drop_jobs {
            "every codegen job must run"
        } else {
            "selector panic"
        };
        assert!(message.contains(expected), "{message}");
        assert_eq!(chunks, 0, "nothing reaches the sink before the failure");
    }
}

#[test]
fn size_jump_tables_beside_module_assembly_match_across_outputs() {
    let cases: Vec<_> = (0..8)
        .map(|case| format!("{case}: block{}", case + 2))
        .collect();
    let mut source = format!(
        "module_asm \".set COUNT, 0\"
decl @side(i64) -> i64 cc(c)
func @dispatch(i64) -> i64 cc(c) {{
block0(v0: i64):
 switch v0, block1, [{}]
block1:
 return v0
",
        cases.join(", ")
    );
    for case in 0..8 {
        let value = 2 * case + 1;
        source += &format!(
            "block{}:\n v{value} = iconst.i64 {}\n v{} = call @side(v{value})\n return v{}\n",
            case + 2,
            100 * case + 7,
            value + 1,
            value + 1
        );
    }
    let module = keel_ir::parse(&(source + "}\n")).unwrap();
    let target = Target::X86_64LinuxGnu;
    let mut emission = keel_codegen::EmissionOptions::default();
    emission.goal = keel_codegen::CodegenGoal::Size;
    compare_policy(&module, target, emission, AllocationTier::Full);
    let request = keel_codegen::Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Full,
        },
    )
    .emission(emission);
    let text = request.text(&module).unwrap();
    assert!(text.contains(".short"), "{text}");
    assert_eq!(
        keel_asm::assemble_source_for(target, &text),
        keel_asm::assemble_program_for(target, &request.program(&module).unwrap())
    );
}
