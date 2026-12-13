#[path = "x86/x86_amx.rs"]
mod x86_amx;
#[path = "x86/x86_apx.rs"]
mod x86_apx;
#[path = "x86/x86_evex.rs"]
mod x86_evex;
#[path = "x86/x86_formatting.rs"]
mod x86_formatting;
use keel_disasm::x86::{Operand, decode};

#[test]
fn literal_legacy_vex_and_system_witnesses() {
    for (bytes, text) in [
        (&[0x48, 0x89, 0xd8][..], "mov rax, rbx"),
        (&[0x40, 0x88, 0xe0][..], "mov al, spl"),
        (&[0x88, 0xe0][..], "mov al, ah"),
        (&[0x66, 0x41, 0x83, 0xc1, 1][..], "add r9w, 1"),
        (
            &[0x4b, 0x8b, 0x44, 0xec, 0xf0][..],
            "mov rax, qword ptr [r12 + r13*8 - 16]",
        ),
        (
            &[0x67, 0x8b, 0x44, 0x88, 8][..],
            "mov eax, dword ptr [eax + ecx*4 + 8]",
        ),
        (
            &[0x64, 0x48, 0x8b, 0x04, 0x25, 0, 0, 0, 0][..],
            "mov rax, qword ptr fs:[0]",
        ),
        (&[0xc5, 0xf0, 0x58, 0xc2][..], "vaddps xmm0, xmm1, xmm2"),
        (&[0xc4, 0x42, 0xb0, 0xf2, 0xc2][..], "andn r8, r9, r10"),
        (&[0xc5, 0xf8, 0x77][..], "vzeroupper"),
        (&[0x66, 0x48, 0x0f, 0x38, 0xf6, 0xc1][..], "adcx rax, rcx"),
        (&[0xf3, 0x48, 0x0f, 0x38, 0xf6, 0xc1][..], "adox rax, rcx"),
        (&[0x0f, 0x38, 0xc9, 0xc1][..], "sha1msg1 xmm0, xmm1"),
        (
            &[0xc4, 0xe2, 0x71, 0xdc, 0xc2][..],
            "vaesenc xmm0, xmm1, xmm2",
        ),
        (
            &[0xc4, 0xe2, 0x75, 0xdc, 0xc2][..],
            "vaesenc ymm0, ymm1, ymm2",
        ),
        (
            &[0xc4, 0xe3, 0x71, 0x44, 0xc2, 17][..],
            "vpclmulqdq xmm0, xmm1, xmm2, 17",
        ),
        (&[0x0f, 0x01, 0x10][..], "lgdt tbyte ptr [rax]"),
        (
            &[0x43, 0x0f, 0x01, 0x5c, 0x8c, 16][..],
            "lidt tbyte ptr [r12 + r9*4 + 16]",
        ),
        (&[0x0f, 0x01, 0xf8][..], "swapgs"),
        (&[0x0f, 0x01, 0xf9][..], "rdtscp"),
        (&[0x66, 0x41, 0x0f, 0xae, 0xf1][..], "tpause r9d"),
        (&[0x66, 0x41, 0x0f, 0xc7, 0xf9][..], "rdseed r9w"),
        (&[0x41, 0x0f, 0xc7, 0xf9][..], "rdseed r9d"),
        (&[0x49, 0x0f, 0xc7, 0xf9][..], "rdseed r9"),
        (&[0xf3, 0x49, 0x0f, 0xae, 0xc9][..], "rdgsbase r9"),
        (&[0x66, 0x41, 0x0f, 0xc7, 0xf1][..], "rdrand r9w"),
        (&[0x49, 0x0f, 0xae, 0x0c, 0x24][..], "fxrstor64 [r12]"),
        (&[0x0f, 0x0d, 0x09][..], "prefetchw byte ptr [rcx]"),
        (
            &[0x66, 0x45, 0x0f, 0x38, 0x82, 0x0c, 0x24][..],
            "invpcid r9, xmmword ptr [r12]",
        ),
        (&[0x0f, 0x00, 0xd0][..], "lldt ax"),
        (&[0x41, 0x0f, 0x00, 0xd1][..], "lldt r9w"),
        (&[0x0f, 0x00, 0xd8][..], "ltr ax"),
        (&[0x0f, 0x01, 0xf0][..], "lmsw ax"),
        (&[0x41, 0x0f, 0x01, 0x75, 8][..], "lmsw word ptr [r13 + 8]"),
        (
            &[0x43, 0x0f, 0x01, 0x7c, 0x8c, 16][..],
            "invlpg byte ptr [r12 + r9*4 + 16]",
        ),
        (&[0x0f, 0x32][..], "rdmsr"),
        (&[0x0f, 0x30][..], "wrmsr"),
        (&[0xfa][..], "cli"),
        (&[0xfb][..], "sti"),
        (&[0xf4][..], "hlt"),
        (&[0x0f, 0x20, 0xc0][..], "mov rax, cr0"),
        (&[0x0f, 0x21, 0xc0][..], "mov rax, dr0"),
        (&[0x45, 0x0f, 0x20, 0xc0][..], "mov r8, cr8"),
        (&[0x45, 0x0f, 0x22, 0xc7][..], "mov cr8, r15"),
        (&[0x41, 0x0f, 0x23, 0xf9][..], "mov dr7, r9"),
        (&[0x0f, 0x21, 0xe0][..], "mov rax, dr4"),
        (&[0x0f, 0x23, 0xe8][..], "mov dr5, rax"),
        (
            &[0xf0, 0x48, 0x01, 0x18][..],
            "lock add qword ptr [rax], rbx",
        ),
        (&[0xf3, 0x90][..], "pause"),
        (&[0xf3, 0xa4][..], "rep movsb"),
        (&[0xf2, 0xa6][..], "repne cmpsb"),
        (&[0x66, 0xcb][..], "retfw"),
        (&[0x48, 0xcb][..], "retfq"),
        (&[0xff, 0x18][..], "callf fword ptr [rax]"),
        (&[0xd9, 0xe8][..], "fld1"),
        (&[0xc3][..], "ret"),
        // F2 and F3 take priority over 66 outside the one-byte map.
        (
            &[0x66, 0xf2, 0x0f, 0x70, 0xc0, 1][..],
            "pshuflw xmm0, xmm0, 1",
        ),
        (&[0xf3, 0x66, 0x0f, 0x58, 0xc1][..], "addss xmm0, xmm1"),
        (&[0x66, 0xf2, 0x0f, 0x38, 0xf1, 0xc1][..], "crc32 eax, cx"),
        (&[0x65, 0xa4][..], "gs movsb"),
        (&[0x64, 0x67, 0xf3, 0xa4][..], "fs addr32 rep movsb"),
        (&[0x65, 0xaa][..], "stosb"),
        (&[0x67, 0xaa][..], "addr32 stosb"),
        (&[0xf3, 0x48, 0x0f, 0x1e, 0xc8][..], "rdsspq rax"),
        (&[0x0f, 0x09][..], "wbinvd"),
    ] {
        let instruction = decode(bytes, 0x1000).unwrap_or_else(|| panic!("{bytes:02x?}"));
        assert_eq!(instruction.bytes, bytes);
        assert_eq!(instruction.assembly(), text, "{bytes:02x?}");
        for length in 0..bytes.len() {
            assert!(
                decode(&bytes[..length], 0).is_none(),
                "truncated {bytes:02x?} at {length}"
            );
        }
    }
}

#[test]
fn prefixes_that_select_missing_instructions_are_not_ignored() {
    // wbnoinvd, and pshufb with a prefix that makes it undefined
    for bytes in [&[0xf3, 0x0f, 0x09][..], &[0x66, 0xf2, 0x0f, 0x38, 0, 0xc1]] {
        assert!(decode(bytes, 0).is_none(), "{bytes:02x?}");
    }
}

#[test]
fn branch_targets_and_following_instruction_boundaries() {
    let bytes = [0xeb, 0xfe, 0xe8, 1, 0, 0, 0, 0xc3];
    let branch = decode(&bytes, 0x1000).unwrap();
    assert_eq!(branch.operands, [Operand::Target(0x1000)]);
    assert_eq!(branch.bytes.len(), 2);
    let call = decode(&bytes[2..], 0x1002).unwrap();
    assert_eq!(call.operands, [Operand::Target(0x1008)]);
    assert_eq!(call.bytes.len(), 5);
    assert_eq!(decode(&bytes[7..], 0x1007).unwrap().assembly(), "ret");
}

#[test]
fn malformed_and_overlong_inputs_do_not_invent_lengths() {
    for bytes in [
        &[0xf0, 0x01, 0xc0][..],
        &[0xc5, 0xf0, 0x77][..],
        &[0x0f, 0x01][..],
        &[0xc4][..],
        &[0x66, 0xc5, 0xf8, 0x77][..],
    ] {
        assert!(decode(bytes, 0).is_none(), "{bytes:02x?}");
    }
    assert!(decode(&[0x66; 15], 0).is_none());
    let mut overlong = vec![0x66; 15];
    overlong.push(0x90);
    assert!(decode(&overlong, 0).is_none());
    let mut longest = vec![0x66; 14];
    longest.push(0x90);
    assert_eq!(decode(&longest, 0).unwrap().bytes.len(), 15);
}

#[test]
fn arbitrary_short_inputs_are_bounded() {
    // Enumerate every one/two-byte start, including all incomplete prefix and
    // opcode-map combinations. No successful decode can consume absent bytes.
    for first in 0..=255u8 {
        for second in 0..=255u8 {
            let bytes = [first, second];
            if let Some(instruction) = decode(&bytes, 0) {
                assert!(!instruction.bytes.is_empty() && instruction.bytes.len() <= bytes.len());
            }
        }
    }
}

#[test]
fn privileged_fixed_adapters_and_decoder_share_generated_forms() {
    use keel_asm_ir::x86::{FixedOpcode, isa};

    // Literal architectural bytes pin the generated fixed adapter and the
    // form selected by decoding. This checks encoding identity, not execution.
    for (name, bytes) in [
        ("rdmsr", &[0x0f, 0x32][..]),
        ("monitor", &[0x0f, 0x01, 0xc8]),
        ("mwait", &[0x0f, 0x01, 0xc9]),
        ("wrmsr", &[0x0f, 0x30][..]),
        ("clts", &[0x0f, 0x06][..]),
        ("invd", &[0x0f, 0x08][..]),
        ("wbinvd", &[0x0f, 0x09][..]),
        ("cli", &[0xfa][..]),
        ("sti", &[0xfb][..]),
        ("hlt", &[0xf4][..]),
        ("swapgs", &[0x0f, 0x01, 0xf8][..]),
        ("iretq", &[0x48, 0xcf][..]),
    ] {
        assert_eq!(FixedOpcode::parse(name).unwrap().bytes(), bytes, "{name}");
        let decoded = decode(bytes, 0).unwrap();
        assert_eq!(decoded.assembly(), name);
        assert!(
            isa::forms(name)
                .iter()
                .any(|f| std::ptr::eq(f, decoded.form))
        );
    }
}

#[test]
fn system_exit_widths_format_and_reassemble_literal_bytes() {
    use object::{Object, ObjectSection};
    for (bytes, name) in [
        (&[0x0f, 0x35][..], "sysexit"),
        (&[0x48, 0x0f, 0x35][..], "sysexitq"),
        (&[0x0f, 0xaa][..], "rsm"),
        (&[0x0f, 0x07][..], "sysret"),
        (&[0x48, 0x0f, 0x07][..], "sysretq"),
        (&[0x66, 0xcf][..], "iretw"),
    ] {
        let instruction = decode(bytes, 0x1000).unwrap();
        assert_eq!(instruction.bytes, bytes);
        assert_eq!(instruction.assembly(), name);
        let encoded = keel_asm::x86::assemble_object(&instruction.assembly()).unwrap();
        let object = object::File::parse(encoded.as_slice()).unwrap();
        assert_eq!(
            object.section_by_name(".text").unwrap().data().unwrap(),
            bytes
        );
    }
}

#[test]
fn selector_queries_keep_pinned_decoded_register_views() {
    use object::{Object, ObjectSection};

    // The accepted r16 source spelling does not change the pinned decoded
    // view: LAR uses GPRv, while LSL uses GPRz (r32 with REX.W).
    for (opcode, mnemonic, wide_source) in [(2, "lar", "r11"), (3, "lsl", "r11d")] {
        for (prefix, size, destination, source) in [
            (vec![0x66, 0x45], 16, "r10w", "r11w"),
            (vec![0x45], 32, "r10d", "r11d"),
            (vec![0x4d], 64, "r10", wide_source),
        ] {
            let mut bytes = prefix;
            bytes.extend_from_slice(&[0x0f, opcode, 0xd3]);
            let instruction = decode(&bytes, 0).unwrap();
            assert_eq!(instruction.operand_size, size, "{mnemonic}");
            assert_eq!(
                instruction.operands,
                vec![
                    Operand::Register(destination.into()),
                    Operand::Register(source.into()),
                ],
                "{mnemonic} {size}"
            );
            let encoded = keel_asm::x86::assemble_object(&instruction.assembly()).unwrap();
            let object = object::File::parse(encoded.as_slice()).unwrap();
            assert_eq!(
                object.section_by_name(".text").unwrap().data().unwrap(),
                bytes,
                "{}",
                instruction.assembly()
            );
        }
    }
}

#[test]
fn rex_before_legacy_prefix_and_rex2_vex_or_evex_is_rejected_as_ud() {
    // Valid baseline encodings without a preceding REX byte.
    let valid_rex2 = &[0x67, 0xd5, 0x00, 0x89, 0xc0][..];
    let valid_vex2 = &[0x67, 0xc5, 0xf8, 0x77][..];
    let valid_vex3 = &[0x67, 0xc4, 0xe2, 0x71, 0xdc, 0xc2][..];
    let valid_evex = &[0x67, 0x62, 0xf1, 0x74, 0x48, 0x58, 0xc2][..];
    for baseline in [valid_rex2, valid_vex2, valid_vex3, valid_evex] {
        assert!(decode(baseline, 0).is_some(), "{baseline:02x?}");
        for rex in [0x40u8, 0x48] {
            let mut invalid = vec![rex];
            invalid.extend_from_slice(baseline);
            assert!(
                decode(&invalid, 0).is_none(),
                "expected #UD for {invalid:02x?}"
            );
        }
    }
    // Also reject REX + segment override + REX2/VEX/EVEX.
    for tail in [
        &[0x64, 0xd5, 0x00, 0x89, 0xc0][..],
        &[0x64, 0xc5, 0xf8, 0x77][..],
        &[0x2e, 0x62, 0xf1, 0x74, 0x48, 0x58, 0xc2][..],
    ] {
        let mut invalid = vec![0x41];
        invalid.extend_from_slice(tail);
        assert!(decode(&invalid, 0).is_none(), "{invalid:02x?}");
    }
}
