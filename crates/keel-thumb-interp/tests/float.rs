//! FPv5-D16 encodings assembled independently for Cortex-M7.
use keel_thumb_interp::{Cpu, Fault, Flags};

fn run(code: &[u16], data: &mut [u8]) -> Cpu {
    let mut cpu = Cpu::new(0x1001).unwrap();
    let bytes: Vec<_> = code
        .iter()
        .copied()
        .chain([0xbe00])
        .flat_map(u16::to_le_bytes)
        .collect();
    cpu.run_with_ram(0x1000, &bytes, 0, data, 100).unwrap();
    cpu
}

#[test]
fn vmrs_publishes_the_comparison_to_apsr_even_in_an_it_slot() {
    let cpu = run(
        &[
            0x2800, // cmp r0, #0
            0xeeb7, 0x1a00, // vmov.f32 s2, #1
            0xeeb8, 0x2a00, // vmov.f32 s4, #-2
            0xeeb4, 0x1a42, // vcmp.f32 s2, s4
            0xfe71, 0x2a02, // vselgt.f32 s5, s2, s4
            0xee12, 0x0a90, // vmov r0, s5
            0xbf98, // it ls
            0xeef1, 0xfa10, // vmrsls apsr_nzcv, fpscr
            0xfe71, 0x2a02, // vselgt.f32 s5, s2, s4
            0xee12, 0x1a90, // vmov r1, s5
        ],
        &mut [],
    );
    assert_eq!(
        cpu.registers()[..2],
        [(-2.0_f32).to_bits(), 1.0_f32.to_bits()]
    );
    assert_eq!(
        cpu.flags(),
        Flags {
            c: true,
            ..Flags::default()
        }
    );
}

#[test]
fn multiply_accumulate_rounds_before_the_add_unless_fused() {
    let eps = f32::EPSILON;
    let mut values = [1.0 + eps, 1.0 - eps].map(f32::to_le_bytes);
    let cpu = run(
        &[
            0xed91, 0x1b00, // vldr d1, [r1] loads s2 and s3
            0xeebf, 0x0a00, // vmov.f32 s0, #-1
            0xeeff, 0x0a00, // vmov.f32 s1, #-1
            0xee01, 0x0a21, // vmla.f32 s0, s2, s3
            0xeee1, 0x0a21, // vfma.f32 s1, s2, s3
            0xee10, 0x0a10, // vmov r0, s0
            0xee10, 0x1a90, // vmov r1, s1
        ],
        values.as_flattened_mut(),
    );
    assert_eq!(cpu.registers()[..2], [0, (-eps * eps).to_bits()]);
}

#[test]
fn double_conversions_truncate_or_round_and_saturate() {
    for (value, expected) in [
        (-3.5_f64, [-3_i32 as u32, -4_i32 as u32, 0]),
        (2.5, [2, 2, 2]),
        (f64::INFINITY, [i32::MAX as u32, i32::MAX as u32, u32::MAX]),
        (f64::NAN, [0; 3]),
    ] {
        let cpu = run(
            &[
                0xed91, 0x4b00, // vldr d4, [r1]
                0xeefd, 0x2bc4, // vcvt.s32.f64 s5, d4
                0xeebd, 0x3b44, // vcvtr.s32.f64 s6, d4
                0xeefc, 0x3bc4, // vcvt.u32.f64 s7, d4
                0xee12, 0x0a90, // vmov r0, s5
                0xee13, 0x1a10, // vmov r1, s6
                0xee13, 0x2a90, // vmov r2, s7
            ],
            &mut value.to_le_bytes(),
        );
        assert_eq!(cpu.registers()[..3], expected);
    }
}

#[test]
fn numeric_min_and_max_distinguish_signed_zero_and_unordered_comparisons() {
    let negative_zero = (-0.0_f32).to_bits();
    let one = 1.0_f32.to_bits();
    for (x, y, expected) in [
        (negative_zero, 0, [0, negative_zero]),
        (0, negative_zero, [0, negative_zero]),
        (0x7fc0_0011, one, [one, one]),
        (0x7f80_0011, one, [0x7fc0_0011; 2]),
    ] {
        let mut values = [x, y].map(u32::to_le_bytes);
        let cpu = run(
            &[
                0xed91, 0x0b00, // vldr d0, [r1]
                0xeeb5, 0x0a40, // vcmp.f32 s0, #0
                0xeef1, 0xfa10, // vmrs apsr_nzcv, fpscr
                0xfe80, 0x1a20, // vmaxnm.f32 s2, s0, s1
                0xfec0, 0x1a60, // vminnm.f32 s3, s0, s1
                0xee11, 0x0a10, // vmov r0, s2
                0xee11, 0x1a90, // vmov r1, s3
            ],
            values.as_flattened_mut(),
        );
        assert_eq!(cpu.registers()[..2], expected);
        let unordered = f32::from_bits(x).is_nan();
        assert_eq!(
            cpu.flags(),
            Flags {
                n: false,
                z: !unordered,
                c: true,
                v: unordered
            }
        );
    }
}

#[test]
fn vpush_and_vpop_commit_the_entire_register_list_or_leave_state_unchanged() {
    let mut cpu = Cpu::new(0x1001).unwrap();
    cpu.set_sp(16).unwrap();
    let mut memory = [0u8; 16];
    let code: [u16; 13] = [
        0xeeb7, 0x1a00, // vmov.f32 s2, #1
        0xeeb4, 0x0b00, // vmov.f64 d0, #0.125
        0xed2d, 0x0b04, // vpush {d0, d1}
        0xecbd, 0x2b04, // vpop {d2, d3}
        0xec51, 0x0b12, // vmov r0, r1, d2
        0xec53, 0x2b13, // vmov r2, r3, d3
        0xbe00,
    ];
    let bytes = code.map(u16::to_le_bytes);
    let run = |cpu: &mut Cpu, memory: &mut [u8]| {
        cpu.run_with_ram(0x1000, bytes.as_flattened(), 0, memory, 10)
    };
    assert_eq!(run(&mut cpu, &mut memory[..12]), Err(Fault::Write(0)));
    assert_eq!(memory, [0; 16]);
    assert_eq!(cpu.registers()[13], 16);
    assert_eq!(cpu.pc(), 0x1008);
    assert_eq!(
        cpu.run_with_ram(0x1000, bytes.as_flattened(), 0, &mut memory, 1),
        Err(Fault::Limit(0x100c))
    );
    let before = cpu.clone();
    assert_eq!(run(&mut cpu, &mut memory[..12]), Err(Fault::Read(0)));
    assert_eq!(cpu, before);
    run(&mut cpu, &mut memory).unwrap();
    assert_eq!(cpu.registers()[..4], [0, 0x3fc0_0000, 0x3f80_0000, 0]);
    assert_eq!(cpu.registers()[13], 16);
}
