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
