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
fn fixed_point_conversions_truncate_saturate_and_extend_to_the_whole_register() {
    for (value, expected) in [
        // s32 with 12 fraction bits, u16 with 15, then s16 with 7 widened to 64 bits.
        (-1.5_f32, [-6144_i32 as u32, 0, -192_i32 as u32, u32::MAX]),
        (0.000_4, [1, 13, 0, 0]),
        (-0.000_4, [-1_i32 as u32, 0, 0, 0]),
        (1e9, [i32::MAX as u32, 0xffff, 0x7fff, 0]),
        (
            f32::NEG_INFINITY,
            [i32::MIN as u32, 0, 0xffff_8000, u32::MAX],
        ),
        (f32::NAN, [0; 4]),
    ] {
        let cpu = run(
            &[
                0xedd1, 0x7a00, // vldr s15, [r1]
                0xeeb0, 0x3a67, // vmov.f32 s6, s15
                0xeeb7, 0x4ae7, // vcvt.f64.f32 d4, s15
                0xeefe, 0x7aca, // vcvt.s32.f32 s15, s15, #12
                0xeebf, 0x3a60, // vcvt.u16.f32 s6, s6, #15
                0xeebe, 0x4b64, // vcvt.s16.f64 d4, d4, #7
                0xee17, 0x0a90, // vmov r0, s15
                0xee13, 0x1a10, // vmov r1, s6
                0xec53, 0x2b14, // vmov r2, r3, d4
            ],
            &mut value.to_le_bytes(),
        );
        assert_eq!(cpu.registers()[..4], expected, "{value}");
    }
}

#[test]
fn fixed_point_inputs_ignore_the_unused_high_half_and_round_once() {
    let mut values = [0x00ff_ffff_u32, 0x1234_8000].map(u32::to_le_bytes);
    let cpu = run(
        &[
            0xed91, 0x4b00, // vldr d4, [r1] loads s8 and s9
            0xeef0, 0x7a64, // vmov.f32 s15, s9
            0xeef0, 0x3a44, // vmov.f32 s7, s8
            0xeefa, 0x4a40, // vcvt.f32.s16 s9, s9, #16
            0xeefb, 0x7a66, // vcvt.f32.u16 s15, s15, #3
            0xeefa, 0x3ae0, // vcvt.f32.s32 s7, s7, #31
            0xee14, 0x0a90, // vmov r0, s9
            0xee17, 0x1a90, // vmov r1, s15
            0xee13, 0x2a90, // vmov r2, s7
        ],
        values.as_flattened_mut(),
    );
    assert_eq!(
        cpu.registers()[..3],
        [-0.5_f32, 4096.0, 16_777_215.0 / 2_147_483_648.0].map(f32::to_bits)
    );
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

fn core_pair(cpu: &Cpu, low: usize) -> u64 {
    let r = cpu.registers();
    u64::from(r[low]) | (u64::from(r[low + 1]) << 32)
}

#[test]
fn double_numeric_min_and_max_handle_nan_payloads_and_both_orders_of_signed_zero() {
    let one = 1.0_f64.to_bits();
    let qnan = 0x7ff8_0000_0000_0123;
    let snan = 0xfff0_0000_0000_0001;
    let quiet = snan | (1 << 51);
    let negative_zero = (-0.0_f64).to_bits();
    for (x, y, max, min) in [
        (negative_zero, 0, 0, negative_zero),
        (0, negative_zero, 0, negative_zero),
        (qnan, one, one, one),
        (one, qnan, one, one),
        (qnan, quiet, qnan, qnan),
        (snan, one, quiet, quiet),
        (qnan, snan, quiet, quiet),
    ] {
        let mut data = [x, y].map(u64::to_le_bytes);
        let cpu = run(
            &[
                0xed91, 0x4b00, // vldr d4, [r1]
                0xed91, 0x5b02, // vldr d5, [r1,#8]
                0xfe84, 0x2b05, // vmaxnm.f64 d2, d4, d5
                0xfe84, 0x3b45, // vminnm.f64 d3, d4, d5
                0xec51, 0x0b12, // vmov r0, r1, d2
                0xec53, 0x2b13, // vmov r2, r3, d3
            ],
            data.as_flattened_mut(),
        );
        assert_eq!(core_pair(&cpu, 0), max);
        assert_eq!(core_pair(&cpu, 2), min);
    }
}

#[test]
fn rounding_integral_values_obeys_ties_directions_and_the_current_fpscr_mode() {
    for (first, single, double, expected) in [
        (0xfeb8, 0x0a42, 0x0b44, -3.0), // vrinta
        (0xfeb9, 0x0a42, 0x0b44, -2.0), // vrintn
        (0xfeba, 0x0a42, 0x0b44, -2.0), // vrintp
        (0xfebb, 0x0a42, 0x0b44, -3.0), // vrintm
        (0xeeb6, 0x0ac2, 0x0bc4, -2.0), // vrintz
        (0xeeb6, 0x0a42, 0x0b44, -3.0), // vrintr
        (0xeeb7, 0x0a42, 0x0b44, -3.0), // vrintx
    ] {
        let cpu = run(
            &[
                0xf04f, 0x0200, // mov.w r2, #0
                0xf2c0, 0x0280, // movt r2, #0x80 (FPSCR.RMode = -inf)
                0xeee1, 0x2a10, // vmsr fpscr, r2
                0xed91, 0x2a00, // vldr s4, [r1]
                first, single, 0xee10, 0x3a10, // vmov r3, s0
                0xed91, 0x4b01, // vldr d4, [r1,#4]
                first, double, 0xec51, 0x0b10, // vmov r0, r1, d0
                0xeef1, 0x2a10, // vmrs r2, fpscr
            ],
            &mut [
                (-2.5_f32).to_le_bytes().as_slice(),
                &(-2.5_f64).to_le_bytes(),
            ]
            .concat(),
        );
        assert_eq!(cpu.registers()[3], (expected as f32).to_bits());
        assert_eq!(core_pair(&cpu, 0), f64::to_bits(expected));
        assert_eq!(cpu.registers()[2], 0x0080_0000);
    }
    for (bits, result) in [
        ((-0.25_f32).to_bits(), (-0.0_f32).to_bits()),
        (0x7f80_0042, 0x7fc0_0042),
        (f32::INFINITY.to_bits(), f32::INFINITY.to_bits()),
    ] {
        let cpu = run(
            &[0xed91, 0x2a00, 0xeeb6, 0x0ac2, 0xee10, 0x0a10],
            &mut bits.to_le_bytes(),
        );
        assert_eq!(cpu.registers()[0], result);
    }
}

#[test]
fn directed_conversions_round_before_saturating_to_signed_or_unsigned() {
    for (op, signed, unsigned) in [
        (0xfebc, -3, 3), // vcvta
        (0xfebd, -2, 2), // vcvtn
        (0xfebe, -2, 3), // vcvtp
        (0xfebf, -3, 2), // vcvtm
    ] {
        let cpu = run(
            &[
                0xed91, 0x2a00, // vldr s4, [r1]
                op, 0x0ac2, // vcvt?.s32.f32 s0,s4
                0xee10, 0x0a10, // vmov r0, s0
                0xed91, 0x4b01, // vldr d4, [r1,#4]
                op, 0x0b44, // vcvt?.u32.f64 s0,d4
                0xee10, 0x1a10, // vmov r1, s0
            ],
            &mut [(-2.5_f32).to_le_bytes().as_slice(), &2.5_f64.to_le_bytes()].concat(),
        );
        assert_eq!(cpu.registers()[..2], [signed as u32, unsigned]);
    }
    for (value, signed, unsigned) in [
        (f64::NAN, 0, 0),
        (f64::NEG_INFINITY, i32::MIN as u32, 0),
        (4_294_967_295.25, i32::MAX as u32, u32::MAX),
    ] {
        let cpu = run(
            &[
                0xed91, 0x4b00, // vldr d4, [r1]
                0xfebe, 0x0bc4, // vcvtp.s32.f64 s0, d4
                0xfebe, 0x1b44, // vcvtp.u32.f64 s2, d4
                0xee10, 0x0a10, // vmov r0, s0
                0xee11, 0x1a10, // vmov r1, s2
            ],
            &mut value.to_le_bytes(),
        );
        assert_eq!(cpu.registers()[..2], [signed, unsigned]);
    }
}

#[test]
fn fused_products_apply_both_signs_before_rounding_once_at_the_destination_width() {
    for (first, op, accumulator, negative_result) in [
        (0xeea1, 0x02, -1.0, true),  // vfma
        (0xeea1, 0x42, 1.0, false),  // vfms
        (0xee91, 0x42, -1.0, false), // vfnma
        (0xee91, 0x02, 1.0, true),   // vfnms
    ] {
        let sign = if negative_result { -1.0 } else { 1.0 };
        let eps = f32::EPSILON;
        let mut singles = [accumulator as f32, 1.0 + eps, 1.0 - eps].map(f32::to_le_bytes);
        let cpu = run(
            &[
                0xed91,
                0x0a00, // vldr s0, [r1]
                0xed91,
                0x1a01, // vldr s2, [r1,#4]
                0xed91,
                0x2a02, // vldr s4, [r1,#8]
                first,
                0x0a00 | op,
                0xee10,
                0x0a10, // vmov r0, s0
            ],
            singles.as_flattened_mut(),
        );
        assert_eq!(cpu.registers()[0], (sign as f32 * eps * eps).to_bits());
        let eps = f64::EPSILON;
        let mut doubles = [accumulator, 1.0 + eps, 1.0 - eps].map(f64::to_le_bytes);
        let cpu = run(
            &[
                0xed91,
                0x0b00, // vldr d0, [r1]
                0xed91,
                0x1b02, // vldr d1, [r1,#8]
                0xed91,
                0x2b04, // vldr d2, [r1,#16]
                first,
                0x0b00 | op,
                0xec51,
                0x0b10, // vmov r0, r1, d0
            ],
            doubles.as_flattened_mut(),
        );
        assert_eq!(core_pair(&cpu, 0), (sign * eps * eps).to_bits());
    }
}

#[test]
fn vsel_uses_apsr_conditions_and_copies_the_source_bits_at_both_widths() {
    for (first, flags, take_first) in [
        (0xfe01, 0x4000_0000, true), // EQ
        (0xfe01, 0x8000_0000, false),
        (0xfe11, 0x1000_0000, true), // VS
        (0xfe11, 0x4000_0000, false),
        (0xfe21, 0x9000_0000, true), // GE
        (0xfe21, 0x8000_0000, false),
        (0xfe31, 0x9000_0000, true), // GT
        (0xfe31, 0xd000_0000, false),
    ] {
        let mut data = [0x7ff0_0000_0000_0123, (-0.0_f64).to_bits()]
            .map(u64::to_le_bytes)
            .concat();
        data.extend_from_slice(
            [0x7f80_0123_u32, (-0.0_f32).to_bits(), flags]
                .map(u32::to_le_bytes)
                .as_flattened(),
        );
        let cpu = run(
            &[
                0x698a, // ldr r2,[r1,#24]
                0xf382, 0x8800, // msr apsr_nzcvq,r2
                0xed91, 0x1a04, // vldr s2,[r1,#16]
                0xed91, 0x2a05, // vldr s4,[r1,#20]
                first, 0x0a02, // vsel*.f32 s0,s2,s4
                0xee10, 0x3a10, // vmov r3,s0
                0xed91, 0x1b00, // vldr d1,[r1]
                0xed91, 0x2b02, // vldr d2,[r1,#8]
                first, 0x0b02, // vsel*.f64 d0,d1,d2
                0xec51, 0x0b10, // vmov r0,r1,d0
            ],
            &mut data,
        );
        assert_eq!(
            core_pair(&cpu, 0),
            if take_first {
                0x7ff0_0000_0000_0123
            } else {
                1 << 63
            }
        );
        assert_eq!(
            cpu.registers()[3],
            if take_first { 0x7f80_0123 } else { 1 << 31 }
        );
    }
}

#[test]
fn unconditional_fp_encodings_are_rejected_in_an_it_slot_even_when_skipped() {
    let mut cpu = Cpu::new(1).unwrap();
    cpu.step(&0xbf08_u16.to_le_bytes()).unwrap(); // it eq (Z=0)
    let before = cpu.clone();
    for words in [
        [0xfeb8_u16, 0x0a42],
        [0xfebc, 0x0ac2],
        [0xfe01, 0x0a02],
        [0xfe84, 0x2b05],
    ] {
        assert_eq!(
            cpu.step(words.map(u16::to_le_bytes).as_flattened()),
            Err(Fault::InvalidIt(2))
        );
        assert_eq!(cpu, before);
    }
}

#[test]
fn double_arithmetic_transfers_and_conversions_share_the_d_register_bank() {
    let mut data = [0; 16];
    let cpu = run(
        &[
            0xec41, 0x0b10, // vmov d0, r0, r1 (both zero)
            0x2204, // movs r2, #4
            0xee02, 0x2a10, // vmov s4, r2
            0xeeb8, 0x1bc2, // vcvt.f64.s32 d1, s4
            0xee30, 0x2b01, // vadd.f64 d2, d0, d1
            0xee32, 0x3b40, // vsub.f64 d3, d2, d0
            0xee23, 0x4b01, // vmul.f64 d4, d3, d1
            0xee84, 0x5b03, // vdiv.f64 d5, d4, d3
            0xeeb1, 0x5bc5, // vsqrt.f64 d5, d5
            0xeeb1, 0x5b45, // vneg.f64 d5, d5
            0xeeb0, 0x5bc5, // vabs.f64 d5, d5
            0xeeb4, 0x5bc0, // vcmpe.f64 d5, d0
            0xeef1, 0xfa10, // vmrs apsr_nzcv, fpscr
            0xed86, 0x5b02, // vstr d5, [r6,#8]
            0xed96, 0x6b02, // vldr d6, [r6,#8]
            0xeeb7, 0x0bc6, // vcvt.f32.f64 s0, d6
            0xeeb7, 0x7ac0, // vcvt.f64.f32 d7, s0
            0xec51, 0x0b17, // vmov r0, r1, d7
        ],
        &mut data,
    );
    assert_eq!(&data[8..], &2.0_f64.to_le_bytes());
    assert_eq!(core_pair(&cpu, 0), 2.0_f64.to_bits());
    assert_eq!(
        cpu.flags(),
        Flags {
            c: true,
            ..Flags::default()
        }
    );
}

#[test]
fn core_pairs_round_trip_two_adjacent_s_registers_across_a_double_register_boundary() {
    let cpu = run(
        &[
            0x2012, 0x2134, // movs r0,#18; movs r1,#52
            0xec41, 0x0a30, // vmov s1, s2, r0, r1
            0xec53, 0x2a30, // vmov r2, r3, s1, s2
            0xec55, 0x4b10, // vmov r4, r5, d0
        ],
        &mut [],
    );
    assert_eq!(cpu.registers()[2..6], [18, 52, 0, 18]);
}

#[test]
fn vmls_and_vnmla_flip_the_sign_bit_of_a_nan_product() {
    // ARM DDI 0403E.e §§A7.7.240, A7.7.245 (confirmed on STM32H723VG silicon):
    // VMLS/VNMLA apply FPNeg to the product before FPAdd, flipping bit 31 of +qNaN to -qNaN.
    let mut data = [0.0_f32.to_bits(), 1.5_f32.to_bits(), 0x7fc0_0000_u32]
        .map(u32::to_le_bytes)
        .concat();
    let cpu = run(
        &[
            0xed91, 0x0a00, // vldr s0, [r1, #0] (+0.0)
            0xed91, 0x1a01, // vldr s2, [r1, #4] (1.5)
            0xed91, 0x2a02, // vldr s4, [r1, #8] (+qNaN = 0x7fc0_0000)
            0xee01, 0x0a42, // vmls.f32 s0, s2, s4 -> 0xffc0_0000
            0xee10, 0x2a10, // vmov r2, s0
            0xed91, 0x0a00, // vldr s0, [r1, #0] (+0.0)
            0xee11, 0x0a42, // vnmla.f32 s0, s2, s4 -> 0xffc0_0000
            0xee10, 0x3a10, // vmov r3, s0
        ],
        &mut data,
    );
    assert_eq!(cpu.registers()[2], 0xffc0_0000);
    assert_eq!(cpu.registers()[3], 0xffc0_0000);
}

#[test]
fn fp_mul_and_vnmul_prioritize_snan_preserve_payload_and_sign_default_nan() {
    // Arm DDI 0403E.e §A2.2.1 (FPProcessNaNs, FPDefaultNaN) and §A7.7.245 (VNMUL):
    // 1. When rn is qNaN and rm is sNaN, FPMul quiets and propagates rm (sNaN beats qNaN),
    //    and VNMUL flips bit 31 of that quieted payload.
    // 2. When 0.0 * +Inf generates a default NaN (+qNaN = 0x7fc0_0000), VNMUL flips bit 31
    //    to -qNaN (0xffc0_0000), independent of host architecture.
    let qnan = 0x7fc0_0001_u32;
    let snan = 0x7f80_0002_u32;
    let mut data = [
        qnan,
        snan,
        0.0_f32.to_bits(),
        f32::INFINITY.to_bits(),
        0xffc0_0123_u32,
        1.5_f32.to_bits(),
    ]
    .map(u32::to_le_bytes)
    .concat();
    let cpu = run(
        &[
            0xed91, 0x1a00, // vldr s2, [r1, #0] (+qNaN payload 1)
            0xed91, 0x2a01, // vldr s4, [r1, #4] (+sNaN payload 2)
            0xee21, 0x0a42, // vnmul.f32 s0, s2, s4 -> -(quiet(sNaN)) = 0xffc0_0002
            0xee10, 0x0a10, // vmov r0, s0
            0xed91, 0x1a02, // vldr s2, [r1, #8] (+0.0)
            0xed91, 0x2a03, // vldr s4, [r1, #12] (+Inf)
            0xee21, 0x0a42, // vnmul.f32 s0, s2, s4 -> -(FPDefaultNaN) = 0xffc0_0000
            0xee10, 0x2a10, // vmov r2, s0
            0xed91, 0x0a02, // vldr s0, [r1, #8] (+0.0)
            0xed91, 0x1a05, // vldr s2, [r1, #20] (1.5)
            0xed91, 0x2a04, // vldr s4, [r1, #16] (-qNaN payload 0x123)
            0xee01, 0x0a42, // vmls.f32 s0, s2, s4 -> +qNaN payload 0x123 = 0x7fc0_0123
            0xee10, 0x3a10, // vmov r3, s0
        ],
        &mut data,
    );
    assert_eq!(cpu.registers()[0], 0xffc0_0002);
    assert_eq!(cpu.registers()[2], 0xffc0_0000);
    assert_eq!(cpu.registers()[3], 0x7fc0_0123);
}
