//! Unwind emission changes metadata, not instruction bytes or user assembly.
use keel_codegen::{
    CodegenPipeline, EmissionOptions, SelectionTier, Target, UnwindTables, regalloc::AllocationTier,
};
use object::{Object, ObjectSection};

const SOURCE: &str = "decl @external(i64) -> i64\nfunc @leaf(i64) -> i64 cc(fast) local {\nblock0(v0:i64):\n v1 = iconst.i64 3\n v2 = iadd v0, v1\n return v2\n}\nfunc @chain(i64) -> i64 cc(fast) local {\nblock0(v0:i64):\n v1 = call @leaf(v0)\n return v1\n}\nfunc @root(i64) -> i64 {\nblock0(v0:i64):\n v1 = call @chain(v0)\n v2 = call @external(v1)\n v3 = iadd v0, v2\n return v3\n}\n";

fn options(policy: UnwindTables) -> EmissionOptions {
    let mut result = EmissionOptions::default();
    result.unwind_tables = policy;
    result
}

fn assemble(program: &keel_asm_ir::Program, target: Target) -> Vec<u8> {
    keel_asm::assemble_program_for(target, program).unwrap()
}

#[test]
fn text_typed_and_chunks_agree_and_only_optional_frame_metadata_disappears() {
    let module = keel_ir::parse(SOURCE).unwrap();
    for target in [
        Target::X86_64LinuxGnu,
        Target::Aarch64LinuxGnu,
        Target::Aarch64AppleDarwin,
    ] {
        for selection in [
            SelectionTier::Baseline,
            SelectionTier::Trees,
            SelectionTier::Full,
        ] {
            for allocation in [AllocationTier::Fast, AllocationTier::Full] {
                let pipeline = CodegenPipeline {
                    selector: &selection,
                    allocator: &allocation,
                };
                let default =
                    keel_codegen::compile_with_pipeline(&module, target, &pipeline).unwrap();
                let explicit = keel_codegen::Request::new(target, pipeline)
                    .emission(Default::default())
                    .text(&module)
                    .unwrap();
                assert_eq!(default, explicit);
                assert!(default.contains(".cfi_startproc"));
                let mut objects = Vec::new();
                for policy in [UnwindTables::All, UnwindTables::RequiredOnly] {
                    let text = keel_codegen::Request::new(target, pipeline)
                        .emission(options(policy))
                        .text(&module)
                        .unwrap();
                    assert_eq!(
                        text.contains(".cfi_"),
                        policy == UnwindTables::All,
                        "{target:?}/{selection:?}/{allocation:?}: {text}"
                    );
                    let program = keel_codegen::Request::new(target, pipeline)
                        .emission(options(policy))
                        .program(&module)
                        .unwrap();
                    let bytes = assemble(&program, target);
                    let source_bytes = keel_asm::assemble_source_for(target, &text).unwrap();
                    assert_eq!(bytes, source_bytes, "{target:?}/{policy:?}");
                    let mut chunks = keel_asm_ir::Program::new();
                    keel_codegen::Request::new(target, pipeline)
                        .emission(options(policy))
                        .program_chunks(&module, &mut |p| chunks.append(p))
                        .unwrap();
                    assert_eq!(bytes, assemble(&chunks, target));
                    let file = object::File::parse(bytes.as_slice()).unwrap();
                    let unwind_name = if target == Target::Aarch64AppleDarwin {
                        "__compact_unwind"
                    } else {
                        ".eh_frame"
                    };
                    assert_eq!(
                        file.section_by_name(unwind_name).is_some(),
                        policy == UnwindTables::All
                    );
                    objects.push(bytes);
                }
                let enabled = object::File::parse(objects[0].as_slice()).unwrap();
                let disabled = object::File::parse(objects[1].as_slice()).unwrap();
                let text_name = if target == Target::Aarch64AppleDarwin {
                    "__text"
                } else {
                    ".text"
                };
                assert_eq!(
                    enabled.section_by_name(text_name).unwrap().data().unwrap(),
                    disabled.section_by_name(text_name).unwrap().data().unwrap(),
                    "{target:?}/{selection:?}/{allocation:?}"
                );
            }
        }
    }
}

#[test]
fn explicit_module_assembly_cfi_survives() {
    let mut module = keel_ir::parse(SOURCE).unwrap();
    module.assembly.push(
        ".text\n.globl user_function\nuser_function:\n.cfi_startproc\nret\n.cfi_endproc\n".into(),
    );
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Full,
    };
    let program = keel_codegen::Request::new(Target::X86_64LinuxGnu, pipeline)
        .emission(options(UnwindTables::RequiredOnly))
        .program(&module)
        .unwrap();
    assert!(!program.items.iter().any(|item| matches!(
        item,
        keel_asm_ir::Item::Directive(keel_asm_ir::Directive::Cfi(_))
    )));
    let bytes = assemble(&program, Target::X86_64LinuxGnu);
    let file = object::File::parse(bytes.as_slice()).unwrap();
    assert!(file.section_by_name(".eh_frame").is_some());
}

#[test]
fn x86_rsp_frame_tracks_normal_and_tail_exits() {
    let module = keel_ir::parse(
        "decl @inspect(ptr) -> i64
        decl @target(i64, i64, i64, i64, i64, i64, i64) -> i64
        func @mixed(i64, i64, i64, i64, i64, i64, i64) -> i64 {
            ss0 = stack_slot 8, align 8
        block0(v0:i64, v1:i64, v2:i64, v3:i64, v4:i64, v5:i64, v6:i64):
            v7 = stack_addr ss0
            store v6, v7
            brif v0, block1, block2
        block1:
            v8 = call @inspect(v7)
            v9 = iadd v8, v6
            return v9
        block2:
            return_call @target(v6, v5, v4, v3, v2, v1, v0)
        }",
    )
    .unwrap();
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Bounded,
    };
    let target = Target::X86_64LinuxGnu;
    let mut emission = EmissionOptions::default();
    emission.x86_omit_frame_pointer = true;
    let request = keel_codegen::Request::new(target, pipeline).emission(emission);
    let text = request.text(&module).unwrap();
    assert!(!text.contains("\tmov\trbp, rsp"), "{text}");
    assert!(text.contains("\t.cfi_def_cfa 7, 8"), "{text}");
    assert_eq!(
        text.matches("\t.cfi_def_cfa_offset 8\n").count(),
        2,
        "{text}"
    );
    assert!(text.contains("\tcall\t\"inspect\"@PLT"), "{text}");
    assert!(text.contains("\tjmp\t\"target\"@PLT"), "{text}");
    let program = request.program(&module).unwrap();
    assert_eq!(
        keel_asm::assemble_source_for(target, &text).unwrap(),
        assemble(&program, target)
    );
}

#[test]
fn x86_bounded_rsp_frame_saves_allocated_rbp() {
    let module = keel_ir::parse(
        "decl @observe()
        func @across_call(i64, i64, i64, i64, i64, i64) -> i64 {
        block0(v0:i64, v1:i64, v2:i64, v3:i64, v4:i64, v5:i64):
            call @observe()
            v6 = iadd v0, v1
            v7 = iadd v6, v2
            v8 = iadd v7, v3
            v9 = iadd v8, v4
            v10 = iadd v9, v5
            return v10
        }",
    )
    .unwrap();
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Bounded,
    };
    let target = Target::X86_64LinuxGnu;
    let mut emission = EmissionOptions::default();
    emission.x86_omit_frame_pointer = true;
    let text = keel_codegen::Request::new(target, pipeline)
        .emission(emission)
        .text(&module)
        .unwrap();
    assert!(
        text.contains("\tpush\trbp\n\t.cfi_def_cfa_offset 24\n\t.cfi_offset 6, -24"),
        "{text}"
    );
    assert!(
        text.contains("\tpop\trbp\n\t.cfi_def_cfa_offset 16\n\t.cfi_restore 6"),
        "{text}"
    );
    assert!(!text.contains("\tmov\trbp, rsp"), "{text}");
}

#[test]
fn required_exception_frames_are_retained() {
    let module = keel_ir::parse(include_str!("programs/exceptions.keel")).unwrap();
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Full,
    };
    let required = keel_codegen::Request::new(Target::Aarch64AppleDarwin, pipeline)
        .emission(options(UnwindTables::RequiredOnly))
        .program(&module)
        .unwrap();
    let all =
        keel_codegen::compile_program_with_pipeline(&module, Target::Aarch64AppleDarwin, &pipeline)
            .unwrap();
    assert_eq!(
        assemble(&required, Target::Aarch64AppleDarwin),
        assemble(&all, Target::Aarch64AppleDarwin)
    );
    assert!(required.items.iter().any(|item| matches!(
        item,
        keel_asm_ir::Item::Directive(keel_asm_ir::Directive::Cfi(keel_asm_ir::Cfi::Personality(
            _
        )))
    )));

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        use std::{fs, process::Command};
        let dir =
            std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("required-unwind-exceptions");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("exceptions.o"),
            assemble(&required, Target::Aarch64AppleDarwin),
        )
        .unwrap();
        let result = Command::new("/usr/bin/clang++")
            .args(["-std=c++17", "exceptions.o"])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/programs/exceptions.cpp"
            ))
            .args(["-o", "exceptions"])
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            Command::new(dir.join("exceptions"))
                .status()
                .unwrap()
                .success()
        );
        fs::remove_dir_all(dir).unwrap();
    }
}

/// The CFA is correct at each return, between the return and the next block,
/// and between an AArch64 prologue's first two instructions.
#[test]
fn unwind_rows_cover_prologues_and_epilogues() {
    let source = "decl @external(i64) -> i64 cc(c)
func @root(i64) -> i64 cc(c) frame_pointer {
block0(v0: i64):
 v1 = call @external(v0)
 brif v1, block1, block2
block1:
 v2 = call @external(v1)
 v3 = iadd v1, v2
 return v3
block2:
 v4 = call @external(v0)
 brif v4, block3, block4
block3:
 return v0
block4:
 trap
}
";
    let module = keel_ir::parse(source).unwrap();
    for (target, restored, returned) in [
        (
            Target::X86_64LinuxGnu,
            "\t.cfi_def_cfa 7, 8",
            "\t.cfi_def_cfa 6, 16",
        ),
        (
            Target::Aarch64LinuxGnu,
            "\t.cfi_def_cfa 31, 0",
            "\t.cfi_def_cfa x29, 16",
        ),
    ] {
        let mut resumed = 0;
        for goal in [
            keel_codegen::CodegenGoal::Speed,
            keel_codegen::CodegenGoal::Size,
        ] {
            let mut options = EmissionOptions::default();
            options.goal = goal;
            let request = keel_codegen::Request::new(
                target,
                CodegenPipeline {
                    selector: &SelectionTier::Full,
                    allocator: &AllocationTier::Full,
                },
            )
            .emission(options);
            let text = request.text(&module).unwrap();
            assert_eq!(
                keel_asm::assemble_source_for(target, &text).unwrap(),
                assemble(&request.program(&module).unwrap(), target)
            );
            let lines: Vec<_> = text
                .lines()
                .filter(|line| !line.starts_with("\t#") && !line.starts_with("\t//"))
                .collect();
            for (at, line) in lines.iter().enumerate() {
                let code = line.trim_start();
                if code == "leave" || code == "pop\trbp" || code.starts_with("ldp\tx29, x30") {
                    assert_eq!(lines[at + 1], restored, "{text}");
                }
                if code == "ret" && !lines[at + 1].ends_with("_end:") {
                    resumed += 1;
                    assert_eq!(lines[at + 1], returned, "{text}");
                }
                if code.starts_with("stp\tx29, x30") {
                    assert_eq!(lines[at + 1], "\t.cfi_def_cfa_offset 16", "{text}");
                }
            }
        }
        assert_ne!(resumed, 0, "{target:?}");
    }
}

/// Frames that only push registers need new rows after a return as well, and a
/// register popped from an AArch64 frame is no longer found below `sp`.
#[test]
fn unwind_rows_follow_popped_registers() {
    let source = "decl @external(i64) -> i64 cc(c)
func @root(i64) -> i64 cc(c) {
block0(v0: i64):
 v1 = call @external(v0)
 brif v1, block1, block2
block1:
 v2 = call @external(v0)
 return v2
block2:
 v3 = call @external(v1)
 v4 = iadd v0, v3
 return v4
}
";
    let module = keel_ir::parse(source).unwrap();
    for target in [Target::X86_64LinuxGnu, Target::Aarch64LinuxGnu] {
        let pipeline = CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Full,
        };
        let mut options = EmissionOptions::default();
        options.goal = keel_codegen::CodegenGoal::Size;
        let request = keel_codegen::Request::new(target, pipeline).emission(options);
        let text = request.text(&module).unwrap();
        assert!(!text.contains("rbp"), "{text}");
        let lines: Vec<_> = text.lines().map(str::trim_start).collect();
        let (mut resumed, mut popped) = (0, 0);
        for (at, line) in lines.iter().enumerate() {
            let next = lines.get(at + 1).unwrap_or(&"");
            if *line == "ret" && !next.ends_with("_end:") {
                resumed += 1;
                assert!(next.starts_with(".cfi_def_cfa"), "{text}");
            }
            // Saved pairs load from fixed offsets below x29, which stays the
            // CFA register until the frame record's pop.
            let restore = line.starts_with("ldr\tx") || line.starts_with("ldp\tx");
            if restore && line.contains("[x29, #-") {
                popped += 1;
                assert!(next.starts_with(".cfi_restore x"), "{text}");
            }
            if *line == "ldp\tx29, x30, [sp], #16" {
                assert_eq!(lines[at - 1], "mov\tsp, x29", "{text}");
                assert!(next.starts_with(".cfi_def_cfa 31, 0"), "{text}");
            }
        }
        assert_ne!(resumed, 0, "{text}");
        assert_eq!(popped != 0, target == Target::Aarch64LinuxGnu, "{text}");
    }
}
