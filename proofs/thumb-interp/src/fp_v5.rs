//! Formal equivalence proofs for Cortex-M7 FPv5-D16 corner cases:
//! - `FPNeg` and `FPProcessNaNs` sign-bit behavior in `VMLS`, `VNMLA`, `VNMLS`, `VNMUL`
//! - `VMINNM` and `VMAXNM` (including `-0.0` vs `+0.0`, `qNaN`, and `sNaN`)
//! - `VSEL` (`EQ`, `VS`, `GE`, `GT` for `f32` and `f64`, preserving raw NaN bits)
//! - Directed rounding (`VRINTA`/`N`/`P`/`M`, `VCVTA`/`N`/`P`/`M` for `f32 -> s32/u32`)
//!
//! Reference: Arm DDI 0403E.e §§A2.2.1 (`FPNeg`, `FPProcessNaN`, `FPProcessNaNs`,
//! `FPMaxNum`, `FPMinNum`, `FPRoundInt`, `FPToFixed`), A7.7.224–225, A7.7.239–245,
//! A7.7.251, A7.7.254.

use crate::{any_flags, decode32};
use keel_disasm::thumb::{Condition, Float, FloatBinary, FloatReg, FloatRound, Operation};
use keel_thumb_interp::Cpu;

const F32_SIGN: u32 = 0x8000_0000;
const F32_EXP_MASK: u32 = 0x7f80_0000;
const F32_FRAC_MASK: u32 = 0x007f_ffff;
const F32_QUIET_BIT: u32 = 0x0040_0000;

fn f32_is_nan(b: u32) -> bool {
    (b & F32_EXP_MASK) == F32_EXP_MASK && (b & F32_FRAC_MASK) != 0
}

fn f32_is_snan(b: u32) -> bool {
    f32_is_nan(b) && (b & F32_QUIET_BIT) == 0
}

fn f32_is_qnan(b: u32) -> bool {
    f32_is_nan(b) && (b & F32_QUIET_BIT) != 0
}

fn f32_is_zero(b: u32) -> bool {
    (b & !F32_SIGN) == 0
}

/// Independent Arm DDI 0403E.e `FPProcessNaNs(op1, op2)` (default DN=0).
fn spec_fp_process_nans(op1: u32, op2: u32) -> Option<u32> {
    if f32_is_snan(op1) {
        Some(op1 | F32_QUIET_BIT)
    } else if f32_is_snan(op2) {
        Some(op2 | F32_QUIET_BIT)
    } else if f32_is_qnan(op1) {
        Some(op1)
    } else if f32_is_qnan(op2) {
        Some(op2)
    } else {
        None
    }
}

/// Independent Arm DDI 0403E.e `FPNeg(op)` flips the sign bit unconditionally, even on NaNs.
fn spec_fp_neg(op: u32) -> u32 {
    op ^ F32_SIGN
}

/// Pure bit-level Arm DDI 0403E.e `FPRoundInt` for IEEE-754 `f32` (DN=0).
fn spec_f32_round_int(bits: u32, mode: FloatRound) -> u32 {
    let sign = bits & F32_SIGN;
    let exp = ((bits >> 23) & 0xff) as i32;
    let frac = bits & F32_FRAC_MASK;

    if exp == 255 && frac != 0 {
        return bits | F32_QUIET_BIT;
    }
    if exp == 255 || exp >= 127 + 23 || (exp == 0 && frac == 0) {
        return bits;
    }

    let neg = sign != 0;
    if exp < 127 {
        let is_half = exp == 126 && frac == 0;
        let gt_half = exp == 126 && frac != 0;
        let round_up = match mode {
            FloatRound::Away => is_half || gt_half,
            FloatRound::Nearest => gt_half,
            FloatRound::PlusInfinity => !neg,
            FloatRound::MinusInfinity => neg,
            FloatRound::Zero => false,
            FloatRound::Current | FloatRound::CurrentExact => unreachable!(),
        };
        return if round_up { sign | 0x3f80_0000 } else { sign };
    }

    let e = (exp - 127) as u32;
    let frac_bits = 23 - e;
    let half_bit = 1_u32 << (frac_bits - 1);
    let frac_mask = (1_u32 << frac_bits) - 1;
    let rem = bits & frac_mask;
    if rem == 0 {
        return bits;
    }

    let lsb_odd = ((bits >> frac_bits) & 1) != 0;
    let increment = match mode {
        FloatRound::Away => rem >= half_bit,
        FloatRound::Nearest => rem > half_bit || (rem == half_bit && lsb_odd),
        FloatRound::PlusInfinity => !neg,
        FloatRound::MinusInfinity => neg,
        FloatRound::Zero => false,
        FloatRound::Current | FloatRound::CurrentExact => unreachable!(),
    };
    let truncated = bits & !frac_mask;
    if increment {
        truncated + (1_u32 << frac_bits)
    } else {
        truncated
    }
}

/// Pure bit-level Arm DDI 0403E.e `FPToFixed` for `f32` -> `s32` / `u32` (fbits = 0).
fn spec_f32_to_int(bits: u32, signed: bool, mode: FloatRound) -> u32 {
    if f32_is_nan(bits) {
        return 0;
    }
    let rounded = spec_f32_round_int(bits, mode);
    let neg = (rounded & F32_SIGN) != 0;
    let exp = ((rounded >> 23) & 0xff) as i32;
    let frac = rounded & F32_FRAC_MASK;

    if exp == 255 {
        return if signed {
            if neg {
                i32::MIN as u32
            } else {
                i32::MAX as u32
            }
        } else if neg {
            0
        } else {
            u32::MAX
        };
    }
    if exp == 0 && frac == 0 {
        return 0;
    }

    let e = (exp - 127) as u32;
    let sig = u64::from(0x0080_0000 | frac);
    let mag_ge_2p32 = e >= 32;

    if signed {
        if mag_ge_2p32 || e == 31 {
            return if neg {
                i32::MIN as u32
            } else {
                i32::MAX as u32
            };
        }
        let mag: u32 = if e >= 23 {
            (sig << (e - 23)) as u32
        } else {
            (sig >> (23 - e)) as u32
        };
        if neg { mag.wrapping_neg() } else { mag }
    } else {
        if neg {
            return 0;
        }
        if mag_ge_2p32 {
            return u32::MAX;
        }
        if e >= 23 {
            (sig << (e - 23)) as u32
        } else {
            (sig >> (23 - e)) as u32
        }
    }
}

#[kani::proof]
fn verify_fp_vminnm_f32_all_inputs() {
    let x: u32 = kani::any();
    let y: u32 = kani::any();

    let op = Float::Binary {
        kind: FloatBinary::MinNum,
        rd: FloatReg::S(2),
        rn: FloatReg::S(0),
        rm: FloatReg::S(1),
    };
    assert_eq!(decode32(0xfe80, 0x1a60), Operation::Float(op));

    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_s(0, x);
    cpu.kani_set_s(1, y);
    cpu.kani_exec_float(op).unwrap();

    let expected = if f32_is_snan(x) {
        x | F32_QUIET_BIT
    } else if f32_is_snan(y) {
        y | F32_QUIET_BIT
    } else if f32_is_qnan(x) && f32_is_qnan(y) {
        x
    } else if f32_is_qnan(x) {
        y
    } else if f32_is_qnan(y) {
        x
    } else if f32_is_zero(x) && f32_is_zero(y) {
        x | y
    } else if f32::from_bits(x) < f32::from_bits(y) {
        x
    } else {
        y
    };
    assert_eq!(cpu.kani_s(2), expected);
}

#[kani::proof]
fn verify_fp_vmaxnm_f32_all_inputs() {
    let x: u32 = kani::any();
    let y: u32 = kani::any();

    let op = Float::Binary {
        kind: FloatBinary::MaxNum,
        rd: FloatReg::S(2),
        rn: FloatReg::S(0),
        rm: FloatReg::S(1),
    };
    assert_eq!(decode32(0xfe80, 0x1a20), Operation::Float(op));

    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_s(0, x);
    cpu.kani_set_s(1, y);
    cpu.kani_exec_float(op).unwrap();

    let expected = if f32_is_snan(x) {
        x | F32_QUIET_BIT
    } else if f32_is_snan(y) {
        y | F32_QUIET_BIT
    } else if f32_is_qnan(x) && f32_is_qnan(y) {
        x
    } else if f32_is_qnan(x) {
        y
    } else if f32_is_qnan(y) {
        x
    } else if f32_is_zero(x) && f32_is_zero(y) {
        x & y
    } else if f32::from_bits(x) > f32::from_bits(y) {
        x
    } else {
        y
    };
    assert_eq!(cpu.kani_s(2), expected);
}

fn run_fp_bin(kind: FloatBinary, s0: u32, s2: u32, s4: u32) -> u32 {
    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_s(0, s0);
    cpu.kani_set_s(2, s2);
    cpu.kani_set_s(4, s4);
    cpu.kani_exec_float(Float::Binary {
        kind,
        rd: FloatReg::S(0),
        rn: FloatReg::S(2),
        rm: FloatReg::S(4),
    })
    .unwrap();
    cpu.kani_s(0)
}

#[kani::proof]
fn verify_fp_vmls_and_vnmul_nan_sign_and_process_nans() {
    let nan_a: u32 = kani::any();
    let nan_b: u32 = kani::any();
    kani::assume(f32_is_nan(nan_a));
    kani::assume(f32_is_nan(nan_b));

    let zero_sign: u32 = if kani::any() { F32_SIGN } else { 0 };
    let fin_1_5 = 1.5_f32.to_bits();
    let fin_2_0 = 2.0_f32.to_bits();

    assert_eq!(
        decode32(0xee01, 0x0a42),
        Operation::Float(Float::Binary {
            kind: FloatBinary::Mls,
            rd: FloatReg::S(0),
            rn: FloatReg::S(2),
            rm: FloatReg::S(4),
        })
    );
    assert_eq!(
        decode32(0xee21, 0x0a42),
        Operation::Float(Float::Binary {
            kind: FloatBinary::Nmul,
            rd: FloatReg::S(0),
            rn: FloatReg::S(2),
            rm: FloatReg::S(4),
        })
    );

    let quiet_a = nan_a | F32_QUIET_BIT;
    let quiet_b = nan_b | F32_QUIET_BIT;

    // Product is NaN (1.5 * nan_b): FPNeg flips the sign bit of the quieted NaN.
    assert_eq!(
        run_fp_bin(FloatBinary::Mls, zero_sign, fin_1_5, nan_b),
        spec_fp_neg(quiet_b)
    );
    assert_eq!(
        run_fp_bin(FloatBinary::Nmul, zero_sign, fin_1_5, nan_b),
        spec_fp_neg(quiet_b)
    );

    // Accumulator is NaN (nan_a); product is numeric: VMLS preserves nan_a sign.
    assert_eq!(
        run_fp_bin(FloatBinary::Mls, nan_a, fin_1_5, fin_2_0),
        quiet_a
    );

    // Both accumulator and product are NaNs: VMLS uses FPProcessNaNs(nan_a, FPNeg(quiet_b)).
    assert_eq!(
        run_fp_bin(FloatBinary::Mls, nan_a, fin_1_5, nan_b),
        spec_fp_process_nans(nan_a, spec_fp_neg(quiet_b)).unwrap()
    );

    // Both multiply operands are NaNs: VNMUL applies FPProcessNaNs(nan_a, nan_b) then FPNeg.
    assert_eq!(
        run_fp_bin(FloatBinary::Nmul, 0, nan_a, nan_b),
        spec_fp_neg(spec_fp_process_nans(nan_a, nan_b).unwrap())
    );

    // Invalid op 0.0 * +/-Inf produces ARM FPDefaultNaN (+qNaN = 0x7fc0_0000),
    // so VNMUL flips bit 31 to -qNaN (0xffc0_0000).
    let inf_sign: u32 = if kani::any() { F32_SIGN } else { 0 };
    assert_eq!(
        run_fp_bin(FloatBinary::Nmul, 0, zero_sign, inf_sign | F32_EXP_MASK),
        F32_SIGN | F32_EXP_MASK | F32_QUIET_BIT
    );
}

#[kani::proof]
fn verify_fp_vnmla_and_vnmls_nan_sign_and_process_nans() {
    let nan_a: u32 = kani::any();
    let nan_b: u32 = kani::any();
    kani::assume(f32_is_nan(nan_a));
    kani::assume(f32_is_nan(nan_b));

    let zero_sign: u32 = if kani::any() { F32_SIGN } else { 0 };
    let fin_1_5 = 1.5_f32.to_bits();
    let fin_2_0 = 2.0_f32.to_bits();

    assert_eq!(
        decode32(0xee11, 0x0a02),
        Operation::Float(Float::Binary {
            kind: FloatBinary::Nmls,
            rd: FloatReg::S(0),
            rn: FloatReg::S(2),
            rm: FloatReg::S(4),
        })
    );
    assert_eq!(
        decode32(0xee11, 0x0a42),
        Operation::Float(Float::Binary {
            kind: FloatBinary::Nmla,
            rd: FloatReg::S(0),
            rn: FloatReg::S(2),
            rm: FloatReg::S(4),
        })
    );

    let quiet_a = nan_a | F32_QUIET_BIT;
    let quiet_b = nan_b | F32_QUIET_BIT;

    // Product is NaN: VNMLA negates product, VNMLS does not.
    assert_eq!(
        run_fp_bin(FloatBinary::Nmla, zero_sign, fin_1_5, nan_b),
        spec_fp_neg(quiet_b)
    );
    assert_eq!(
        run_fp_bin(FloatBinary::Nmls, zero_sign, fin_1_5, nan_b),
        quiet_b
    );

    // Accumulator is NaN: both VNMLA and VNMLS negate accumulator via FPNeg.
    assert_eq!(
        run_fp_bin(FloatBinary::Nmla, nan_a, fin_1_5, fin_2_0),
        spec_fp_neg(quiet_a)
    );
    assert_eq!(
        run_fp_bin(FloatBinary::Nmls, nan_a, fin_1_5, fin_2_0),
        spec_fp_neg(quiet_a)
    );

    // Both accumulator and product are NaNs:
    assert_eq!(
        run_fp_bin(FloatBinary::Nmla, nan_a, fin_1_5, nan_b),
        spec_fp_process_nans(spec_fp_neg(nan_a), spec_fp_neg(quiet_b)).unwrap()
    );
    assert_eq!(
        run_fp_bin(FloatBinary::Nmls, nan_a, fin_1_5, nan_b),
        spec_fp_process_nans(spec_fp_neg(nan_a), quiet_b).unwrap()
    );
}

#[kani::proof]
fn verify_fp_vsel_f32_and_f64_apsr_conditions() {
    let flags = any_flags();
    let cc: u8 = kani::any();
    kani::assume(cc < 4);

    let s_rn: u32 = kani::any();
    let s_rm: u32 = kani::any();
    let d_rn: u64 = kani::any();
    let d_rm: u64 = kani::any();

    let cond = match cc {
        0 => Condition::Eq,
        1 => Condition::Vs,
        2 => Condition::Ge,
        _ => Condition::Gt,
    };
    let op32 = Float::Select {
        condition: cond,
        rd: FloatReg::S(0),
        rn: FloatReg::S(2),
        rm: FloatReg::S(4),
    };
    let op64 = Float::Select {
        condition: cond,
        rd: FloatReg::D(0),
        rn: FloatReg::D(1),
        rm: FloatReg::D(2),
    };

    let take_first = match cc {
        0 => flags.z,
        1 => flags.v,
        2 => flags.n == flags.v,
        _ => !flags.z && (flags.n == flags.v),
    };

    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_flags(flags);
    cpu.kani_set_s(2, s_rn);
    cpu.kani_set_s(4, s_rm);
    cpu.kani_exec_float(op32).unwrap();
    assert_eq!(cpu.kani_s(0), if take_first { s_rn } else { s_rm });
    assert_eq!(cpu.flags(), flags);

    cpu.kani_set_d(1, d_rn);
    cpu.kani_set_d(2, d_rm);
    cpu.kani_exec_float(op64).unwrap();
    assert_eq!(cpu.kani_d(0), if take_first { d_rn } else { d_rm });
    assert_eq!(cpu.flags(), flags);
}

#[kani::proof]
fn verify_fp_vrint_directed_f32() {
    let bits: u32 = kani::any();
    let mode_idx: u8 = kani::any();
    kani::assume(mode_idx < 4);

    let mode = match mode_idx {
        0 => FloatRound::Away,          // VRINTA
        1 => FloatRound::Nearest,       // VRINTN
        2 => FloatRound::PlusInfinity,  // VRINTP
        _ => FloatRound::MinusInfinity, // VRINTM
    };
    let op = Float::Round {
        rd: FloatReg::S(0),
        rm: FloatReg::S(4),
        mode,
    };

    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_s(4, bits);
    cpu.kani_exec_float(op).unwrap();

    assert_eq!(cpu.kani_s(0), spec_f32_round_int(bits, mode));
}

#[kani::proof]
fn verify_fp_vcvt_directed_f32_to_s32_and_u32() {
    let bits: u32 = kani::any();
    let mode_idx: u8 = kani::any();
    let signed: bool = kani::any();
    kani::assume(mode_idx < 4);

    let mode = match mode_idx {
        0 => FloatRound::Away,          // VCVTA
        1 => FloatRound::Nearest,       // VCVTN
        2 => FloatRound::PlusInfinity,  // VCVTP
        _ => FloatRound::MinusInfinity, // VCVTM
    };
    let op = Float::DirectedToInt {
        sd: 0,
        rm: FloatReg::S(4),
        signed,
        mode,
    };

    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_s(4, bits);
    cpu.kani_exec_float(op).unwrap();

    assert_eq!(cpu.kani_s(0), spec_f32_to_int(bits, signed, mode));
}
