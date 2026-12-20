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

    let object = assemble(&required, Target::Aarch64AppleDarwin);
    // Every frame has a compact encoding, so the program below unwinds
    // through saved register pairs without a DWARF entry.
    assert!(compact_encodings(&object).iter().all(|e| e & MODE != DWARF));
    assert!(compact_encodings(&object).iter().any(|e| e & HAS_LSDA != 0));
    assert!(!has_eh_frame(&object));
    run_exceptions("required-unwind-exceptions", &object, &[]);
}

const MODE: u32 = 0x0f00_0000;
const DWARF: u32 = 0x0300_0000;
const HAS_LSDA: u32 = 0x4000_0000;

fn compact_encodings(object: &[u8]) -> Vec<u32> {
    let file = object::File::parse(object).unwrap();
    let section = file.section_by_name("__compact_unwind").unwrap();
    let records = section.data().unwrap().as_chunks::<32>().0;
    let encoding = |record: &[u8; 32]| u32::from_le_bytes(record[12..16].try_into().unwrap());
    records.iter().map(encoding).collect()
}

fn has_eh_frame(object: &[u8]) -> bool {
    let file = object::File::parse(object).unwrap();
    file.section_by_name("__eh_frame").is_some()
}

/// Links `object`, built from `programs/exceptions.keel`, with its C++ driver
/// and runs the result.
fn run_exceptions(name: &str, object: &[u8], flags: &[&str]) {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        use std::{fs, process::Command};
        let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("exceptions.o"), object).unwrap();
        let result = Command::new("/usr/bin/clang++")
            .args(["-std=c++17", "exceptions.o"])
            .args(flags)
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
        // A miscompiled edge copy can make the program loop, so a run that
        // takes this long is ended and fails.
        let mut program = Command::new(dir.join("exceptions")).spawn().unwrap();
        let start = std::time::Instant::now();
        let status = loop {
            if let Some(status) = program.try_wait().unwrap() {
                break status;
            }
            if start.elapsed() > std::time::Duration::from_secs(60) {
                program.kill().unwrap();
                program.wait().unwrap();
                panic!("{name} is still running after a minute");
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert!(status.success(), "{name}: {status}");
        fs::remove_dir_all(dir).unwrap();
    }
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    let _ = (name, object, flags);
}

/// The copies of an unwind edge sit after the function's last block. They
/// carry the line of their invoke, not the line that block ends with.
#[test]
fn unwind_edge_copies_carry_the_line_of_their_invoke() {
    let source = "file f0 = \"edges.src\"\n\
        decl @__gxx_personality_v0()\n\
        decl @__cxa_begin_catch(ptr) -> ptr\n\
        decl @__cxa_end_catch()\n\
        decl @may(i64) -> i64\n\
        func @edges(i64, i64) -> i64 personality @__gxx_personality_v0 {\n\
        block0(v0: i64, v1: i64):\n brif v1, block1, block2 !f0:2:1\n\
        block1:\n v2 = iadd v0, v1 !f0:4:1\n v3 = invoke @may(v0), block3(v3), block4(v0, v1) !f0:5:1\n\
        block2:\n v4 = isub v0, v1 !f0:7:1\n v5 = invoke @may(v1), block3(v5), block4(v1, v0) !f0:8:1\n\
        block3(v6: i64):\n return v6 !f0:10:1\n\
        block4(v7: i64, v8: i64):\n v9, v10 = landingpad catch null !f0:12:1\n\
        \x20v11 = call @__cxa_begin_catch(v9) !f0:13:1\n call @__cxa_end_catch() !f0:14:1\n\
        \x20v12 = isub v7, v8 !f0:15:1\n return v12 !f0:16:1\n}\n";
    let module = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    for allocation in [AllocationTier::Fast, AllocationTier::Full] {
        let pipeline = CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &allocation,
        };
        let text = keel_codegen::Request::new(Target::Aarch64AppleDarwin, pipeline)
            .text(&module)
            .unwrap();
        // The two invokes pass the same values in opposite orders, so at
        // least one of them has copies to make.
        let mut lines = text.lines().map(str::trim);
        let mut copies = 0;
        while let Some(label) = lines.next() {
            let line = match label {
                "Ledges_inst2_unwind:" => ".loc\t1 5 1",
                "Ledges_inst4_unwind:" => ".loc\t1 8 1",
                _ => continue,
            };
            assert_eq!(lines.next(), Some(line), "{text}");
            copies += 1;
        }
        assert_ne!(copies, 0, "{text}");
    }
}

/// Every call site names the first action of its own landing pad, whatever the
/// order of the calls and the pads.
#[test]
fn call_sites_name_the_actions_of_their_landing_pads() {
    let clauses = [
        "catch null",
        "cleanup",
        "catch @_ZTIi, cleanup",
        "cleanup",
        "catch @_ZTIi, catch null",
    ];
    // Two bytes per clause, and none for a pad that only cleans up.
    let actions = [1, 0, 3, 0, 7];
    // The pads that the calls unwind to, in code order.
    let calls = [2, 0, 1, 4, 3, 2, 4];
    let mut source = "decl @__gxx_personality_v0()\ndecl data @_ZTIi\ndecl @may()\n\
        func @pads() -> i32 personality @__gxx_personality_v0 {\n"
        .to_owned();
    for (i, pad) in calls.iter().enumerate() {
        source += &format!(
            "block{i}:\n invoke @may(), block{}, block{}\n",
            i + 1,
            20 + pad
        );
    }
    source += &format!("block{}:\n v0 = iconst.i32 0\n return v0\n", calls.len());
    for (i, clauses) in clauses.iter().enumerate() {
        let [exception, selector] = [10 * i + 1, 10 * i + 2];
        source += &format!(
            "block{}:\n v{exception}, v{selector} = landingpad {clauses}\n return v{selector}\n",
            20 + i
        );
    }
    source += "}\n";
    let module = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Full,
    };
    let text = keel_codegen::Request::new(Target::Aarch64AppleDarwin, pipeline)
        .text(&module)
        .unwrap();
    let table = text.split_once("_cst_begin:").unwrap().1;
    let table = table.split_once("_cst_end:").unwrap().0;
    // Only an action is a plain number.
    let found: Vec<u32> = table
        .lines()
        .filter_map(|line| line.trim().strip_prefix(".uleb128")?.trim().parse().ok())
        .collect();
    assert_eq!(found, calls.map(|pad| actions[pad]), "{text}");
}

/// Darwin frames hold callee-saved registers in the pairs and the order that
/// compact unwind encodes: an odd register brings its partner, and the
/// lower-numbered one sits at the higher address.
#[test]
fn darwin_saved_registers_take_compact_unwind() {
    let module = keel_ir::parse(
        "decl @external(i64) -> i64\n\
         func @one(i64) -> i64 {\nblock0(v0:i64):\n v1 = call @external(v0)\n v2 = iadd v0, v1\n return v2\n}\n\
         func @three(i64, i64, i64) -> i64 {\nblock0(v0:i64, v1:i64, v2:i64):\n v3 = call @external(v0)\n v4 = iadd v3, v0\n v5 = iadd v4, v1\n v6 = iadd v5, v2\n return v6\n}\n\
         func @float(i64, f64) -> f64 {\nblock0(v0:i64, v1:f64):\n v2 = call @external(v0)\n v3 = sitofp.f64 v2\n v4 = fadd v3, v1\n return v4\n}\n\
         func @local(i64) -> i64 {\n ss0 = stack_slot 16, align 8\nblock0(v0:i64):\n v1 = stack_addr ss0\n v2 = ptrtoint.i64 v1\n v3 = call @external(v2)\n v4 = iadd v0, v3\n return v4\n}\n",
    )
    .unwrap();
    for (selection, allocation) in [
        (SelectionTier::Full, AllocationTier::Full),
        (SelectionTier::Baseline, AllocationTier::Fast),
    ] {
        let pipeline = CodegenPipeline {
            selector: &selection,
            allocator: &allocation,
        };
        let request = keel_codegen::Request::new(Target::Aarch64AppleDarwin, pipeline);
        let object = assemble(
            &request.program(&module).unwrap(),
            Target::Aarch64AppleDarwin,
        );
        let encodings = compact_encodings(&object);
        assert!(!has_eh_frame(&object), "{selection:?}: {encodings:x?}");
        if allocation == AllocationTier::Full {
            // Frame mode with x19/x20, with x19/x20 and x21/x22, and with d8/d9.
            // Adding local storage keeps the first function's encoding
            // even when the prologue allocates the whole frame at once.
            assert_eq!(
                encodings,
                [0x0400_0001, 0x0400_0003, 0x0400_0100, 0x0400_0001]
            );
            let text = request.text(&module).unwrap();
            assert!(text.contains("stp\tx20, x19, "), "{text}");
            assert!(text.contains("stp\tx22, x21, "), "{text}");
            assert!(text.contains("stp\td9, d8, "), "{text}");
            // The system assembler takes a pair's rules from the higher
            // address down, and keeps a DWARF entry for any other order.
            let rules = "\t.cfi_offset x19, -24\n\t.cfi_offset x20, -32\n";
            assert!(text.contains(rules), "{text}");
        }
    }
    // Linux has no compact encoding to meet, so an odd register stays alone.
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Full,
    };
    let text = keel_codegen::Request::new(Target::Aarch64LinuxGnu, pipeline)
        .text(&module)
        .unwrap();
    assert!(text.contains("str\tx19, "), "{text}");
    assert!(text.contains("stp\tx19, x20, "), "{text}");
}

/// Links `object`, built from `programs/saved_pairs.keel`, with its C driver
/// and runs the result: each function returns what it computes and restores
/// every callee-saved register.
fn run_saved_pairs(name: &str, object: &[u8]) {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        use std::{fs, process::Command};
        let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("saved_pairs.o"), object).unwrap();
        let result = Command::new("/usr/bin/clang")
            .args(["saved_pairs.o", "-o", "saved_pairs"])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/programs/saved_pairs.c"
            ))
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let run = Command::new(dir.join("saved_pairs")).output().unwrap();
        assert!(
            run.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&run.stdout)
        );
        fs::remove_dir_all(dir).unwrap();
    }
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    let _ = (name, object);
}

/// The allocator fills the pairs in order, and later steps empty registers
/// again: a constant built at its copies, a stack address folded into every
/// access, a removed argument copy. The frame saves none of the emptied
/// registers, and those left fill pairs: with each other, or with a register
/// that inline assembly pins, which never moves.
#[test]
fn darwin_frames_fill_pairs_after_registers_empty() {
    use keel_codegen::CodegenGoal;
    const FRAME: u32 = 0x0400_0000;
    const X19_X20: u32 = 0x1;
    const X21_X22: u32 = 0x2;
    const D10_D11: u32 = 0x200;
    let source = include_str!("programs/saved_pairs.keel");
    let module = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    for (name, selector, allocation, goal, pressure_schedule, args, wrap, wide) in [
        // Both dense configurations build the constants of `p_args` at its
        // calls, leave the arguments of `p_wrap` where they arrive and give
        // the shift count of `p_wide` no register.
        (
            "size",
            SelectionTier::Full,
            AllocationTier::Full,
            CodegenGoal::Size,
            false,
            X19_X20,
            0,
            X19_X20,
        ),
        (
            "pressure",
            SelectionTier::Full,
            AllocationTier::Bounded,
            CodegenGoal::Speed,
            true,
            X19_X20,
            0,
            X19_X20,
        ),
        // Without them `p_args` keeps four registers and `p_wrap` one.
        (
            "plain",
            SelectionTier::Full,
            AllocationTier::Full,
            CodegenGoal::Speed,
            false,
            X19_X20 | X21_X22,
            X19_X20,
            X19_X20,
        ),
        // The default selector folds no operand before allocation. `p_wide`
        // then builds its shift count in two registers that nothing reads,
        // and saves them.
        (
            "default",
            SelectionTier::Covers,
            AllocationTier::Full,
            CodegenGoal::Speed,
            false,
            X19_X20 | X21_X22,
            X19_X20,
            X19_X20 | X21_X22,
        ),
    ] {
        let pipeline = CodegenPipeline {
            selector: &selector,
            allocator: &allocation,
        };
        let mut emission = EmissionOptions::default();
        emission.goal = goal;
        emission.pressure_schedule = pressure_schedule;
        let request =
            keel_codegen::Request::new(Target::Aarch64AppleDarwin, pipeline).emission(emission);
        let text = request.text(&module).unwrap();
        let object = assemble(
            &request.program(&module).unwrap(),
            Target::Aarch64AppleDarwin,
        );
        // p_args, p_wrap, p_slot, p_pinned, p_float and p_wide, each in
        // frame mode with the pairs it saves.
        assert_eq!(
            compact_encodings(&object),
            [
                FRAME | args,
                FRAME | wrap,
                FRAME | X19_X20,
                FRAME | X21_X22 | D10_D11,
                FRAME | D10_D11,
                FRAME | wide,
            ],
            "{name}: {text}"
        );
        assert!(!has_eh_frame(&object), "{name}: {text}");
        // The value that crosses the call sits beside the pinned register.
        let pinned = instructions(&text, "p_pinned");
        assert!(pinned.contains(&"mov x22, xzr"), "{name}: {text}");
        assert!(pinned.contains(&"mov\tx21, x0"), "{name}: {text}");
        let float = instructions(&text, "p_float");
        let adds = |line: &&str| line.starts_with("fadd\t") && line.ends_with("d10");
        assert!(float.iter().any(adds), "{name}: {text}");
        run_saved_pairs(&format!("saved-pairs-{name}"), &object);
    }
    // Linux pairs any two registers, so its frames stay as allocated.
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Full,
    };
    let text = keel_codegen::Request::new(Target::Aarch64LinuxGnu, pipeline)
        .text(&module)
        .unwrap();
    assert!(
        instructions(&text, "p_pinned").contains(&"mov\tx19, x0"),
        "{text}"
    );
}

/// A front end with its own personality routine assembles its chunks with
/// `CompactPersonalities::Any` to keep its landing-pad frames out of
/// `__eh_frame`. The default keeps a DWARF entry for each.
#[test]
fn any_personality_takes_compact_unwind_through_the_program_assembler() {
    let source = include_str!("programs/exceptions.keel")
        .replace("__gxx_personality_v0", "keel_test_personality");
    let module = keel_ir::parse(&source).unwrap();
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Full,
    };
    let object = |personalities| {
        let mut assembler = keel_asm::ProgramAssembler::new(Default::default())
            .with_compact_personalities(personalities);
        keel_codegen::Request::new(Target::Aarch64AppleDarwin, pipeline)
            .program_chunks(&module, &mut |chunk| assembler.push(chunk))
            .unwrap();
        assembler.finish().unwrap()
    };
    let canonical = object(keel_asm::CompactPersonalities::Canonical);
    let any = object(keel_asm::CompactPersonalities::Any);
    let landing_pads = source.matches(" personality @").count();
    let count = |object: &[u8], accept: fn(u32) -> bool| {
        let encodings = compact_encodings(object);
        encodings.into_iter().filter(|&e| accept(e)).count()
    };
    assert!(has_eh_frame(&canonical));
    assert_eq!(count(&canonical, |e| e & MODE == DWARF), landing_pads);
    assert_eq!(count(&canonical, |e| e & HAS_LSDA != 0), 0);
    assert!(!has_eh_frame(&any));
    assert_eq!(count(&any, |e| e & MODE == DWARF), 0);
    assert_eq!(count(&any, |e| e & HAS_LSDA != 0), landing_pads);
    let text = |object: &[u8]| {
        let file = object::File::parse(object).unwrap();
        file.section_by_name("__text")
            .unwrap()
            .data()
            .unwrap()
            .to_vec()
    };
    assert_eq!(text(&canonical), text(&any));
    run_exceptions(
        "any-personality-exceptions",
        &any,
        &["-DKEEL_TEST_PERSONALITY"],
    );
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

/// The instructions of `name`, without labels, comments and directives.
fn instructions<'a>(text: &'a str, name: &str) -> Vec<&'a str> {
    let start = text.find(&format!("{name}_begin:\n")).unwrap();
    let body = &text[start..];
    let end = body.find(&format!("{name}_end:\n")).unwrap();
    body[..end]
        .lines()
        .filter(|line| line.starts_with('\t'))
        .map(str::trim)
        .filter(|line| !line.starts_with([';', '/', '#', '.']))
        .collect()
}

/// A call that does not return needs no trap behind it. The last instruction
/// of a function stays, so that the call's return address is inside it.
#[test]
fn aarch64_drops_the_trap_after_a_noreturn_call_except_at_the_function_end() {
    let source = "decl @die(i64) noreturn\n\
        decl @log(i64)\n\
        func @two(i64, i64) -> i64 {\n\
        block0(v0: i64, v1: i64):\n brif v0, block1, block2\n\
        block1:\n call @die(v0)\n trap\n\
        block2:\n brif v1, block3, block4\n\
        block3:\n call @die(v1)\n trap\n\
        block4:\n return v1\n}\n\
        func @returning(i64) -> i64 {\n\
        block0(v0: i64):\n brif v0, block1, block2\n\
        block1:\n call @log(v0)\n trap\n\
        block2:\n brif v0, block3, block4\n\
        block3:\n trap\n\
        block4:\n return v0\n}\n\
        func @divide(i64, i64) -> i64 {\n\
        block0(v0: i64, v1: i64):\n v2 = udiv v0, v1\n brif v2, block1, block2\n\
        block1:\n call @die(v2)\n trap\n\
        block2:\n return v2\n}\n\
        func @only(i64) {\n\
        block0(v0: i64):\n call @die(v0)\n trap\n}\n";
    let module = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    for (target, call) in [
        (Target::Aarch64AppleDarwin, "bl\t_die"),
        (Target::Aarch64LinuxGnu, "bl\tdie"),
    ] {
        for allocation in [AllocationTier::Fast, AllocationTier::Full] {
            let pipeline = CodegenPipeline {
                selector: &SelectionTier::Full,
                allocator: &allocation,
            };
            let text = keel_codegen::compile_with_pipeline(&module, target, &pipeline).unwrap();
            let traps = |name: &str| {
                let body = instructions(&text, name);
                assert_eq!(body.last(), Some(&"brk\t#1"), "{target:?} {name}: {text}");
                body.iter().filter(|line| **line == "brk\t#1").count()
            };
            let two = instructions(&text, "two");
            assert_eq!(two.iter().filter(|line| **line == call).count(), 2);
            // Both calls leave `two`; only the one that ends it keeps a trap.
            assert_eq!(traps("two"), 1, "{target:?}: {text}");
            assert_eq!(two[two.len() - 2], call, "{target:?}: {text}");
            // A callee that may return, and a trap without a call, keep theirs.
            assert_eq!(traps("returning"), 2, "{target:?}: {text}");
            // The shared trap of the division already ends the function.
            assert_eq!(traps("divide"), 1, "{target:?}: {text}");
            assert_eq!(traps("only"), 1, "{target:?}: {text}");
            let program = keel_codegen::Request::new(target, pipeline)
                .program(&module)
                .unwrap();
            assert_eq!(
                assemble(&program, target),
                keel_asm::assemble_source_for(target, &text).unwrap(),
                "{target:?}"
            );
        }
    }
    // x86-64 keeps `ud2`: its late passes read it as the end of a block.
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Full,
    };
    let text =
        keel_codegen::compile_with_pipeline(&module, Target::X86_64LinuxGnu, &pipeline).unwrap();
    assert_eq!(
        instructions(&text, "two")
            .iter()
            .filter(|line| **line == "ud2")
            .count(),
        2,
        "{text}"
    );
}

#[test]
fn x86_guarded_tail_forwards_entry_arguments_before_building_a_frame() {
    let source = "decl @work()
        decl @target(i64, i64) -> i64
        func @dispatch(i64, i64) -> i64 {
        block0(v0:i64, v1:i64):
            v2 = iconst.i64 40
            v3 = icmp.ule v1, v2
            brif v3, block1, block2
        block1:
            return_call @target(v0, v1)
        block2:
            call @work()
            return v0
        }";
    let target = Target::X86_64LinuxGnu;
    let mut emission = EmissionOptions::default();
    emission.x86_omit_frame_pointer = true;
    let request = keel_codegen::Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Full,
        },
    )
    .emission(emission);
    let emit = |src: &str| {
        let m = keel_ir::parse(src).unwrap();
        keel_ir::verify_module(&m).unwrap();
        let text = request.text(&m).unwrap();
        assert_eq!(
            keel_asm::assemble_source_for(target, &text).unwrap(),
            assemble(&request.program(&m).unwrap(), target)
        );
        text
    };
    let text = emit(source);
    let (guard, body) = text.split_once("\tjmp\t\"target\"@PLT").unwrap();
    assert!(guard.contains("\t.cfi_def_cfa 7, 8"), "{text}");
    assert!(guard.contains("\tcmp\trsi, 40\n\tja\t"), "{text}");
    assert!(
        !guard.contains("\tpush\t") && !guard.contains("def_cfa_offset"),
        "{text}"
    );
    assert!(
        body.contains("def_cfa_offset") && body.contains("\tcall\t\"work\""),
        "{text}"
    );
    for fallback in [
        source.replace("@target(v0, v1)", "@target(v1, v0)"),
        source.replace("i64 40", "i64 4294967296"),
        source.replace("v2 = iconst", "call @work()\n v2 = iconst"),
    ] {
        let text = emit(&fallback);
        assert!(!text.contains(".Ldispatch_framed"), "{text}");
    }
}
