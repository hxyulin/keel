use keel_thumb_interp::{Cpu, Fault, Flags};

fn cpu(r0: u32, r1: u32, r2: u32) -> Cpu {
    // Load all inputs from a literal pool without touching NZCV.
    let mut code = vec![1, 0x48, 2, 0x49, 2, 0x4a, 0, 0xbe];
    code.extend([r0, r1, r2].into_iter().flat_map(u32::to_le_bytes));
    let mut cpu = Cpu::new(1).unwrap();
    cpu.run(0, &code, 4).unwrap();
    cpu
}

fn step(cpu: &mut Cpu, words: &[u16]) {
    let bytes: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    assert_eq!(cpu.step(&bytes), Ok(None), "{words:x?}");
}

#[test]
fn carry_arithmetic_uses_the_incoming_carry_before_the_shift() {
    let mut cpu = cpu(0x7fff_ffff, 0, 0);
    step(&mut cpu, &[0x2800]); // cmp r0, #0
    step(&mut cpu, &[0xeb50, 0x0251]); // adcs.w r2, r0, r1, lsr #1
    assert_eq!(cpu.registers()[2], 0x8000_0000);
    assert_eq!(
        cpu.flags(),
        Flags {
            n: true,
            v: true,
            ..Flags::default()
        }
    );

    step(&mut cpu, &[0x2101]); // movs r1, #1
    step(&mut cpu, &[0xeb70, 0x0251]); // sbcs.w r2, r0, r1, lsr #1
    assert_eq!(cpu.registers()[2], 0x7fff_fffe);
    assert_eq!(
        cpu.flags(),
        Flags {
            c: true,
            ..Flags::default()
        }
    );
    step(&mut cpu, &[0xea5f, 0x0231]); // rrxs r2, r1
    assert_eq!(cpu.registers()[2], 0x8000_0000);
    assert!(cpu.flags().c);
}

#[test]
fn replicated_immediates_preserve_carry_and_rotated_immediates_replace_it() {
    let mut cpu = cpu(0, 0, 0);
    step(&mut cpu, &[0xf05f, 0x4400]); // movs.w r4, #0x80000000
    assert!(cpu.flags().c);
    step(&mut cpu, &[0xf05f, 0x13ff]); // movs.w r3, #0xff00ff
    assert!(cpu.flags().c);
    assert_eq!(cpu.registers()[3], 0x00ff_00ff);
    step(&mut cpu, &[0xf05f, 0x5580]); // movs.w r5, #0x10000000
    assert!(!cpu.flags().c);
}

#[test]
fn it_preserves_implicit_shift_flags_but_commits_explicit_flags_and_tests() {
    let mut cpu = cpu(0, 0xc000_0000, 0);
    step(&mut cpu, &[0x2800]); // cmp r0, #0
    let flags = cpu.flags();
    step(&mut cpu, &[0xbf08]); // it eq
    step(&mut cpu, &[0x0048]); // lsleq r0, r1, #1
    assert_eq!(cpu.registers()[0], 0x8000_0000);
    assert_eq!(cpu.flags(), flags);
    step(&mut cpu, &[0xbf08]);
    step(&mut cpu, &[0xea5f, 0x0041]); // lslseq.w r0, r1, #1
    assert!(!cpu.flags().z && cpu.flags().n && cpu.flags().c);
    step(&mut cpu, &[0xbf18]); // it ne
    step(&mut cpu, &[0x4212]); // tstne r2, r2
    assert!(cpu.flags().z && cpu.flags().c);
}

#[test]
fn bitfields_include_bit_31_and_allow_whole_word_masks() {
    let mut cpu = cpu(0x100, 0xffff_ffff, 0);
    step(&mut cpu, &[0xf340, 0x1304]); // sbfx r3, r0, #4, #5
    assert_eq!(cpu.registers()[3] as i32, -16);
    step(&mut cpu, &[0xf361, 0x60df]); // bfi r0, r1, #27, #5
    assert_eq!(cpu.registers()[0], 0xf800_0100);
    step(&mut cpu, &[0xf36f, 0x001f]); // bfc r0, #0, #32
    assert_eq!(cpu.registers()[0], 0);
    step(&mut cpu, &[0xf3c1, 0x001f]); // ubfx r0, r1, #0, #32
    assert_eq!(cpu.registers()[0], u32::MAX);
}

#[test]
fn packed_arithmetic_keeps_each_lane_independent() {
    let mut cpu = cpu(0x1234_ffff, 0xff00_0100, 0);
    for (words, value) in [
        ([0xfa20, 0xf291], 0x1233_0000), // sxtab16 r2, r0, r1, ror #8
        ([0xfa30, 0xf291], 0x1333_0000), // uxtab16 r2, r0, r1, ror #8
        ([0xfac0, 0xf251], 0x0034_feff), // uqsub8 r2, r0, r1
        ([0xfa90, 0xf251], 0xffff_ffff), // uqadd16 r2, r0, r1
        ([0xeac0, 0x0221], 0x1234_ffff), // pkhtb r2, r0, r1, asr #32
    ] {
        step(&mut cpu, &words);
        assert_eq!(cpu.registers()[2], value, "{words:x?}");
    }
    step(&mut cpu, &[0xf3ef, 0x8300]); // mrs r3, apsr
    assert_eq!(cpu.registers()[3], 0);
}

#[test]
fn signed_halfword_accumulation_sets_sticky_q_without_setting_nzcv() {
    let mut cpu = cpu(0x8000, 0x8000_0000, 0x4000_0000);
    step(&mut cpu, &[0xfb10, 0x2311]); // smlabt r3, r0, r1, r2
    assert_eq!(cpu.registers()[3], 0x8000_0000);
    step(&mut cpu, &[0xf3ef, 0x8300]); // mrs r3, apsr
    assert_eq!(cpu.registers()[3], 1 << 27);
    step(&mut cpu, &[0xfb10, 0xf311]); // smulbt r3, r0, r1
    assert_eq!(cpu.registers()[3], 0x4000_0000);
    step(&mut cpu, &[0xf3ef, 0x8300]); // mrs r3, apsr
    assert_eq!(cpu.registers()[3], 1 << 27);
}

#[test]
fn long_multiply_reads_both_accumulators_before_overwriting_aliases() {
    for (words, expected) in [
        ([0xfbe0, 0x0161], [0xffff_ffff, 3]), // umaal r0, r1, r0, r1
        ([0xfbe0, 0x0101], [0xffff_fffc, 6]), // umlal r0, r1, r0, r1
        ([0xfbc0, 0x0101], [0xffff_fffc, 3]), // smlal r0, r1, r0, r1
    ] {
        let mut cpu = cpu(u32::MAX, 3, 0);
        step(&mut cpu, &words);
        assert_eq!(&cpu.registers()[..2], &expected);
    }
}

#[test]
fn invalid_stack_writes_fault_without_committing_registers_or_flags() {
    let mut cpu = cpu(3, 0, 0);
    cpu.set_sp(0x1000).unwrap();
    let before = cpu.clone();
    for (bytes, sp) in [
        (&[0x85, 0x46][..], 3),           // mov sp, r0
        (&[0x85, 0x44], 0x1003),          // add sp, r0
        (&[0x1d, 0xf1, 3, 0x0d], 0x1003), // adds.w sp, sp, #3
    ] {
        assert_eq!(cpu.step(bytes), Err(Fault::InvalidSp(sp)));
        assert_eq!(cpu, before);
    }
    step(&mut cpu, &[0xeb0d, 0x0d80]); // add.w sp, sp, r0, lsl #2
    step(&mut cpu, &[0x466f]); // mov r7, sp
    assert_eq!(cpu.registers()[7], 0x100c);
}

fn apsr(cpu: &mut Cpu) -> u32 {
    step(cpu, &[0xf3ef, 0x8c00]); // mrs r12, apsr
    cpu.registers()[12]
}

#[test]
fn scalar_saturation_latches_q_on_either_stage_and_leaves_nzcv_alone() {
    const Q: u32 = 1 << 27;
    for (words, r0, r1, r2, expected) in [
        ([0xfa80, 0xf282], 1, 0, i32::MAX, i32::MAX), // qadd r2, r2, r0 (Hero)
        ([0xfa80, 0xf2a1], 1, i32::MIN, 0, i32::MIN), // qsub r2, r1, r0
        ([0xfa80, 0xf291], i32::MAX, i32::MIN, 0, -1), // qdadd r2, r1, r0
        ([0xfa80, 0xf2b1], i32::MIN, -2, 0, i32::MAX - 1), // qdsub r2, r1, r0
    ] {
        let mut cpu = cpu(r0 as u32, r1 as u32, r2 as u32);
        step(&mut cpu, &[0x42a4]); // cmp r4, r4
        step(&mut cpu, &words);
        assert_eq!(cpu.registers()[2], expected as u32);
        assert_eq!(apsr(&mut cpu), 0x6000_0000 | Q);
        step(&mut cpu, &[0xfa84, 0xf284]); // qadd r2, r4, r4, no saturation
        assert_eq!(cpu.registers()[2], 0);
        assert_eq!(apsr(&mut cpu), 0x6000_0000 | Q);
        step(&mut cpu, &[0xf384, 0x8800]); // msr apsr_nzcvq, r4
        assert_eq!(apsr(&mut cpu), 0);
    }
}

#[test]
fn parallel_arithmetic_uses_full_lane_results_for_ge_and_keeps_q_clear() {
    // Columns are signed, signed saturation, signed halving, unsigned,
    // unsigned saturation and unsigned halving. All columns use the same inputs.
    let x = 0x8064_7ff6;
    let y = 0x01c8_640a;
    for (first, outputs, signed_ge, unsigned_ge) in [
        (
            0xfa80,
            [
                0x812c_e300,
                0x812c_7f00,
                0xc016_7100,
                0x812c_e300,
                0x81ff_e3ff,
                0x4096_7180,
            ],
            0x7,
            0x5,
        ),
        (
            0xfa90,
            [
                0x822c_e400,
                0x822c_7fff,
                0xc116_7200,
                0x822c_e400,
                0x822c_e400,
                0x4116_7200,
            ],
            0x3,
            0x0,
        ),
        (
            0xfaa0,
            [
                0xe46e_7e2e,
                0xe46e_7e2e,
                0xf237_3f17,
                0xe46e_7e2e,
                0xe46e_7e2e,
                0x7237_3f17,
            ],
            0x3,
            0x3,
        ),
        (
            0xfae0,
            [
                0x1c5a_81be,
                0x8000_7fff,
                0x8e2d_40df,
                0x1c5a_81be,
                0x1c5a_81be,
                0x0e2d_40df,
            ],
            0x3,
            0xc,
        ),
        (
            0xfad0,
            [
                0x7e9c_1bec,
                0x8000_1bec,
                0xbf4e_0df6,
                0x7e9c_1bec,
                0x7e9c_1bec,
                0x3f4e_0df6,
            ],
            0x3,
            0xf,
        ),
        (
            0xfac0,
            [
                0x7f9c_1bec,
                0x807f_1bec,
                0xbf4e_0df6,
                0x7f9c_1bec,
                0x7f00_1bec,
                0x3fce_0d76,
            ],
            0x6,
            0xb,
        ),
    ] {
        for (mode, expected) in [0, 1, 2, 4, 5, 6].into_iter().zip(outputs) {
            let mut cpu = cpu(x, y, 0x000a_0000);
            step(&mut cpu, &[0xf382, 0x8400]); // msr apsr_g, r2
            step(&mut cpu, &[first, 0xf201 | (mode << 4)]);
            assert_eq!(cpu.registers()[2], expected, "{first:x}, mode {mode}");
            let ge = match mode {
                0 => signed_ge,
                4 => unsigned_ge,
                _ => 10,
            };
            assert_eq!(apsr(&mut cpu), ge << 16);
            step(&mut cpu, &[0xfaa0, 0xf281]); // sel r2, r0, r1
            let (x, y) = (x.to_le_bytes(), y.to_le_bytes());
            let selected = std::array::from_fn(|lane| {
                if ge & (1 << lane) != 0 {
                    x[lane]
                } else {
                    y[lane]
                }
            });
            assert_eq!(cpu.registers()[2], u32::from_le_bytes(selected));
        }
    }
}

#[test]
fn packing_and_clamping_use_the_selected_halfwords_and_saturate_signed_inputs() {
    let mut packed = cpu(0x1234_5678, 0x89ab_cdef, 0);
    step(&mut packed, &[0xeac0, 0x2201]); // pkhbt r2, r0, r1, lsl #8
    assert_eq!(packed.registers()[2], 0xabcd_5678);
    step(&mut packed, &[0xeac0, 0x2221]); // pkhtb r2, r0, r1, asr #8
    assert_eq!(packed.registers()[2], 0x1234_abcd);

    for (words, expected) in [
        ([0xf321, 0x020b], 0xf800_07ff), // ssat16 r2, #12, r1
        ([0xf3a1, 0x020c], 0x0000_0fff), // usat16 r2, #12, r1
        ([0xf3a1, 0x0200], 0),           // usat16 r2, #0, r1
        ([0xf321, 0x02dd], 0xf000_0fff), // ssat r2, #30, r1, asr #3
        ([0xf381, 0x0203], 0),           // usat r2, #3, r1
    ] {
        let mut cpu = cpu(0, 0x8000_7fff, 0);
        step(&mut cpu, &words);
        assert_eq!(cpu.registers()[2], expected);
        assert_eq!(apsr(&mut cpu), if words[1] == 0x02dd { 0 } else { 1 << 27 });
    }
    let mut cpu = cpu(0x1234_5678, 0x89ab_cdef, u32::MAX);
    step(&mut cpu, &[0xfb70, 0xf301]); // usad8 r3, r0, r1
    assert_eq!(cpu.registers()[3], 476);
    step(&mut cpu, &[0xfb70, 0x2301]); // usada8 r3, r0, r1, r2
    assert_eq!(cpu.registers()[3], 475);
    assert_eq!(apsr(&mut cpu), 0);
}

#[test]
fn dsp_products_select_and_exchange_halves_before_accumulating() {
    let (x, y) = (0xfffe_0003, 0x0005_fffc);
    for (select, product) in [(0, -12), (1, 15), (2, 8), (3, -10)] {
        for a in [15, 2] {
            let mut cpu = cpu(x, y, 100);
            step(&mut cpu, &[0xfb10, a << 12 | 0x0301 | (select << 4)]);
            let expected = product + if a == 2 { 100 } else { 0 };
            assert_eq!(cpu.registers()[3], expected as u32);
        }
    }
    for (op, exchange, product) in [
        (0xfb20, 0, -22),
        (0xfb20, 1, 23),
        (0xfb40, 0, -2),
        (0xfb40, 1, 7),
    ] {
        for a in [15, 2] {
            let mut cpu = cpu(x, y, 100);
            step(&mut cpu, &[op, a << 12 | 0x0301 | (exchange << 4)]);
            let expected = product + if a == 2 { 100 } else { 0 };
            assert_eq!(cpu.registers()[3], expected as u32);
            assert_eq!(apsr(&mut cpu), 0);
        }
        let mut cpu = cpu(x, y, 1);
        let long = if op == 0xfb20 { 0xfbc0 } else { 0xfbd0 };
        step(&mut cpu, &[long, 0x23c1 | (exchange << 4)]);
        let expected = (1 + product) as i64;
        assert_eq!(cpu.registers()[2], expected as u32);
        assert_eq!(cpu.registers()[3], (expected >> 32) as u32);
    }
}

#[test]
fn word_and_high_products_apply_their_binary_point_and_round_only_when_requested() {
    for (op, a, select, expected) in [
        (0xfb30, 15, 0, -10),
        (0xfb30, 15, 1, 12),
        (0xfb30, 2, 0, 90),
        (0xfb30, 2, 1, 112),
        (0xfb50, 15, 0, 1),
        (0xfb50, 15, 1, 2),
        (0xfb50, 2, 0, 101),
        (0xfb50, 2, 1, 102),
        (0xfb60, 2, 0, 98),
        (0xfb60, 2, 1, 99),
    ] {
        let (x, y) = if op == 0xfb30 {
            (0x0002_8000, 0x0005_fffc)
        } else {
            (0x6000_0000, 4)
        };
        let mut cpu = cpu(x, y, 100);
        step(&mut cpu, &[op, a << 12 | 0x0301 | (select << 4)]);
        assert_eq!(cpu.registers()[3], expected as u32);
        assert_eq!(apsr(&mut cpu), 0);
    }
}

#[test]
fn multiply_overflow_sets_q_only_when_the_final_signed_result_overflows() {
    let mut dual = cpu(0x8000_8000, 0x8000_8000, u32::MAX);
    step(&mut dual, &[0xfb20, 0x2301]); // smlad r3, r0, r1, r2
    assert_eq!(dual.registers()[3], i32::MAX as u32);
    assert_eq!(apsr(&mut dual), 0);
    step(&mut dual, &[0xfb20, 0xf301]); // smuad r3, r0, r1
    assert_eq!(dual.registers()[3], i32::MIN as u32);
    assert_eq!(apsr(&mut dual), 1 << 27);
    step(&mut dual, &[0xfbc0, 0x23c1]); // smlald r2, r3, r0, r1
    assert_eq!(&dual.registers()[2..4], &[0x7fff_ffff, 0x8000_0001]);

    let mut word = cpu(0x7fff_ffff, 0x7fff, 0x7fff_ffff);
    step(&mut word, &[0xfb30, 0x2301]); // smlawb r3, r0, r1, r2
    assert_eq!(word.registers()[3], 0xbfff_7ffe);
    assert_eq!(apsr(&mut word), 1 << 27);
}
