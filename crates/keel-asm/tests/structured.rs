use keel_asm::{TargetFeatures, assemble_object, assemble_program_object, encode_instruction};
use keel_asm_ir::{FieldId::*, Instruction, Opcode, Program};

#[test]
fn typed_program_mixes_symbols_relocations_data_and_unwind_with_source() {
    let mut program = Program::new();
    program.text(".text\n.globl _answer\n");
    program.label("_answer");
    program.text(".cfi_startproc\n");
    program.instruction(Instruction::new(
        Opcode::MOVZ_32_movewide,
        [(Rd, 0), (imm16, 42), (hw, 0)],
    ));
    program.branch(false, "Lreturn");
    program.text("nop\n");
    program.label("Lreturn");
    program.instruction(Instruction::new(Opcode::RET_64R_branch_reg, [(Rn, 30)]));
    program.text(".cfi_endproc\n.data\n.quad _answer\n.subsections_via_symbols\n");
    let reference = ".text\n.globl _answer\n_answer:\n.cfi_startproc\nmovz w0,#42\nb Lreturn\nnop\nLreturn:\nret\n.cfi_endproc\n.data\n.quad _answer\n.subsections_via_symbols\n";
    assert_eq!(
        assemble_program_object(&program, TargetFeatures::default()).unwrap(),
        assemble_object(reference).unwrap()
    );
}

#[test]
fn direct_fields_still_validate_and_share_cpu_gates() {
    for instruction in [
        Instruction::new(Opcode::MOVZ_64_movewide, [(Rd, 32), (imm16, 0), (hw, 0)]),
        Instruction::new(Opcode::MOVZ_32_movewide, [(Rd, 0), (imm16, 0), (hw, 2)]),
        Instruction::new(Opcode::MOVZ_64_movewide, [(Rd, 0), (Rd, 0), (hw, 0)]),
    ] {
        assert!(encode_instruction(&instruction, TargetFeatures::default()).is_err());
    }
    let instruction = Instruction::new(Opcode::AESE_B_cryptoaes, [(Rd, 0), (Rn, 1)]);
    assert!(
        encode_instruction(&instruction, TargetFeatures::default())
            .unwrap_err()
            .contains("FEAT_AES")
    );
    assert!(encode_instruction(&instruction, TargetFeatures::apple_m5()).is_ok());
    for source in [".data\n", ".byte 0\n"] {
        let mut program = Program::new();
        program.text(source);
        program.instruction(Instruction::new(Opcode::NOP_HI_hints, []));
        assert!(
            assemble_program_object(&program, TargetFeatures::default())
                .unwrap_err()
                .message
                .contains("aligned")
        );
    }
}

#[test]
fn inline_macro_fallback_preserves_direct_words_and_cfi() {
    use keel_asm_ir::{Cfi, Directive};

    let mut program = Program::new();
    program.directive(Directive::Cfi(Cfi::Start));
    program.directive(Directive::Cfi(Cfi::DefCfaOffset(24)));
    program.instruction(Instruction::new(Opcode::NOP_HI_hints, []));
    program.text(".macro extra\nret\n.endm\nextra\n");
    program.directive(Directive::Cfi(Cfi::End));

    let expected =
        assemble_object(".cfi_startproc\n.cfi_def_cfa_offset 24\nnop\nret\n.cfi_endproc\n")
            .unwrap();
    assert_eq!(
        assemble_program_object(&program, TargetFeatures::default()).unwrap(),
        expected
    );

    let mut assembler = keel_asm::ProgramAssembler::new(TargetFeatures::default());
    assembler.push(program);
    assert_eq!(assembler.finish().unwrap(), expected);
}

#[test]
fn typed_backward_branches_preserve_opcode_bits_and_signed_displacements() {
    use keel_asm_ir::SymbolicInstruction as S;

    let mut program = Program::new();
    program.label("Lback");
    program.instruction(Instruction::new(Opcode::NOP_HI_hints, []));
    program.branch(false, "Lback");
    program.branch(true, "Lback");
    program.symbolic(S::Conditional {
        condition: 6,
        target: "Lback".into(),
    });
    program.symbolic(S::Compare {
        register: 19,
        is64: true,
        nonzero: true,
        target: "Lback".into(),
    });
    program.symbolic(S::TestBit {
        register: 7,
        bit: 37,
        nonzero: true,
        target: "Lback".into(),
    });
    let reference = "Lback: nop\nb Lback\nbl Lback\nb.vs Lback\ncbnz x19,Lback\ntbnz x7,#37,Lback";
    assert_eq!(
        assemble_program_object(&program, TargetFeatures::default()).unwrap(),
        assemble_object(reference).unwrap()
    );
}

#[test]
fn oversized_functions_keep_existing_far_branch_relaxation() {
    let body = "nop\\n".repeat(265_000);
    let source = format!(
        "func @big(i64) -> i64 {{\nblock0(v0: i64):\n v1 = iconst.i64 0\n v2 = icmp.eq v0, v1\n brif v2, block2, block1\nblock1:\n asm \"{body}\", \"\"()\n jump block2\nblock2:\n return v0\n}}\n"
    );
    let module = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let text = keel_codegen::compile(&module, keel_codegen::Target::Aarch64AppleDarwin).unwrap();
    let program =
        keel_codegen::compile_program(&module, keel_codegen::Target::Aarch64AppleDarwin).unwrap();
    assert!(
        program.stats().instructions > 0,
        "oversized function must retain native instructions"
    );
    assert_eq!(
        assemble_program_object(&program, TargetFeatures::default()).unwrap(),
        assemble_object(&text).unwrap()
    );
}

#[test]
fn macro_fallback_does_not_turn_invalid_structured_symbols_into_source() {
    for item in [
        keel_asm_ir::Item::Label("bad:\nnop\nLend".into()),
        keel_asm_ir::Item::Branch {
            link: false,
            target: "Lend\nnop\nLend:".into(),
        },
    ] {
        let mut program = Program::new();
        program.text(".rept 1\nnop\n.endr\n");
        program.items.push(item);
        assert!(
            assemble_program_object(&program, TargetFeatures::default())
                .unwrap_err()
                .message
                .contains("invalid symbol")
        );
    }
}

#[test]
fn fully_structured_metadata_and_symbolic_instructions_match_source() {
    use keel_asm_ir::{
        Cfi, Directive as D, Expression as E, PageKind, SectionKind, SymbolicInstruction as S,
    };
    let mut p = Program::new();
    p.directive(D::Section {
        segment: "__TEXT".into(),
        name: "__text".into(),
        kind: SectionKind::Data,
    });
    p.directive(D::File {
        index: 1,
        path: b"Lkeel_metadata_a \"quoted\" file.c".to_vec(),
    });
    p.directive(D::Global("_entry".into()));
    p.directive(D::Align(2));
    p.label("_entry");
    p.directive(D::Cfi(Cfi::Start));
    p.directive(D::Cfi(Cfi::DefCfa {
        register: 31,
        offset: 16,
    }));
    p.directive(D::Cfi(Cfi::Offset {
        register: 72,
        offset: -8,
    }));
    p.directive(D::Loc {
        file: 1,
        line: 7,
        column: 2,
        prologue_end: true,
    });
    p.symbolic(S::Conditional {
        condition: 0,
        target: "Lend".into(),
    });
    p.symbolic(S::Compare {
        register: 1,
        is64: false,
        nonzero: true,
        target: "Lend".into(),
    });
    p.symbolic(S::TestBit {
        register: 1,
        bit: 63,
        nonzero: true,
        target: "Lend".into(),
    });
    p.symbolic(S::TestBit {
        register: 31,
        bit: 7,
        nonzero: false,
        target: "Lend".into(),
    });
    p.symbolic(S::Address {
        register: 2,
        target: "Lend".into(),
    });
    for kind in [PageKind::Direct, PageKind::Got, PageKind::ThreadLocal] {
        p.symbolic(S::PageAddress {
            register: 3,
            kind,
            target: "_external".into(),
        });
        p.symbolic(S::PageOffset {
            register: 3,
            base: 3,
            load: kind != PageKind::Direct,
            kind,
            target: "_external".into(),
        });
    }
    p.label("Lend");
    p.instruction(Instruction::new(Opcode::RET_64R_branch_reg, [(Rn, 30)]));
    p.directive(D::Cfi(Cfi::End));
    p.directive(D::Section {
        segment: "__DATA".into(),
        name: "__data".into(),
        kind: SectionKind::Data,
    });
    p.label("Ldata");
    p.directive(D::Integer {
        width: 8,
        expression: E::symbol("_entry"),
        got: false,
    });
    p.directive(D::Leb {
        signed: false,
        expression: E::difference("Ldata_end", "Ldata"),
    });
    p.directive(D::Leb {
        signed: true,
        expression: E::constant(-129),
    });
    p.directive(D::CString(b"hi\n".to_vec()));
    p.directive(D::Bytes(vec![0, 255]));
    p.directive(D::Space(3));
    p.label("Ldata_end");
    p.directive(D::Set {
        name: "Lsize".into(),
        expression: E::difference("Ldata_end", "Ldata"),
    });
    p.directive(D::Integer {
        width: 4,
        expression: E::symbol("Lsize"),
        got: false,
    });
    p.directive(D::ZeroFill {
        symbol: "_zero".into(),
        size: 32,
        alignment: 4,
        thread_local: false,
    });
    p.directive(D::ZeroFill {
        symbol: "_tls".into(),
        size: 8,
        alignment: 3,
        thread_local: true,
    });
    p.directive(D::SubsectionsViaSymbols);
    let source = r#".text
.file 1 "Lkeel_metadata_a \"quoted\" file.c"
.globl _entry
.p2align 2
_entry:
.cfi_startproc
.cfi_def_cfa sp, 16
.cfi_offset d8, -8
.loc 1 7 2 prologue_end
b.eq Lend
cbnz w1, Lend
tbnz x1, #63, Lend
tbz wzr, #7, Lend
adr x2, Lend
adrp x3, _external@PAGE
add x3, x3, _external@PAGEOFF
adrp x3, _external@GOTPAGE
ldr x3, [x3, _external@GOTPAGEOFF]
adrp x3, _external@TLVPPAGE
ldr x3, [x3, _external@TLVPPAGEOFF]
Lend:
ret
.cfi_endproc
.data
Ldata:
.quad _entry
.uleb128 Ldata_end-Ldata
.sleb128 -129
.asciz "hi\n"
.byte 0,255
.space 3
Ldata_end:
Lsize = Ldata_end-Ldata
.long Lsize
.zerofill __DATA,__bss,_zero,32,4
.tbss _tls,8,3
.subsections_via_symbols
"#;
    assert_eq!(p.stats().text_bytes, 0);
    let expected = assemble_object(source).unwrap();
    assert_eq!(
        assemble_program_object(&p, TargetFeatures::default()).unwrap(),
        expected
    );
    // Force preprocessing to exercise validated serialization of every new kind.
    p.text(".rept 0\nnop\n.endr\n");
    assert_eq!(
        assemble_program_object(&p, TargetFeatures::default()).unwrap(),
        expected
    );
}

#[test]
fn invalid_typed_metadata_and_symbols_are_rejected_with_and_without_macro_fallback() {
    use keel_asm_ir::{
        Cfi, Directive as D, Expression as E, Item, PageKind, SymbolicInstruction as S,
    };
    let invalid = [
        Item::Directive(D::Global("bad\nnop".into())),
        Item::Directive(D::Integer {
            width: 3,
            expression: E::constant(0),
            got: false,
        }),
        Item::Directive(D::Integer {
            width: 8,
            expression: E::symbol("bad\nnop"),
            got: false,
        }),
        Item::Directive(D::Cfi(Cfi::DefCfa {
            register: 96,
            offset: 0,
        })),
        Item::Directive(D::Align(17)),
        Item::Directive(D::Loc {
            file: 1,
            line: 1,
            column: 0,
            prologue_end: false,
        }),
        Item::Symbolic(S::Conditional {
            condition: 16,
            target: "Lend".into(),
        }),
        Item::Symbolic(S::Compare {
            register: 32,
            is64: true,
            nonzero: false,
            target: "Lend".into(),
        }),
        Item::Symbolic(S::Address {
            register: 0,
            target: "bad\nnop".into(),
        }),
        Item::Symbolic(S::PageOffset {
            register: 0,
            base: 0,
            load: false,
            kind: PageKind::Got,
            target: "_x".into(),
        }),
    ];
    for fallback in [false, true] {
        for item in &invalid {
            let mut p = Program::new();
            if fallback {
                p.text(".rept 0\nnop\n.endr\n");
            }
            p.items.push(item.clone());
            p.label("Lend");
            assert!(
                assemble_program_object(&p, TargetFeatures::default()).is_err(),
                "{item:?}, fallback={fallback}"
            );
        }
    }
}

#[test]
fn partial_cfa_updates_are_typed_for_both_targets() {
    use keel_asm_ir::{Cfi, Directive};
    for x86 in [false, true] {
        let mut p = Program::new();
        p.text(".text\nf:\n");
        p.directive(Directive::Cfi(Cfi::Start));
        p.directive(Directive::Cfi(Cfi::DefCfaOffset(16)));
        p.directive(Directive::Cfi(Cfi::DefCfaRegister(if x86 {
            6
        } else {
            29
        })));
        p.text("ret\n");
        p.directive(Directive::Cfi(Cfi::End));
        let source = format!(
            ".text\nf:\n.cfi_startproc\n.cfi_def_cfa_offset 16\n.cfi_def_cfa_register {}\nret\n.cfi_endproc\n",
            if x86 { "rbp" } else { "x29" }
        );
        if x86 {
            assert_eq!(
                keel_asm::x86::assemble_program_object(&p).unwrap(),
                keel_asm::x86::assemble_object(&source).unwrap()
            );
        } else {
            assert_eq!(
                assemble_program_object(&p, TargetFeatures::default()).unwrap(),
                assemble_object(&source).unwrap()
            );
        }
    }
}

/// Assembling consecutive chunks must equal assembling their concatenation,
/// including the statement positions reported for errors.
fn chunked(
    program: &Program,
    target: keel_asm::Target,
    split: impl Fn(usize) -> bool,
) -> Result<Vec<u8>, keel_asm::Error> {
    let mut assembler = keel_asm::ObjectAssembler::for_target(target)?;
    let mut chunk = Program::new();
    for (index, item) in program.items.iter().enumerate() {
        chunk.items.push(item.clone());
        if split(index) {
            assembler.push(std::mem::take(&mut chunk));
        }
    }
    assembler.push(chunk);
    assembler.finish()
}

/// [`chunked`] for Mach-O with every chunk encoded apart from the assembler,
/// as a codegen worker encodes one function.
fn encoded(program: &Program, split: impl Fn(usize) -> bool) -> Result<Vec<u8>, keel_asm::Error> {
    let features = TargetFeatures::default();
    let mut assembler = keel_asm::ProgramAssembler::new(features);
    let mut chunk = Program::new();
    for (index, item) in program.items.iter().enumerate() {
        chunk.items.push(item.clone());
        if split(index) {
            let chunk = std::mem::take(&mut chunk);
            assembler.push_encoded(keel_asm::EncodedProgram::encode(chunk, features));
        }
    }
    // Plain and encoded pushes mix: a caller encodes only some chunks.
    assembler.push(chunk);
    assembler.finish()
}

#[test]
#[should_panic(expected = "feature mismatch")]
fn encoded_programs_keep_the_features_of_their_assembler() {
    let features = TargetFeatures::default().with_sve();
    keel_asm::ProgramAssembler::new(TargetFeatures::default())
        .push_encoded(keel_asm::EncodedProgram::encode(Program::new(), features));
}

#[test]
fn incremental_assembly_matches_whole_programs_and_diagnostics() {
    let source = "static const char *names[] = {\"a\", \"bc\"};\nint counter = 3;\n\
        int pick(int i) { switch (i) { case 0: return 7; case 1: return 9; case 2: return 11; case 3: return 2; default: return names[i & 1][0]; } }\n\
        long sum(long *p, int n) { long s = 0; for (int i = 0; i < n; i++) s += p[i] * counter; return s; }\n\
        int main(void) { long v[4] = {1, 2, 3, 4}; return pick((int)sum(v, 4)) + counter; }\n";
    for target in keel_asm::Target::NATIVE {
        let x86 = target == keel_asm::Target::X86_64LinuxGnu;
        let options = keel_c::Options {
            target,
            ..Default::default()
        };
        let module = keel_c::compile(source, "chunks.c", options).unwrap();
        let program = keel_codegen::compile_program(&module, target).unwrap();
        let whole = keel_asm::assemble_program_for(target, &program).unwrap();
        let mut streamed = Vec::new();
        let pipeline = keel_codegen::CodegenPipeline {
            selector: &keel_codegen::SelectionTier::Covers,
            allocator: &keel_codegen::regalloc::AllocationTier::Full,
        };
        keel_codegen::compile_program_chunks_with_pipeline(&module, target, &pipeline, &mut |p| {
            streamed.push(p)
        })
        .unwrap();
        assert!(streamed.len() > 3);
        let mut joined = Program::new();
        streamed.into_iter().for_each(|p| joined.append(p));
        assert_eq!(joined, program);
        let macho = target == keel_asm::Target::Aarch64AppleDarwin;
        for every in [1, 2, 7, usize::MAX] {
            assert_eq!(
                chunked(&program, target, |i| i % every == 0).unwrap(),
                whole,
                "{target:?}"
            );
            if macho {
                assert_eq!(encoded(&program, |i| i % every == 0).unwrap(), whole);
            }
        }
        // An instruction after data cannot be aligned: report the same item.
        let mut bad = program;
        let at = bad.items.len() / 2;
        bad.items.insert(
            at,
            keel_asm_ir::Item::Directive(keel_asm_ir::Directive::Bytes(vec![0])),
        );
        bad.items
            .insert(at + 1, keel_asm_ir::Item::Label("Lkeel_misaligned".into()));
        bad.items.insert(
            at + 2,
            if x86 {
                keel_asm_ir::Item::Label("Lkeel_misaligned".into())
            } else {
                keel_asm_ir::Item::Instruction(Instruction::new(Opcode::NOP_HI_hints, []))
            },
        );
        let expected = keel_asm::assemble_program_for(target, &bad).unwrap_err();
        for every in [1, 3, usize::MAX] {
            let error = chunked(&bad, target, |i| i % every == 0).unwrap_err();
            assert_eq!(
                (error.line, &error.message),
                (expected.line, &expected.message),
                "{target:?}"
            );
            if macho {
                let error = encoded(&bad, |i| i % every == 0).unwrap_err();
                assert_eq!(
                    (error.line, &error.message),
                    (expected.line, &expected.message)
                );
            }
        }
    }
    let wasm = keel_asm::Target::Wasm32UnknownUnknown;
    assert!(keel_asm::ObjectAssembler::for_target(wasm).is_err());
    assert!(keel_asm::assemble_program_for(wasm, &Program::new()).is_err());
    assert!(keel_asm::assemble_source_for(wasm, "").is_err());
}

#[test]
fn incremental_locations_and_literals_preserve_values_and_statement_numbers() {
    use keel_asm_ir::{Directive as D, Expression};

    let target = keel_asm::Target::Aarch64AppleDarwin;
    let integer = |width, value| D::Integer {
        width,
        expression: Expression::constant(value),
        got: false,
    };
    let location = |file| D::Loc {
        file,
        line: 70_000,
        column: 80_000,
        prologue_end: true,
    };
    let mut p = Program::new();
    p.directive(D::File {
        index: 1,
        path: b"test.c".to_vec(),
    });
    p.directive(location(1));
    for _ in 0..2 {
        p.instruction(Instruction::new(Opcode::NOP_HI_hints, []));
    }
    for bad in [integer(1, 256), location(65_536), integer(3, 0)] {
        let mut invalid = p.clone();
        invalid.directive(bad);
        let expected = keel_asm::assemble_program_for(target, &invalid).unwrap_err();
        for actual in [
            chunked(&invalid, target, |_| true).unwrap_err(),
            encoded(&invalid, |_| true).unwrap_err(),
        ] {
            assert_eq!(actual.line, 5);
            assert_eq!(actual.message, expected.message);
        }
    }
    p.directive(integer(4, i32::MIN.into()));
    p.directive(integer(8, u64::MAX.into()));
    let expected = keel_asm::assemble_program_for(target, &p).unwrap();
    assert_eq!(chunked(&p, target, |_| true).unwrap(), expected);
    assert_eq!(encoded(&p, |_| true).unwrap(), expected);
    p.text(".rept 0\nnop\n.endr\n");
    assert_eq!(chunked(&p, target, |_| true).unwrap(), expected);
    assert_eq!(encoded(&p, |_| true).unwrap(), expected);
}

#[test]
fn incremental_macro_fallback_preserves_encoded_words() {
    let mut program = Program::new();
    program.instruction(Instruction::new(Opcode::NOP_HI_hints, []));
    program.text(".macro extra\nret\n.endm\nextra\n");
    program.instruction(Instruction::new(Opcode::NOP_HI_hints, []));
    for every in [1, usize::MAX] {
        assert_eq!(
            chunked(&program, keel_asm::Target::Aarch64AppleDarwin, |i| i
                % every
                == 0)
            .unwrap(),
            assemble_object("nop\nret\nnop\n").unwrap()
        );
    }
}

#[test]
fn incremental_owned_unit_moves_payloads_and_relocates_across_chunks() {
    let mut assembler =
        keel_asm::ObjectAssembler::for_target(keel_asm_ir::Target::Aarch64AppleDarwin).unwrap();
    for text in [
        ".globl _main\n_main:\nb _other\n",
        ".globl _other\n_other:\nret\n.data\n.quad _main+8\n",
    ] {
        let mut chunk = Program::new();
        chunk.text(text);
        assembler.push(chunk);
    }
    let object = assembler.finish_object().unwrap();
    assert!(object.symbols.iter().any(|s| s.name == "_other"));
    assert!(object.sections.iter().any(|s| !s.fixups.is_empty()));
    assert_eq!(
        keel_object::Object::decode(&object.encode().unwrap()).unwrap(),
        object
    );

    let assembly = keel_asm::assemble(".globl _main\n_main:\nret\n").unwrap();
    let pointer = assembly.text.as_ptr();
    let object = assembly.into_object().unwrap();
    assert_eq!(object.sections[0].data.as_ptr(), pointer);
}

#[test]
fn restored_cfi_registers_match_source_in_both_encodings() {
    use keel_asm_ir::{Cfi, Directive};
    // Compact DW_CFA_restore and extended DW_CFA_restore_extended boundaries.
    for register in [0, 30, 63, 64, 95] {
        let mut program = Program::new();
        program.text(".text\nf:\n");
        program.directive(Directive::Cfi(Cfi::Start));
        program.directive(Directive::Cfi(Cfi::Offset {
            register,
            offset: -8,
        }));
        program.text("nop\n");
        program.directive(Directive::Cfi(Cfi::Restore(register)));
        program.text("ret\n");
        program.directive(Directive::Cfi(Cfi::End));
        let source = format!(
            ".text\nf:\n.cfi_startproc\n.cfi_offset {register}, -8\nnop\n.cfi_restore {register}\nret\n.cfi_endproc\n"
        );
        assert_eq!(
            assemble_program_object(&program, TargetFeatures::default()).unwrap(),
            assemble_object(&source).unwrap()
        );
        assert_eq!(
            keel_asm::x86::assemble_program_object(&program).unwrap(),
            keel_asm::x86::assemble_object(&source).unwrap()
        );
    }
}

#[test]
fn typed_cfi_restore_rejects_bad_registers_and_missing_procedures() {
    use keel_asm_ir::{Cfi, Directive};
    for register in [96, 255] {
        let mut program = Program::new();
        program.text(".text\nf:\n");
        program.directive(Directive::Cfi(Cfi::Start));
        program.directive(Directive::Cfi(Cfi::Restore(register)));
        program.text("ret\n");
        program.directive(Directive::Cfi(Cfi::End));
        assert!(assemble_program_object(&program, TargetFeatures::default()).is_err());
        assert!(keel_asm::x86::assemble_program_object(&program).is_err());
    }
    let mut program = Program::new();
    program.directive(Directive::Cfi(Cfi::Restore(30)));
    assert!(assemble_program_object(&program, TargetFeatures::default()).is_err());
    assert!(keel_asm::x86::assemble_program_object(&program).is_err());
}
