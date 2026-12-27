use keel_thumb_interp::{Breakpoint, Cpu, Fault, Flags};

fn execute(cpu: &mut Cpu, half: u16) {
    assert_eq!(cpu.step(&half.to_le_bytes()), Ok(None), "{half:04x}");
}

#[test]
fn arithmetic_sets_carry_and_signed_overflow_independently() {
    let mut cpu = Cpu::new(1).unwrap();
    execute(&mut cpu, 0x3801); // subs r0, #1
    assert_eq!(cpu.registers()[0], u32::MAX);
    assert_eq!(
        cpu.flags(),
        Flags {
            n: true,
            ..Flags::default()
        }
    );
    execute(&mut cpu, 0x3001);
    assert_eq!(cpu.registers()[0], 0);
    assert_eq!(
        cpu.flags(),
        Flags {
            z: true,
            c: true,
            ..Flags::default()
        }
    );
    execute(&mut cpu, 0x3801);
    cpu.step(&[0xc7, 0xf6, 0xff, 0x70]).unwrap(); // movt r0, #0x7fff
    execute(&mut cpu, 0x3001);
    assert_eq!(cpu.registers()[0], 0x8000_0000);
    assert_eq!(
        cpu.flags(),
        Flags {
            n: true,
            v: true,
            ..Flags::default()
        }
    );
    execute(&mut cpu, 0x2801); // cmp r0, #1
    assert_eq!(cpu.registers()[0], 0x8000_0000);
    assert_eq!(
        cpu.flags(),
        Flags {
            c: true,
            v: true,
            ..Flags::default()
        }
    );
    execute(&mut cpu, 0x2100); // movs r1, #0 preserves C and V
    assert_eq!(
        cpu.flags(),
        Flags {
            z: true,
            c: true,
            v: true,
            n: false
        }
    );
}

#[test]
fn a_two_register_add_preserves_flags_across_unsigned_wrap() {
    let mut cpu = Cpu::new(1).unwrap();
    execute(&mut cpu, 0x3801);
    execute(&mut cpu, 0x2101);
    let before = cpu.flags();
    execute(&mut cpu, 0x4408); // add r0, r1
    assert_eq!(cpu.registers()[0], 0);
    assert_eq!(cpu.flags(), before);
}

#[test]
fn a_budget_counts_instructions_and_can_resume_at_the_next_pc() {
    let code = [0x00, 0xf0, 0x01, 0xf8, 0x07, 0xbe, 0x70, 0x47]; // bl, bkpt #7, bx lr
    let mut cpu = Cpu::new(0x8001).unwrap();
    assert_eq!(cpu.run(0x8000, &code, 0), Err(Fault::Limit(0x8000)));
    assert_eq!(cpu.run(0x8000, &code, 1), Err(Fault::Limit(0x8006)));
    assert_eq!(cpu.registers()[14], 0x8005);
    assert_eq!(
        cpu.run(0x8000, &code, 2),
        Ok(Breakpoint { imm: 7, steps: 2 })
    );
    assert_eq!(cpu.pc(), 0x8004);
}

#[test]
fn invalid_transfers_and_unsupported_operations_leave_the_cpu_unchanged() {
    assert_eq!(Cpu::new(0), Err(Fault::InvalidTarget(0)));
    let mut cpu = Cpu::new(0x101).unwrap();
    let original = cpu.clone();
    assert_eq!(cpu.run(0x200, &[0, 0], 1), Err(Fault::Unmapped(0x100)));
    assert_eq!(cpu.step(&[0x70, 0x47]), Err(Fault::InvalidTarget(0)));
    assert_eq!(cpu.step(&[0, 0xf0, 0]), Err(Fault::Truncated(0x100)));
    for code in [&[0x50, 0xb6][..], &[0xff, 0xff, 0xff, 0xff]] {
        assert_eq!(cpu.step(code), Err(Fault::Unsupported(0x100)));
    }
    assert_eq!(cpu, original);
}

#[test]
fn it_suppresses_implicit_flags_and_skips_a_wide_slot() {
    let mut cpu = Cpu::new(1).unwrap();
    execute(&mut cpu, 0x2000); // movs r0, #0
    execute(&mut cpu, 0xbf0a); // itet eq
    execute(&mut cpu, 0x2103);
    assert!(cpu.flags().z);
    assert_eq!(cpu.step(&[0x40, 0xf2, 0x01, 0x01]), Ok(None)); // movwne r1, #1
    execute(&mut cpu, 0x3102);
    assert_eq!(cpu.registers()[1], 5);
    assert!(cpu.flags().z);
    execute(&mut cpu, 0x3101);
    assert!(!cpu.flags().z);
    assert_eq!(cpu.pc(), 14);
}

fn encode(words: &[u16]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

#[test]
fn integer_division_truncates_preserves_flags_and_handles_zero_and_overflow() {
    for (dividend, divisor, signed, unsigned) in [
        (-7_i32, 3_i32, -2, 0x5555_5553),
        (7, -3, -2, 0),
        (-7, -3, 2, 0),
        (i32::MIN, -1, i32::MIN, 0),
        (-1, 0, 0, 0),
    ] {
        let mut code = encode(&[
            0x4803, 0x4904, // load dividend and divisor from the literal pool
            0x4292, // cmp r2, r2
            0xfb90, 0xf2f1, // sdiv r2, r0, r1
            0xfbb0, 0xf0f1, // udiv r0, r0, r1
            0xbe00,
        ]);
        code.extend(dividend.to_le_bytes());
        code.extend(divisor.to_le_bytes());
        let mut cpu = Cpu::new(1).unwrap();
        cpu.run(0, &code, 6).unwrap();
        assert_eq!(
            &cpu.registers()[..3],
            &[unsigned, divisor as u32, signed as u32]
        );
        assert_eq!(
            cpu.flags(),
            Flags {
                z: true,
                c: true,
                ..Flags::default()
            }
        );
    }
}

#[test]
fn register_shifts_take_the_low_byte_and_handle_full_word_counts() {
    // r0=0x80000001, C=V=1. Count zero preserves C. Larger counts do not wrap at 32.
    for (op, count, result, carry) in [
        (0x4088, 0, 0x8000_0001, true),
        (0x4088, 256, 0x8000_0001, true),
        (0x4088, 31, 0x8000_0000, false),
        (0x4088, 32, 0, true),
        (0x4088, 33, 0, false),
        (0x40c8, 0, 0x8000_0001, true),
        (0x40c8, 31, 1, false),
        (0x40c8, 32, 0, true),
        (0x40c8, 255, 0, false),
        (0x4108, 0, 0x8000_0001, true),
        (0x4108, 2, 0xe000_0000, false),
        (0x4108, 32, u32::MAX, true),
        (0x4108, 255, u32::MAX, true),
    ] {
        let mut cpu = Cpu::new(1).unwrap();
        execute(&mut cpu, 0x2001);
        cpu.step(&encode(&[0xf2c8, 0x0000])).unwrap();
        execute(&mut cpu, 0x2802); // cmp r0,#2
        cpu.step(&encode(&[
            0xf240,
            0x0100 | (count & 255) | ((count & 256) << 4),
        ]))
        .unwrap();
        execute(&mut cpu, op);
        assert_eq!(cpu.registers()[0], result, "{op:x} by {count}");
        assert_eq!(
            cpu.flags(),
            Flags {
                n: result >> 31 != 0,
                z: result == 0,
                c: carry,
                v: true
            },
            "{op:x} by {count}"
        );
    }
}

#[test]
fn narrow_extensions_preserve_flags_and_sign_extend_the_selected_lane() {
    let mut cpu = Cpu::new(1).unwrap();
    execute(&mut cpu, 0x3902);
    let before = cpu.flags();
    for op in [0xb24a, 0xb20b, 0xb2cc, 0xb28d] {
        execute(&mut cpu, op);
    }
    assert_eq!(
        &cpu.registers()[2..6],
        &[0xffff_fffe, 0xffff_fffe, 0xfe, 0xfffe]
    );
    assert_eq!(cpu.flags(), before);
}

#[test]
fn signed_and_unsigned_transfers_share_little_endian_ram() {
    let mut cpu = Cpu::new(1).unwrap();
    cpu.set_sp(0x2000_0000).unwrap();
    let mut ram = [0x11; 8];
    // Clang Cortex-M7. Save 0xafbf80fe at [sp,#4], its low half at [sp,#2]
    // and its low byte at [sp]. Read the latter two with both extensions.
    let code = encode(&[
        0xaa00, 0xf248, 0x00fe, 0xf6ca, 0x70bf, 0x9001, 0x9901, 0x2302, 0x52d0, 0x5ed4, 0x8855,
        0x7010, 0x2300, 0x56d6, 0x5cd7, 0xbe01,
    ]);
    assert_eq!(
        cpu.run_with_ram(0, &code, 0x2000_0000, &mut ram, 14),
        Ok(Breakpoint { imm: 1, steps: 14 })
    );
    assert_eq!(ram, [0xfe, 0x11, 0xfe, 0x80, 0xfe, 0x80, 0xbf, 0xaf]);
    assert_eq!(cpu.registers()[1], 0xafbf_80fe);
    assert_eq!(
        &cpu.registers()[4..8],
        &[0xffff_80fe, 0x80fe, 0xffff_fffe, 0xfe]
    );
}

#[test]
fn the_stack_saves_lr_and_restores_pc_in_ascending_register_order() {
    let mut cpu = Cpu::new(0x8001).unwrap();
    cpu.set_sp(0x2010).unwrap();
    let mut ram = [0; 16];
    // BL to push {r0,r4,lr}, reserve a word for r0, load it into r1, then
    // release the word, clear r0 and r4, and return with pop {r0,r4,pc}.
    let code = encode(&[
        0x2005, 0x240f, 0xf000, 0xf801, 0xbe02, 0xb511, 0xb081, 0x9000, 0x9900, 0xb001, 0x2000,
        0x2400, 0xbd11,
    ]);
    assert_eq!(
        cpu.run_with_ram(0x8000, &code, 0x2000, &mut ram, 12),
        Ok(Breakpoint { imm: 2, steps: 12 })
    );
    assert_eq!(ram, [5, 0, 0, 0, 5, 0, 0, 0, 15, 0, 0, 0, 9, 0x80, 0, 0]);
    assert_eq!(&cpu.registers()[..5], &[5, 5, 0, 0, 15]);
    assert_eq!(cpu.registers()[13], 0x2010);
    assert_eq!(cpu.pc(), 0x8008);
}

#[test]
fn a_literal_load_aligns_the_pipeline_pc_and_the_code_region_is_read_only() {
    let code = encode(&[0xbf00, 0x4801, 0xa100, 0xbe00, 0x5678, 0x1234]);
    let mut cpu = Cpu::new(0x8001).unwrap();
    cpu.run(0x8000, &code, 4).unwrap();
    assert_eq!(&cpu.registers()[..2], &[0x1234_5678, 0x8008]);
    let before = cpu.clone();
    assert_eq!(
        cpu.run(0x8006, &encode(&[0x6008, 0xbf00, 0xbf00]), 1),
        Err(Fault::Write(0x8008))
    );
    assert_eq!(cpu, before);
}

#[test]
fn invalid_maps_and_partial_stores_do_not_commit() {
    let mut cpu = Cpu::new(1).unwrap();
    let code = encode(&[0x9000]); // str r0, [sp]
    let mut ram = [0x55; 3];
    assert_eq!(cpu.set_sp(0x1002), Err(Fault::InvalidSp(0x1002)));
    assert_eq!(cpu.registers()[13], 0);
    cpu.set_sp(0x1000).unwrap();
    let before = cpu.clone();
    for base in [1, u32::MAX - 1] {
        assert_eq!(
            cpu.run_with_ram(0, &code, base, &mut ram, 1),
            Err(Fault::InvalidMap)
        );
    }
    assert_eq!(
        cpu.run_with_ram(0, &code, 0x1000, &mut ram, 1),
        Err(Fault::Write(0x1000))
    );
    assert_eq!(cpu, before);
    assert_eq!(ram, [0x55; 3]);
}

#[test]
fn a_bad_stack_range_or_branch_target_cannot_partially_save_or_restore() {
    let mut cpu = Cpu::new(1).unwrap();
    let mut ram = [7, 0, 0, 0, 2, 0, 0, 0];
    let before = ram;
    cpu.set_sp(0x1008).unwrap();
    let original = cpu.clone();
    assert_eq!(
        cpu.run_with_ram(0, &encode(&[0xb503]), 0x1000, &mut ram, 1),
        Err(Fault::Write(0xffc))
    );
    assert_eq!(ram, before);
    assert_eq!(cpu, original);
    cpu.set_sp(0x1000).unwrap();
    let original = cpu.clone();
    assert_eq!(
        cpu.run_with_ram(0, &encode(&[0xbd03]), 0x1000, &mut ram, 1),
        Err(Fault::Read(0x1000))
    );
    assert_eq!(cpu, original);
    assert_eq!(
        cpu.run_with_ram(0, &encode(&[0xbd01]), 0x1000, &mut ram, 1),
        Err(Fault::InvalidTarget(2))
    );
    assert_eq!(cpu, original);
}

#[test]
fn skipped_it_slots_do_not_touch_memory_and_a_fault_preserves_the_current_slot() {
    let mut cpu = Cpu::new(1).unwrap();
    cpu.set_sp(0x1000).unwrap();
    // ITTE NE after MOVS sets Z. Skip an invalid read and write, then fault on the last load.
    let code = encode(&[0x2000, 0xbf1a, 0x9800, 0x9000, 0x9900, 0xbe00]);
    assert_eq!(cpu.run(0, &code, 4), Err(Fault::Limit(8)));
    let before = cpu.clone();
    assert_eq!(cpu.run(0, &code, 2), Err(Fault::Read(0x1000)));
    assert_eq!(cpu, before);
    let mut ram = 42_u32.to_le_bytes();
    assert_eq!(
        cpu.run_with_ram(0, &code, 0x1000, &mut ram, 2),
        Ok(Breakpoint { imm: 0, steps: 2 })
    );
    assert_eq!(cpu.registers()[1], 42);
}

#[test]
fn it_checks_control_flow_before_predication_and_allows_last_slot_branches() {
    for (it, op) in [
        (0xbf08, 0xbf18),
        (0xbf08, 0xd000),
        (0xbf04, 0xe000),
        (0xbf04, 0x4770),
        (0xbf04, 0x46af),
        (0xbf04, 0xbd00),
    ] {
        let mut cpu = Cpu::new(1).unwrap();
        execute(&mut cpu, it);
        let original = cpu.clone();
        assert_eq!(cpu.step(&encode(&[op])), Err(Fault::InvalidIt(2)));
        assert_eq!(cpu, original);
    }
    let mut cpu = Cpu::new(1).unwrap();
    let code = encode(&[0xbf18, 0xe000, 0xbe01, 0xbe02]);
    assert_eq!(cpu.run(0, &code, 3), Ok(Breakpoint { imm: 2, steps: 3 }));
    let mut cpu = Cpu::new(1).unwrap();
    // BKPT executes even when EQ fails.
    assert_eq!(
        cpu.run(0, &encode(&[0xbf08, 0xbe07]), 2),
        Ok(Breakpoint { imm: 7, steps: 2 })
    );
}

#[test]
fn cmp_in_an_it_slot_changes_subsequent_predicates_and_it_al_preserves_flags() {
    let mut cpu = Cpu::new(1).unwrap();
    // ITT EQ, CMP r0,#1 clears Z, suppressing the final MOV.
    for op in [0x2000, 0xbf04, 0x2801, 0x2101, 0xbfe8, 0x2200] {
        execute(&mut cpu, op);
    }
    assert_eq!(cpu.registers()[1], 0);
    assert_eq!(
        cpu.flags(),
        Flags {
            n: true,
            ..Flags::default()
        }
    );
}

#[test]
fn multiply_and_register_logic_update_nz_and_leave_cv_unchanged() {
    let mut cpu = Cpu::new(1).unwrap();
    for op in [0x2018, 0x2107, 0x2801, 0x4348, 0x4301, 0x4048, 0x4001] {
        execute(&mut cpu, op);
    }
    assert_eq!(&cpu.registers()[..2], &[7, 7]);
    assert_eq!(
        cpu.flags(),
        Flags {
            c: true,
            ..Flags::default()
        }
    );
    execute(&mut cpu, 0x4288);
    assert_eq!(
        cpu.flags(),
        Flags {
            c: true,
            z: true,
            ..Flags::default()
        }
    );
}
