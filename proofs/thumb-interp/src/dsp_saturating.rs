//! Formal equivalence proofs for ARMv7E-M saturating DSP instructions:
//! `QADD`, `QSUB`, `QDADD`, `QDSUB`, `SSAT`, `USAT`, `SSAT16`, `USAT16`.
//!
//! Reference: Arm DDI 0403E.e §§A2.2.1 (`SignedSatQ`, `UnsignedSatQ`),
//! A7.7.99 (`QADD`), A7.7.102 (`QDADD`), A7.7.103 (`QDSUB`), A7.7.104 (`QSUB`),
//! A7.7.152 (`SSAT`), A7.7.153 (`SSAT16`), A7.7.207 (`USAT`), A7.7.208 (`USAT16`).

use crate::{any_flags, decode32};
use keel_disasm::thumb::Operation;
use keel_disasm::thumb::alu::{Alu, ScalarSaturating, Shift};
use keel_thumb_interp::Cpu;

/// Independent specification of Arm DDI 0403E.e `SignedSatQ(i, N)` for `1 <= N <= 32`.
/// Returns `(sign_extended_32bit_result, saturated)`.
fn spec_signed_sat_q(i: i64, n: u8) -> (i32, bool) {
    debug_assert!((1..=32).contains(&n));
    let max = (1_i64 << (n - 1)) - 1;
    let min = -(1_i64 << (n - 1));
    if i > max {
        (max as i32, true)
    } else if i < min {
        (min as i32, true)
    } else {
        (i as i32, false)
    }
}

/// Independent specification of Arm DDI 0403E.e `UnsignedSatQ(i, N)` for `0 <= N <= 31`.
/// Returns `(zero_extended_32bit_result, saturated)`.
fn spec_unsigned_sat_q(i: i64, n: u8) -> (u32, bool) {
    debug_assert!(n <= 31);
    let max = (1_i64 << n) - 1;
    if i > max {
        (max as u32, true)
    } else if i < 0 {
        (0, true)
    } else {
        (i as u32, false)
    }
}

#[kani::proof]
fn verify_qadd_exact_saturation_and_sticky_q() {
    let rn: u32 = kani::any();
    let rm: u32 = kani::any();
    let flags = any_flags();
    let q_in: bool = kani::any();
    let ge_in: u8 = kani::any::<u8>() & 0x0f;

    let op = Alu::ScalarSaturating {
        kind: ScalarSaturating::Qadd,
        rd: 2,
        rn: 1,
        rm: 0,
    };
    // QADD r2, r1, r0: T1 encoding 0xfa80 | Rn(0), 0xf080 | Rd(2)<<8 | Rm(1)
    assert_eq!(decode32(0xfa80, 0xf281), Operation::Alu(op));

    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_reg(0, rn);
    cpu.kani_set_reg(1, rm);
    cpu.kani_set_apsr(flags, q_in, ge_in);
    cpu.kani_exec_alu(op, false).unwrap();

    let (expected, sat) = spec_signed_sat_q(i64::from(rm as i32) + i64::from(rn as i32), 32);
    assert_eq!(cpu.registers()[2], expected as u32);
    assert_eq!(cpu.kani_q(), q_in || sat);
    assert_eq!(cpu.flags(), flags);
    assert_eq!(cpu.kani_ge(), ge_in);
}

#[kani::proof]
fn verify_qsub_exact_saturation_and_sticky_q() {
    let rn: u32 = kani::any();
    let rm: u32 = kani::any();
    let flags = any_flags();
    let q_in: bool = kani::any();
    let ge_in: u8 = kani::any::<u8>() & 0x0f;

    let op = Alu::ScalarSaturating {
        kind: ScalarSaturating::Qsub,
        rd: 2,
        rn: 1,
        rm: 0,
    };
    // QSUB r2, r1, r0: R[2] = SignedSat(SInt(R[1]) - SInt(R[0]), 32)
    assert_eq!(decode32(0xfa80, 0xf2a1), Operation::Alu(op));

    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_reg(0, rn);
    cpu.kani_set_reg(1, rm);
    cpu.kani_set_apsr(flags, q_in, ge_in);
    cpu.kani_exec_alu(op, false).unwrap();

    let (expected, sat) = spec_signed_sat_q(i64::from(rm as i32) - i64::from(rn as i32), 32);
    assert_eq!(cpu.registers()[2], expected as u32);
    assert_eq!(cpu.kani_q(), q_in || sat);
    assert_eq!(cpu.flags(), flags);
    assert_eq!(cpu.kani_ge(), ge_in);
}

#[kani::proof]
fn verify_qdadd_exact_two_stage_saturation_and_sticky_q() {
    let rn: u32 = kani::any();
    let rm: u32 = kani::any();
    let flags = any_flags();
    let q_in: bool = kani::any();
    let ge_in: u8 = kani::any::<u8>() & 0x0f;

    let op = Alu::ScalarSaturating {
        kind: ScalarSaturating::Qdadd,
        rd: 2,
        rn: 1,
        rm: 0,
    };
    // QDADD r2, r1, r0
    assert_eq!(decode32(0xfa80, 0xf291), Operation::Alu(op));

    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_reg(0, rn);
    cpu.kani_set_reg(1, rm);
    cpu.kani_set_apsr(flags, q_in, ge_in);
    cpu.kani_exec_alu(op, false).unwrap();

    let (doubled, sat1) = spec_signed_sat_q(2 * i64::from(rn as i32), 32);
    let (expected, sat2) = spec_signed_sat_q(i64::from(rm as i32) + i64::from(doubled), 32);
    assert_eq!(cpu.registers()[2], expected as u32);
    assert_eq!(cpu.kani_q(), q_in || sat1 || sat2);
    assert_eq!(cpu.flags(), flags);
    assert_eq!(cpu.kani_ge(), ge_in);
}

#[kani::proof]
fn verify_qdsub_exact_two_stage_saturation_and_sticky_q() {
    let rn: u32 = kani::any();
    let rm: u32 = kani::any();
    let flags = any_flags();
    let q_in: bool = kani::any();
    let ge_in: u8 = kani::any::<u8>() & 0x0f;

    let op = Alu::ScalarSaturating {
        kind: ScalarSaturating::Qdsub,
        rd: 2,
        rn: 1,
        rm: 0,
    };
    // QDSUB r2, r1, r0
    assert_eq!(decode32(0xfa80, 0xf2b1), Operation::Alu(op));

    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_reg(0, rn);
    cpu.kani_set_reg(1, rm);
    cpu.kani_set_apsr(flags, q_in, ge_in);
    cpu.kani_exec_alu(op, false).unwrap();

    let (doubled, sat1) = spec_signed_sat_q(2 * i64::from(rn as i32), 32);
    let (expected, sat2) = spec_signed_sat_q(i64::from(rm as i32) - i64::from(doubled), 32);
    assert_eq!(cpu.registers()[2], expected as u32);
    assert_eq!(cpu.kani_q(), q_in || sat1 || sat2);
    assert_eq!(cpu.flags(), flags);
    assert_eq!(cpu.kani_ge(), ge_in);
}

#[kani::proof]
fn verify_ssat_exact_clamping_shifts_and_sticky_q() {
    let rn: u32 = kani::any();
    let sat_imm: u8 = kani::any();
    let asr: bool = kani::any();
    let shift_n: u8 = kani::any();
    kani::assume(sat_imm < 32);
    kani::assume(shift_n < 32);
    // DDI 0403E.e §A7.7.152: sh=1 with imm3:imm2 == 0 encodes SSAT16, not SSAT.
    kani::assume(!(asr && shift_n == 0));

    let flags = any_flags();
    let q_in: bool = kani::any();
    let ge_in: u8 = kani::any::<u8>() & 0x0f;

    let saturate_to = sat_imm + 1;
    let op = Alu::Clamp {
        rd: 2,
        rn: 0,
        signed: true,
        bits: saturate_to,
        halfwords: false,
        shift: if asr { Shift::Asr } else { Shift::Lsl },
        amount: shift_n,
    };

    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_reg(0, rn);
    cpu.kani_set_apsr(flags, q_in, ge_in);
    cpu.kani_exec_alu(op, false).unwrap();

    // DDI 0403E.e §A7.7.152: operand = Shift(R[n], shift_t, shift_n, APSR.C) (32-bit shift)
    let operand: u32 = if asr {
        ((rn as i32) >> shift_n) as u32
    } else {
        rn << shift_n
    };
    let (expected, sat) = spec_signed_sat_q(i64::from(operand as i32), saturate_to);
    assert_eq!(cpu.registers()[2], expected as u32);
    assert_eq!(cpu.kani_q(), q_in || sat);
    assert_eq!(cpu.flags(), flags);
    assert_eq!(cpu.kani_ge(), ge_in);
}

#[kani::proof]
fn verify_usat_exact_clamping_shifts_and_sticky_q() {
    let rn: u32 = kani::any();
    let sat_imm: u8 = kani::any();
    let asr: bool = kani::any();
    let shift_n: u8 = kani::any();
    kani::assume(sat_imm < 32);
    kani::assume(shift_n < 32);
    // DDI 0403E.e §A7.7.207: sh=1 with imm3:imm2 == 0 encodes USAT16, not USAT.
    kani::assume(!(asr && shift_n == 0));

    let flags = any_flags();
    let q_in: bool = kani::any();
    let ge_in: u8 = kani::any::<u8>() & 0x0f;

    let op = Alu::Clamp {
        rd: 2,
        rn: 0,
        signed: false,
        bits: sat_imm,
        halfwords: false,
        shift: if asr { Shift::Asr } else { Shift::Lsl },
        amount: shift_n,
    };

    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_reg(0, rn);
    cpu.kani_set_apsr(flags, q_in, ge_in);
    cpu.kani_exec_alu(op, false).unwrap();

    let operand: u32 = if asr {
        ((rn as i32) >> shift_n) as u32
    } else {
        rn << shift_n
    };
    let (expected, sat) = spec_unsigned_sat_q(i64::from(operand as i32), sat_imm);
    assert_eq!(cpu.registers()[2], expected);
    assert_eq!(cpu.kani_q(), q_in || sat);
    assert_eq!(cpu.flags(), flags);
    assert_eq!(cpu.kani_ge(), ge_in);
}

#[kani::proof]
fn verify_ssat16_exact_lane_clamping_and_sticky_q() {
    let rn: u32 = kani::any();
    let sat_imm: u8 = kani::any();
    kani::assume(sat_imm < 16);

    let flags = any_flags();
    let q_in: bool = kani::any();
    let ge_in: u8 = kani::any::<u8>() & 0x0f;

    let saturate_to = sat_imm + 1;
    let op = Alu::Clamp {
        rd: 2,
        rn: 0,
        signed: true,
        bits: saturate_to,
        halfwords: true,
        shift: Shift::Lsl,
        amount: 0,
    };

    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_reg(0, rn);
    cpu.kani_set_apsr(flags, q_in, ge_in);
    cpu.kani_exec_alu(op, false).unwrap();

    let lo_in = (rn as u16) as i16;
    let hi_in = ((rn >> 16) as u16) as i16;
    let (lo_out, sat1) = spec_signed_sat_q(i64::from(lo_in), saturate_to);
    let (hi_out, sat2) = spec_signed_sat_q(i64::from(hi_in), saturate_to);
    let expected = ((hi_out as u32 & 0xffff) << 16) | (lo_out as u32 & 0xffff);
    assert_eq!(cpu.registers()[2], expected);
    assert_eq!(cpu.kani_q(), q_in || sat1 || sat2);
    assert_eq!(cpu.flags(), flags);
    assert_eq!(cpu.kani_ge(), ge_in);
}

#[kani::proof]
fn verify_usat16_exact_lane_clamping_and_sticky_q() {
    let rn: u32 = kani::any();
    let sat_imm: u8 = kani::any();
    kani::assume(sat_imm < 16);

    let flags = any_flags();
    let q_in: bool = kani::any();
    let ge_in: u8 = kani::any::<u8>() & 0x0f;

    let op = Alu::Clamp {
        rd: 2,
        rn: 0,
        signed: false,
        bits: sat_imm,
        halfwords: true,
        shift: Shift::Lsl,
        amount: 0,
    };

    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_reg(0, rn);
    cpu.kani_set_apsr(flags, q_in, ge_in);
    cpu.kani_exec_alu(op, false).unwrap();

    let lo_in = (rn as u16) as i16;
    let hi_in = ((rn >> 16) as u16) as i16;
    let (lo_out, sat1) = spec_unsigned_sat_q(i64::from(lo_in), sat_imm);
    let (hi_out, sat2) = spec_unsigned_sat_q(i64::from(hi_in), sat_imm);
    let expected = ((hi_out & 0xffff) << 16) | (lo_out & 0xffff);
    assert_eq!(cpu.registers()[2], expected);
    assert_eq!(cpu.kani_q(), q_in || sat1 || sat2);
    assert_eq!(cpu.flags(), flags);
    assert_eq!(cpu.kani_ge(), ge_in);
}
