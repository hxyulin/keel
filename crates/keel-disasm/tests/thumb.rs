use keel_disasm::thumb::{Condition, Instruction, Offset, Operation, Transfer, decode};

fn decode_pair(first: u16, second: u16) -> Instruction {
    let [a, b] = first.to_le_bytes();
    let [c, d] = second.to_le_bytes();
    decode(&[a, b, c, d], 0x1000).unwrap()
}

fn check_wide(cases: &[(u16, u16, &str)]) {
    for &(first, second, expected) in cases {
        let op = decode_pair(first, second);
        assert_eq!(op.assembly(), expected, "{first:04x} {second:04x}");
    }
}

#[test]
fn width_is_known_even_when_the_encoding_is_unsupported() {
    let stream = [0x50, 0xb6, 0x00, 0xe8, 0x70, 0x47, 0x00, 0xbf];
    let mut offset = 0;
    for (len, expected) in [(2, ".inst.n 0xb650"), (4, ".inst.w 0xe8004770"), (2, "nop")] {
        let address = 0x800_0000 + offset as u64;
        let op = decode(&stream[offset..], address).unwrap();
        assert_eq!(op.address, address);
        assert_eq!(op.bytes(), &stream[offset..offset + len]);
        assert_eq!(op.len(), len);
        assert!(!op.is_empty());
        assert_eq!(op.assembly(), expected);
        offset += op.len();
    }
    assert_eq!(offset, stream.len());
}

#[test]
fn incomplete_input_never_claims_a_halfword() {
    assert!(decode(&[], 0).is_none());
    assert!(decode(&[0], 0).is_none());
    assert_eq!(decode(&[0xff, 0xe7], 0).unwrap().len(), 2);
    for prefix in [0xe8, 0xef, 0xf0, 0xf7, 0xf8, 0xff] {
        assert!(decode(&[0, prefix], 0).is_none());
        assert!(decode(&[0, prefix, 0], 0).is_none());
        assert_eq!(decode(&[0, prefix, 0, 0], 0).unwrap().len(), 4);
    }
}

#[test]
fn narrow_forms_preserve_operand_order_scaling_and_writeback() {
    for (word, expected) in [
        (0x0011_u16, "movs r1, r2"),
        (0x080a, "lsrs r2, r1, #32"),
        (0x190a, "adds r2, r1, r4"),
        (0x310b, "adds r1, #11"),
        (0x4251, "rsbs r1, r2, #0"),
        (0x435a, "muls r2, r3, r2"),
        (0x4468, "add r0, sp, r0"),
        (0x46e8, "mov r8, sp"),
        (0x4770, "bx lr"),
        (0x4803, "ldr r0, [pc, #12]"),
        (0x5691, "ldrsb r1, [r2, r2]"),
        (0x60d1, "str r1, [r2, #12]"),
        (0x78d1, "ldrb r1, [r2, #3]"),
        (0x88d1, "ldrh r1, [r2, #6]"),
        (0x9b01, "ldr r3, [sp, #4]"),
        (0xa101, "adr r1, 0x1008"),
        (0xb082, "sub sp, #8"),
        (0xb5f0, "push {r4, r5, r6, r7, lr}"),
        (0xbdf0, "pop {r4, r5, r6, r7, pc}"),
        (0xb672, "cpsid i"),
        (0xbf19, "ittee ne"),
        (0xc406, "stm r4!, {r1, r2}"),
        (0xc906, "ldm r1, {r1, r2}"),
        (0xdf0a, "svc #10"),
    ] {
        let op = decode(&word.to_le_bytes(), 0x1002).unwrap();
        assert_eq!(op.assembly(), expected, "{word:04x}");
    }
}

#[test]
fn branches_use_the_thumb_pc_and_the_correct_signed_displacement() {
    for (word, expected) in [
        (0xe7fe_u16, "b 0x1000"),
        (0xd180, "bne 0xf04"),
        (0xb9a6, "cbnz r6, 0x102c"),
        (0xb3ff, "cbz r7, 0x1082"),
    ] {
        assert_eq!(
            decode(&word.to_le_bytes(), 0x1000).unwrap().assembly(),
            expected
        );
    }
    check_wide(&[
        (0xf000, 0xa000, "beq.w 0x41004"),
        (0xf000, 0x8800, "beq.w 0x81004"),
        (0xf47f, 0xafd3, "bne.w 0xfaa"),
        (0xf000, 0x9000, "b.w 0xc01004"),
        (0xf400, 0x9000, "b.w 0xff001004"),
        (0xf7ff, 0xffcf, "bl 0xfa2"),
        (0xf3bf, 0xf800, "bl 0x3c0004"),
    ]);
}

#[test]
fn cortex_m7_hints_barriers_and_rotated_extension() {
    assert_eq!(decode(&[0x20, 0xbf], 0).unwrap().assembly(), "wfe");
    assert_eq!(decode(&[0x40, 0xbf], 0).unwrap().assembly(), "sev");
    check_wide(&[
        (0xf3af, 0x8002, "wfe.w"),
        (0xf3af, 0x8004, "sev.w"),
        (0xf3bf, 0x8f2f, "clrex"),
        (0xf3bf, 0x8f4f, "dsb sy"),
        (0xf3bf, 0x8f5f, "dmb sy"),
        (0xf3bf, 0x8f5b, "dmb ish"),
        (0xf3bf, 0x8f6f, "isb sy"),
        (0xfa13, 0xf385, "uxtah r3, r3, r5"),
        (0xfa13, 0xf395, "uxtah r3, r3, r5, ror #8"),
        (0xfa1f, 0xf982, "uxth.w r9, r2"),
    ]);
}

#[test]
fn cortex_m7_floating_point_uses_split_register_numbers() {
    check_wide(&[
        (0xee45, 0x2a85, "vmla.f32 s5, s11, s10"),
        (0xee4f, 0xfaef, "vmls.f32 s31, s31, s31"),
        (0xee02, 0x1b03, "vmla.f64 d1, d2, d3"),
        (0xfec6, 0x2a25, "vmaxnm.f32 s5, s12, s11"),
        (0xfecf, 0xcac7, "vminnm.f32 s25, s31, s14"),
        (0xfe83, 0xcb44, "vminnm.f64 d12, d3, d4"),
        (0xeee7, 0x3a06, "vfma.f32 s7, s14, s12"),
        (0xeef5, 0xba40, "vcmp.f32 s23, #0"),
        (0xee1f, 0x5a90, "vmov r5, s31"),
        (0xeddd, 0x6a0c, "vldr s13, [sp, #48]"),
        (0xed00, 0x7a06, "vstr s14, [r0, #-24]"),
        (0xed2d, 0x8b08, "vpush {d8, d9, d10, d11}"),
    ]);
}

#[test]
fn reserved_fields_and_invalid_register_combinations_stay_lossless() {
    for word in [0x4501_u16, 0x4771, 0xb400, 0xbc00, 0xba80, 0xbff8, 0xc800] {
        assert_eq!(
            decode(&word.to_le_bytes(), 0).unwrap().assembly(),
            format!(".inst.n 0x{word:04x}")
        );
    }
    check_wide(&[
        (0xffff, 0xffff, ".inst.w 0xffffffff"),
        (0xf000, 0xc000, ".inst.w 0xf000c000"), // BLX immediate is outside M-profile.
        (0xf3bf, 0x8f20, ".inst.w 0xf3bf8f20"),
        (0xf3bf, 0x8f60, ".inst.w 0xf3bf8f60"),
        (0xfa13, 0xfd85, ".inst.w 0xfa13fd85"),
        (0xee45, 0x2b85, ".inst.w 0xee452b85"), // d18 is outside FPv5-D16.
        (0xee45, 0x2a95, ".inst.w 0xee452a95"),
        (0xeef5, 0xba41, ".inst.w 0xeef5ba41"),
        (0xed2d, 0xfb04, ".inst.w 0xed2dfb04"),
    ]);
}

#[test]
fn wide_integer_forms_reconstruct_split_immediates_shifts_and_aliases() {
    check_wide(&[
        (0xf64f, 0x21ce, "movw r1, #64206"),
        (0xf6cb, 0x61ef, "movt r1, #48879"),
        (0xf601, 0x20bc, "addw r0, r1, #2748"),
        (0xf2af, 0x0110, "adr.w r1, 0xff4"),
        (0xf5b0, 0x7f00, "cmp.w r0, #512"),
        (0xf041, 0x16ff, "orr.w r6, r1, #0xff00ff"),
        (0xf04f, 0x4100, "mov.w r1, #0x80000000"),
        (0xf50d, 0x6d80, "add.w sp, sp, #1024"),
        (0xf140, 0x4608, "adc r6, r0, #0x88000000"),
        (0xf160, 0x4608, "sbc r6, r0, #0x88000000"),
        (0xea22, 0x0183, "bic.w r1, r2, r3, lsl #2"),
        (0xea4f, 0x1506, "lsl.w r5, r6, #4"),
        (0xea4f, 0x0231, "rrx r2, r1"),
        (0xea91, 0x0f12, "teq.w r1, r2, lsr #32"),
        (0xf3c1, 0x400d, "ubfx r0, r1, #16, #14"),
        (0xf36f, 0x411f, "bfc r1, #16, #16"),
        (0xf361, 0x5318, "bfi r3, r1, #20, #5"),
        (0xfb91, 0xf3f2, "sdiv r3, r1, r2"),
        (0xfb08, 0xa719, "mls r7, r8, r9, r10"),
        (0xf04f, 0x1100, ".inst.w 0xf04f1100"),
        (0xf3c1, 0x4010, ".inst.w 0xf3c14010"),
        (0xf240, 0x0f01, ".inst.w 0xf2400f01"),
    ]);
}

#[test]
fn wide_transfers_distinguish_literal_indexed_stack_and_exclusive_forms() {
    check_wide(&[
        (0xf85f, 0xf004, "ldr.w pc, [pc, #-4]"),
        (0xf89d, 0x9fff, "ldrb.w r9, [sp, #4095]"),
        (0xf911, 0xb012, "ldrsb.w r11, [r1, r2, lsl #1]"),
        (0xf833, 0x1c02, "ldrh r1, [r3, #-2]"),
        (0xf85b, 0x7ca7, "ldr r7, [r11, #-167]"),
        (0xf913, 0x2f02, "ldrsb r2, [r3, #2]!"),
        (0xf853, 0x1b0c, "ldr r1, [r3], #12"),
        (0xe92d, 0x43f0, "push.w {r4, r5, r6, r7, r8, r9, lr}"),
        (0xe8bd, 0x83f0, "pop.w {r4, r5, r6, r7, r8, r9, pc}"),
        (0xe9dd, 0x0101, "ldrd r0, r1, [sp, #4]"),
        (0xe96d, 0xcb02, "strd r12, r11, [sp, #-8]!"),
        (0xe8fd, 0xcb02, "ldrd r12, r11, [sp], #8"),
        (0xe94d, 0xcb02, "strd r12, r11, [sp, #-8]"),
        (0xe853, 0x2f03, "ldrex r2, [r3, #12]"),
        (0xe842, 0x1007, "strex r0, r1, [r2, #28]"),
        (0xe8d3, 0x2f4f, "ldrexb r2, [r3]"),
        (0xe8c0, 0x3f52, "strexh r2, r3, [r0]"),
        (0xe92d, 0x4000, ".inst.w 0xe92d4000"),
        (0xe8bd, 0xc000, ".inst.w 0xe8bdc000"),
        (0xf853, 0x3b04, ".inst.w 0xf8533b04"),
        (0xf89d, 0xf000, "pld [sp]"),
        (0xe842, 0x1207, ".inst.w 0xe8421207"),
    ]);
}

#[test]
fn system_registers_and_table_branches_validate_reserved_fields() {
    assert_eq!(
        decode_pair(0xf3ef, 0x8505).operation(),
        Some(Operation::MrsIpsr { rd: 5 })
    );
    for invalid in [0x8d05, 0x8f05] {
        assert_eq!(decode_pair(0xf3ef, invalid).operation(), None);
    }
    check_wide(&[
        (0xf3ef, 0x8510, "mrs r5, primask"),
        (0xf3ef, 0x8505, "mrs r5, ipsr"),
        (0xf385, 0x8810, "msr primask, r5"),
        (0xf3ef, 0x8900, "mrs r9, apsr"),
        (0xf389, 0x8800, "msr apsr_nzcvq, r9"),
        (0xf3ef, 0x8504, ".inst.w 0xf3ef8504"),
        (0xf385, 0x8410, ".inst.w 0xf3858410"),
        (0xe8df, 0xf006, "tbb [pc, r6]"),
        (0xe8d2, 0xf011, "tbh [r2, r1, lsl #1]"),
        (0xe8dd, 0xf006, ".inst.w 0xe8ddf006"),
        (0xe8df, 0xf01f, ".inst.w 0xe8dff01f"),
    ]);
}

#[test]
fn register_shifts_packing_and_multiplication_preserve_operand_roles() {
    check_wide(&[
        (0xfa01, 0xf000, "lsl.w r0, r1, r0"),
        (0xfa36, 0xf402, "lsrs.w r4, r6, r2"),
        (0xfab3, 0xf483, "clz r4, r3"),
        (0xfab3, 0xf485, ".inst.w 0xfab3f485"),
        (0xfa95, 0xf0a5, "rbit r0, r5"),
        (0xfac0, 0xf051, "uqsub8 r0, r0, r1"),
        (0xeac9, 0x4306, "pkhbt r3, r9, r6, lsl #16"),
        (0xeac2, 0x0121, "pkhtb r1, r2, r1, asr #32"),
        (0xeac2, 0x0111, ".inst.w 0xeac20111"),
        (0xfbab, 0x5102, "umull r5, r1, r11, r2"),
        (0xfbe5, 0x8b63, "umaal r8, r11, r5, r3"),
        (0xfbe5, 0x8863, ".inst.w 0xfbe58863"),
        (0xfb51, 0xf102, "smmul r1, r1, r2"),
        (0xfb13, 0x0301, "smlabb r3, r3, r1, r0"),
    ]);
}

#[test]
fn fpv5_conversions_select_the_register_bank_for_each_operand() {
    check_wide(&[
        (0xeeb7, 0x1a00, "vmov.f32 s2, #1.0"),
        (0xeeb4, 0xcb00, "vmov.f64 d12, #0.125"),
        (0xeeb8, 0x0a0f, "vmov.f32 s0, #-3.875"),
        (0xfe31, 0x1a00, "vselgt.f32 s2, s2, s0"),
        (0xfe01, 0x1b02, "vseleq.f64 d1, d1, d2"),
        (0xee11, 0x2a00, "vnmls.f32 s4, s2, s0"),
        (0xeeb7, 0x0bc4, "vcvt.f32.f64 s0, d4"),
        (0xeeb7, 0x1ac0, "vcvt.f64.f32 d1, s0"),
        (0xeefc, 0x2ae2, "vcvt.u32.f32 s5, s5"),
        (0xeeb8, 0x1bc1, "vcvt.f64.s32 d1, s2"),
        (0xeefd, 0x1bc1, "vcvt.s32.f64 s3, d1"),
        (0xeefd, 0x1be1, ".inst.w 0xeefd1be1"),
        (0xeefe, 0x7aca, "vcvt.s32.f32 s15, s15, #12"),
        (0xeebf, 0x2ac0, "vcvt.u32.f32 s4, s4, #32"),
        (0xeefe, 0x2a48, "vcvt.s16.f32 s5, s5, #0"),
        (0xeebf, 0x3a60, "vcvt.u16.f32 s6, s6, #15"),
        (0xeebf, 0x2bef, "vcvt.u32.f64 d2, d2, #1"),
        (0xeefa, 0x3ae0, "vcvt.f32.s32 s7, s7, #31"),
        (0xeebb, 0x4b66, "vcvt.f64.u16 d4, d4, #3"),
        (0xeefe, 0x2a68, ".inst.w 0xeefe2a68"),
        (0xeefe, 0x2bc8, ".inst.w 0xeefe2bc8"),
        (0xeef7, 0x0ac0, ".inst.w 0xeef70ac0"),
        (0xec40, 0x1b11, "vmov d1, r1, r0"),
        (0xec50, 0x0b11, ".inst.w 0xec500b11"),
        (0xecb0, 0x1a01, "vldmia r0!, {s2}"),
        (0xec80, 0x4b06, "vstmia r0, {d4, d5, d6}"),
        (0xecbf, 0x1a01, ".inst.w 0xecbf1a01"),
    ]);
}

#[test]
fn typed_operations_distinguish_register_roles_widths_and_immediates() {
    for (first, second, expected) in [
        (0x27ff, 0, Operation::Movs { rd: 7, imm: 255 }),
        (0x2e80, 0, Operation::Cmp { rn: 6, imm: 128 }),
        (0x3200, 0, Operation::Adds { rd: 2, imm: 0 }),
        (0x39ae, 0, Operation::Subs { rd: 1, imm: 174 }),
        (
            0x19d1,
            0,
            Operation::AddReg {
                rd: 1,
                rn: 2,
                rm: 7,
            },
        ),
        (
            0x1ac2,
            0,
            Operation::SubReg {
                rd: 2,
                rn: 0,
                rm: 3,
            },
        ),
        (0x4408, 0, Operation::Add { rd: 0, rm: 1 }),
        (0x46a6, 0, Operation::Mov { rd: 14, rm: 4 }),
        (0x4674, 0, Operation::Mov { rd: 4, rm: 14 }),
        (0x4687, 0, Operation::Mov { rd: 15, rm: 0 }),
        (0x46af, 0, Operation::Mov { rd: 15, rm: 5 }),
        (0x4770, 0, Operation::Bx { rm: 14 }),
        (0xbeee, 0, Operation::Bkpt { imm: 238 }),
        (0xbf00, 0, Operation::Nop),
        (0xf3af, 0x8000, Operation::Nop),
        (0xf64f, 0x21ce, Operation::Movw { rd: 1, imm: 0xface }),
        (
            0xf6cb,
            0x6eef,
            Operation::Movt {
                rd: 14,
                imm: 0xbeef,
            },
        ),
    ] {
        let op = decode_pair(first, second);
        assert_eq!(op.operation(), Some(expected), "{first:04x} {second:04x}");
    }
}

#[test]
fn integer_division_allows_lr_but_rejects_sp_pc_and_invalid_fixed_bits() {
    let signed = decode_pair(0xfb9e, 0xfafb);
    assert_eq!(
        signed.operation(),
        Some(Operation::Sdiv {
            rd: 10,
            rn: 14,
            rm: 11
        })
    );
    assert_eq!(signed.assembly(), "sdiv r10, lr, r11");
    let unsigned = decode_pair(0xfbb2, 0xfef1);
    assert_eq!(
        unsigned.operation(),
        Some(Operation::Udiv {
            rd: 14,
            rn: 2,
            rm: 1
        })
    );
    assert_eq!(unsigned.assembly(), "udiv lr, r2, r1");

    for (first, second) in [
        (0xfb9d, 0xf0f1),
        (0xfbb0, 0xfff1),
        (0xfb90, 0xf0fd),
        (0xfbb0, 0xe0f1),
        (0xfb90, 0xf0e1),
    ] {
        let op = decode_pair(first, second);
        assert_eq!(op.operation(), None);
        assert!(op.assembly().starts_with(".inst.w"));
    }
}

#[test]
fn typed_branches_use_the_architectural_pc_and_preserve_all_conditions() {
    for (bits, condition) in [
        Condition::Eq,
        Condition::Ne,
        Condition::Hs,
        Condition::Lo,
        Condition::Mi,
        Condition::Pl,
        Condition::Vs,
        Condition::Vc,
        Condition::Hi,
        Condition::Ls,
        Condition::Ge,
        Condition::Lt,
        Condition::Gt,
        Condition::Le,
    ]
    .into_iter()
    .enumerate()
    {
        let narrow = decode(&[0x80, 0xd0 | bits as u8], 0x1000).unwrap();
        let first = 0xf000 | ((bits as u16) << 6);
        let wide = decode_pair(first, 0x8800);
        for (inst, target) in [(narrow, 0xf04), (wide, 0x81004)] {
            assert_eq!(
                inst.operation(),
                Some(Operation::Branch {
                    condition: Some(condition),
                    target
                })
            );
        }
    }
    let wrapping = decode(&[0x00, 0xe0], 0xffff_fffe).unwrap();
    assert_eq!(
        wrapping.operation(),
        Some(Operation::Branch {
            condition: None,
            target: 2
        })
    );
    let back = decode(&[0x00, 0xf4, 0x00, 0x90], 0x1000).unwrap();
    assert_eq!(
        back.operation(),
        Some(Operation::Branch {
            condition: None,
            target: 0xff00_1004
        })
    );
    let call = decode(&[0xff, 0xf7, 0xcf, 0xff], 0x1000).unwrap();
    assert_eq!(call.operation(), Some(Operation::Bl { target: 0xfa2 }));
}

#[test]
fn unsupported_execution_encodings_stay_untyped_even_when_formatted() {
    for word in [
        0x4478_u16, 0x4678, 0x46ff, 0x4768, 0x4771, 0x4778, 0xbfec, 0xbff8, 0xbf10, 0xdf00,
    ] {
        let inst = decode(&word.to_le_bytes(), 0).unwrap();
        assert_eq!(inst.operation(), None, "{word:04x}");
    }
    for (first, second) in [
        (0xf240, 0x0d00),
        (0xf2c0, 0x0f00),
        (0xf000, 0xc000),
        (0xf3af, 0x8001),
        (0xf3bf, 0x8f5b),
        (0xf3ef, 0x8515),
        (0xffff, 0xffff),
    ] {
        let inst = decode_pair(first, second);
        assert_eq!(inst.operation(), None, "{first:04x} {second:04x}");
    }
}

#[test]
fn typed_memory_operands_scale_immediates_and_expand_register_masks() {
    for (word, kind, rt, rn, offset) in [
        (0x4fff, Transfer::Ldr, 7, 15, Offset::Immediate(1020)),
        (0x5ed1, Transfer::Ldrsh, 1, 2, Offset::Register(3)),
        (0x67d1, Transfer::Str, 1, 2, Offset::Immediate(124)),
        (0x7fd1, Transfer::Ldrb, 1, 2, Offset::Immediate(31)),
        (0x87d1, Transfer::Strh, 1, 2, Offset::Immediate(62)),
        (0x9501, Transfer::Str, 5, 13, Offset::Immediate(4)),
    ] {
        assert_eq!(
            decode_pair(word, 0).operation(),
            Some(Operation::Transfer {
                kind,
                rt,
                rn,
                offset
            })
        );
    }
    for (word, op) in [
        (0xb5f0, Operation::Push { mask: 0x40f0 }),
        (0xbdf0, Operation::Pop { mask: 0x80f0 }),
        (
            0xa101,
            Operation::Adr {
                rd: 1,
                target: 0x1008,
            },
        ),
        (0xab03, Operation::AddSp { rd: 3, imm: 12 }),
        (0xb07f, Operation::AddSp { rd: 13, imm: 508 }),
        (0xb082, Operation::SubSp { imm: 8 }),
    ] {
        assert_eq!(decode_pair(word, 0).operation(), Some(op));
    }
}

#[test]
fn it_keeps_the_condition_base_and_inverts_only_the_else_slots() {
    for (word, slots) in [
        (
            0xbf19,
            &[Condition::Ne, Condition::Ne, Condition::Eq, Condition::Eq][..],
        ),
        (0xbfe4, &[Condition::Al, Condition::Al]),
    ] {
        let Some(Operation::It(state)) = decode_pair(word, 0).operation() else {
            panic!("missing IT operation for {word:04x}");
        };
        assert!(state.eq(slots.iter().copied()));
    }
}

#[test]
fn dsp_encodings_distinguish_lane_width_crossing_and_saturation_modes() {
    for (op, suffix) in [
        (0xfa80, "add8"),
        (0xfa90, "add16"),
        (0xfaa0, "asx"),
        (0xfae0, "sax"),
        (0xfad0, "sub16"),
        (0xfac0, "sub8"),
    ] {
        for (mode, prefix) in [
            (0, "s"),
            (1, "q"),
            (2, "sh"),
            (4, "u"),
            (5, "uq"),
            (6, "uh"),
        ] {
            let inst = decode_pair(op, 0xf201 | (mode << 4));
            assert!(matches!(inst.operation(), Some(Operation::Alu(_))));
            assert_eq!(inst.assembly(), format!("{prefix}{suffix} r2, r0, r1"));
        }
        assert_eq!(decode_pair(op, 0xf231).operation(), None);
        assert_eq!(decode_pair(op, 0xf271).operation(), None);
    }
    check_wide(&[
        (0xfa80, 0xf282, "qadd r2, r2, r0"),
        (0xfa80, 0xf291, "qdadd r2, r1, r0"),
        (0xfa80, 0xf2a1, "qsub r2, r1, r0"),
        (0xfa80, 0xf2b1, "qdsub r2, r1, r0"),
        (0xf321, 0x020b, "ssat16 r2, #12, r1"),
        (0xf3a1, 0x0200, "usat16 r2, #0, r1"),
        (0xf321, 0x02dd, "ssat r2, #30, r1, asr #3"),
        (0xf381, 0x0203, "usat r2, #3, r1"),
        (0xfaa0, 0xf281, "sel r2, r0, r1"),
        (0xfb70, 0xf201, "usad8 r2, r0, r1"),
        (0xfb70, 0x3201, "usada8 r2, r0, r1, r3"),
        (0xfb30, 0xf211, "smulwt r2, r0, r1"),
        (0xfb30, 0x3201, "smlawb r2, r0, r1, r3"),
        (0xfb20, 0xf211, "smuadx r2, r0, r1"),
        (0xfb40, 0xf211, "smusdx r2, r0, r1"),
        (0xfb20, 0x3211, "smladx r2, r0, r1, r3"),
        (0xfb40, 0x3201, "smlsd r2, r0, r1, r3"),
        (0xfbc0, 0x23d1, "smlaldx r2, r3, r0, r1"),
        (0xfbd0, 0x23d1, "smlsldx r2, r3, r0, r1"),
        (0xfbc0, 0x23b1, "smlaltt r2, r3, r0, r1"),
        (0xfb50, 0x3211, "smmlar r2, r0, r1, r3"),
        (0xfb60, 0x3211, "smmlsr r2, r0, r1, r3"),
    ]);
    for (first, second) in [(0xfb60, 0xf201), (0xfbc0, 0x22c1), (0xf321, 0x0210)] {
        assert_eq!(decode_pair(first, second).operation(), None);
    }
}

#[test]
fn fpv5_rounding_preserves_the_kind_and_integer_destination_bank() {
    check_wide(&[
        (0xfef8, 0x1a62, "vrinta.f32 s3, s5"),
        (0xfeb9, 0x3b45, "vrintn.f64 d3, d5"),
        (0xfefa, 0x1a62, "vrintp.f32 s3, s5"),
        (0xfebb, 0x3b45, "vrintm.f64 d3, d5"),
        (0xeef6, 0x1ae2, "vrintz.f32 s3, s5"),
        (0xeeb6, 0x3b45, "vrintr.f64 d3, d5"),
        (0xeeb7, 0x3b45, "vrintx.f64 d3, d5"),
        (0xfefc, 0x1a62, "vcvta.u32.f32 s3, s5"),
        (0xfefd, 0x1bc5, "vcvtn.s32.f64 s3, d5"),
        (0xfefe, 0x1a62, "vcvtp.u32.f32 s3, s5"),
        (0xfeff, 0x1bc5, "vcvtm.s32.f64 s3, d5"),
        (0xeed2, 0x1a62, "vfnma.f32 s3, s4, s5"),
        (0xee94, 0x3b05, "vfnms.f64 d3, d4, d5"),
        (0xeee1, 0x1a10, "vmsr fpscr, r1"),
        (0xeef1, 0x1a10, "vmrs r1, fpscr"),
        (0xec41, 0x0a30, "vmov s1, s2, r0, r1"),
        (0xec53, 0x2a30, "vmov r2, r3, s1, s2"),
    ]);
    for (first, second) in [
        (0xfef8, 0x1b42),
        (0xfeb8, 0x1bc2),
        (0xfebc, 0x1b62),
        (0xec41, 0x0a3f),
    ] {
        assert_eq!(decode_pair(first, second).operation(), None);
    }
}

#[test]
fn program_status_aliases_and_non_default_masks_have_typed_operations() {
    use keel_disasm::thumb::SpecialRegister;

    for (sysm, reg, name) in [
        (1, SpecialRegister::Iapsr, "iapsr"),
        (2, SpecialRegister::Eapsr, "eapsr"),
        (3, SpecialRegister::Xpsr, "xpsr"),
        (6, SpecialRegister::Epsr, "epsr"),
        (7, SpecialRegister::Iepsr, "iepsr"),
        (8, SpecialRegister::Msp, "msp"),
        (9, SpecialRegister::Psp, "psp"),
        (17, SpecialRegister::Basepri, "basepri"),
        (18, SpecialRegister::BasepriMax, "basepri_max"),
        (19, SpecialRegister::Faultmask, "faultmask"),
        (20, SpecialRegister::Control, "control"),
    ] {
        let mrs = decode_pair(0xf3ef, 0x8500 | sysm);
        assert_eq!(mrs.operation(), Some(Operation::MrsSpecial { rd: 5, reg }));
        assert_eq!(mrs.assembly(), format!("mrs r5, {name}"));
        let msr = decode_pair(0xf385, 0x8800 | sysm);
        assert_eq!(
            msr.operation(),
            Some(Operation::MsrSpecial {
                rn: 5,
                reg,
                mask: 2
            })
        );
    }
    check_wide(&[
        (0xf380, 0x8400, "msr apsr_g, r0"),
        (0xf380, 0x8c03, "msr xpsr_nzcvqg, r0"),
        (0xf380, 0x8812, "msr basepri_max, r0"),
        (0xf380, 0x8813, "msr faultmask, r0"),
        (0xf380, 0x8000, ".inst.w 0xf3808000"),
        (0xf380, 0x8c14, ".inst.w 0xf3808c14"),
    ]);
}

#[test]
fn cache_hints_and_unprivileged_accesses_select_their_own_addressing_modes() {
    check_wide(&[
        (0xf890, 0xf01c, "pld [r0, #28]"),
        (0xf810, 0xfc1c, "pld [r0, #-28]"),
        (0xf810, 0xf021, "pld [r0, r1, lsl #2]"),
        (0xf81f, 0xf01c, "pld [pc, #-28]"),
        (0xf990, 0xf01c, "pli [r0, #28]"),
        (0xf910, 0xfc1c, "pli [r0, #-28]"),
        (0xf910, 0xf021, "pli [r0, r1, lsl #2]"),
        (0xf99f, 0xf01c, "pli [pc, #28]"),
        (0xf850, 0x2e08, "ldrt r2, [r0, #8]"),
        (0xf840, 0x2e08, "strt r2, [r0, #8]"),
        (0xf810, 0x2e08, "ldrbt r2, [r0, #8]"),
        (0xf800, 0x2e08, "strbt r2, [r0, #8]"),
        (0xf830, 0x2e08, "ldrht r2, [r0, #8]"),
        (0xf820, 0x2e08, "strht r2, [r0, #8]"),
        (0xf910, 0x2e08, "ldrsbt r2, [r0, #8]"),
        (0xf930, 0x2e08, "ldrsht r2, [r0, #8]"),
        (0xf850, 0xde08, ".inst.w 0xf850de08"),
        (0xf840, 0xfe08, ".inst.w 0xf840fe08"),
    ]);
}
