//! Formal equivalence proofs for ARMv7E-M parallel SIMD arithmetic, `APSR.GE[3:0]`,
//! `SEL`, and `USAD8`/`USADA8`.
//!
//! Reference: Arm DDI 0403E.e §§A7.7.100–101, A7.7.118–132, A7.7.154–155,
//! A7.7.192–214.

use crate::{any_flags, decode32};
use keel_disasm::thumb::Operation;
use keel_thumb_interp::Cpu;

fn run_parallel(hw1: u16, hw2: u16, rn: u32, rm: u32, q_in: bool, ge_in: u8) -> (u32, bool, u8) {
    let flags = any_flags();
    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_reg(0, rn);
    cpu.kani_set_reg(1, rm);
    cpu.kani_set_apsr(flags, q_in, ge_in);
    let Operation::Alu(op) = decode32(hw1, hw2) else {
        panic!("expected Alu");
    };
    cpu.kani_exec_alu(op, false).unwrap();
    assert_eq!(cpu.flags(), flags);
    assert_eq!(cpu.kani_q(), q_in);
    (cpu.registers()[2], cpu.kani_q(), cpu.kani_ge())
}

#[kani::proof]
fn verify_sadd8_lanes_and_ge() {
    let rn: u32 = kani::any();
    let rm: u32 = kani::any();
    let q_in: bool = kani::any();
    let ge_in: u8 = kani::any::<u8>() & 0x0f;

    // SADD8 r2, r0, r1: 0xfa80, 0xf201
    let (got, _, got_ge) = run_parallel(0xfa80, 0xf201, rn, rm, q_in, ge_in);
    let mut exp = 0_u32;
    let mut exp_ge = 0_u8;
    for i in 0..4 {
        let a = i32::from(((rn >> (8 * i)) as u8) as i8);
        let b = i32::from(((rm >> (8 * i)) as u8) as i8);
        let sum = a + b;
        exp |= ((sum as u8) as u32) << (8 * i);
        if sum >= 0 {
            exp_ge |= 1 << i;
        }
    }
    assert_eq!(got, exp);
    assert_eq!(got_ge, exp_ge);
}

#[kani::proof]
fn verify_uadd8_lanes_and_ge() {
    let rn: u32 = kani::any();
    let rm: u32 = kani::any();
    let q_in: bool = kani::any();
    let ge_in: u8 = kani::any::<u8>() & 0x0f;

    // UADD8 r2, r0, r1: 0xfa80, 0xf241
    let (got, _, got_ge) = run_parallel(0xfa80, 0xf241, rn, rm, q_in, ge_in);
    let mut exp = 0_u32;
    let mut exp_ge = 0_u8;
    for i in 0..4 {
        let a = u32::from((rn >> (8 * i)) as u8);
        let b = u32::from((rm >> (8 * i)) as u8);
        let sum = a + b;
        exp |= (sum & 0xff) << (8 * i);
        if sum >= 0x100 {
            exp_ge |= 1 << i;
        }
    }
    assert_eq!(got, exp);
    assert_eq!(got_ge, exp_ge);
}

#[kani::proof]
fn verify_ssub8_lanes_and_ge() {
    let rn: u32 = kani::any();
    let rm: u32 = kani::any();
    let q_in: bool = kani::any();
    let ge_in: u8 = kani::any::<u8>() & 0x0f;

    // SSUB8 r2, r0, r1: 0xfac0, 0xf201
    let (got, _, got_ge) = run_parallel(0xfac0, 0xf201, rn, rm, q_in, ge_in);
    let mut exp = 0_u32;
    let mut exp_ge = 0_u8;
    for i in 0..4 {
        let a = i32::from(((rn >> (8 * i)) as u8) as i8);
        let b = i32::from(((rm >> (8 * i)) as u8) as i8);
        let diff = a - b;
        exp |= ((diff as u8) as u32) << (8 * i);
        if diff >= 0 {
            exp_ge |= 1 << i;
        }
    }
    assert_eq!(got, exp);
    assert_eq!(got_ge, exp_ge);
}

#[kani::proof]
fn verify_usub8_lanes_and_ge() {
    let rn: u32 = kani::any();
    let rm: u32 = kani::any();
    let q_in: bool = kani::any();
    let ge_in: u8 = kani::any::<u8>() & 0x0f;

    // USUB8 r2, r0, r1: 0xfac0, 0xf241
    let (got, _, got_ge) = run_parallel(0xfac0, 0xf241, rn, rm, q_in, ge_in);
    let mut exp = 0_u32;
    let mut exp_ge = 0_u8;
    for i in 0..4 {
        let a = i32::from((rn >> (8 * i)) as u8);
        let b = i32::from((rm >> (8 * i)) as u8);
        let diff = a - b;
        exp |= ((diff as u8) as u32) << (8 * i);
        if diff >= 0 {
            exp_ge |= 1 << i;
        }
    }
    assert_eq!(got, exp);
    assert_eq!(got_ge, exp_ge);
}

#[kani::proof]
fn verify_qadd8_and_uqadd8_saturation_and_flags() {
    let rn: u32 = kani::any();
    let rm: u32 = kani::any();
    let q_in: bool = kani::any();
    let ge_in: u8 = kani::any::<u8>() & 0x0f;

    // QADD8 r2, r0, r1: 0xfa80, 0xf211 (preserves APSR.Q and APSR.GE)
    let (got_q, _, ge_q) = run_parallel(0xfa80, 0xf211, rn, rm, q_in, ge_in);
    let mut exp_q = 0_u32;
    for i in 0..4 {
        let a = i32::from(((rn >> (8 * i)) as u8) as i8);
        let b = i32::from(((rm >> (8 * i)) as u8) as i8);
        let sat = (a + b).clamp(-128, 127) as i8 as u8;
        exp_q |= u32::from(sat) << (8 * i);
    }
    assert_eq!(got_q, exp_q);
    assert_eq!(ge_q, ge_in);

    // UQADD8 r2, r0, r1: 0xfa80, 0xf251 (preserves APSR.Q and APSR.GE)
    let (got_uq, _, ge_uq) = run_parallel(0xfa80, 0xf251, rn, rm, q_in, ge_in);
    let mut exp_uq = 0_u32;
    for i in 0..4 {
        let a = u32::from((rn >> (8 * i)) as u8);
        let b = u32::from((rm >> (8 * i)) as u8);
        let sat = (a + b).min(255) as u8;
        exp_uq |= u32::from(sat) << (8 * i);
    }
    assert_eq!(got_uq, exp_uq);
    assert_eq!(ge_uq, ge_in);
}

#[kani::proof]
fn verify_shadd8_and_uhadd8_halving_and_flags() {
    let rn: u32 = kani::any();
    let rm: u32 = kani::any();
    let q_in: bool = kani::any();
    let ge_in: u8 = kani::any::<u8>() & 0x0f;

    // SHADD8 r2, r0, r1: 0xfa80, 0xf221 (diff/sum<8:1>, preserves APSR.Q and APSR.GE)
    let (got_sh, _, ge_sh) = run_parallel(0xfa80, 0xf221, rn, rm, q_in, ge_in);
    let mut exp_sh = 0_u32;
    for i in 0..4 {
        let a = i32::from(((rn >> (8 * i)) as u8) as i8);
        let b = i32::from(((rm >> (8 * i)) as u8) as i8);
        let halved = ((a + b) >> 1) as u8;
        exp_sh |= u32::from(halved) << (8 * i);
    }
    assert_eq!(got_sh, exp_sh);
    assert_eq!(ge_sh, ge_in);

    // UHADD8 r2, r0, r1: 0xfa80, 0xf261 (sum<8:1>, preserves APSR.Q and APSR.GE)
    let (got_uh, _, ge_uh) = run_parallel(0xfa80, 0xf261, rn, rm, q_in, ge_in);
    let mut exp_uh = 0_u32;
    for i in 0..4 {
        let a = u32::from((rn >> (8 * i)) as u8);
        let b = u32::from((rm >> (8 * i)) as u8);
        let halved = ((a + b) >> 1) as u8;
        exp_uh |= u32::from(halved) << (8 * i);
    }
    assert_eq!(got_uh, exp_uh);
    assert_eq!(ge_uh, ge_in);
}

#[kani::proof]
fn verify_sadd16_and_uadd16_lanes_and_ge() {
    let rn: u32 = kani::any();
    let rm: u32 = kani::any();
    let q_in: bool = kani::any();
    let ge_in: u8 = kani::any::<u8>() & 0x0f;

    // SADD16 r2, r0, r1: 0xfa90, 0xf201
    let (got_s, _, ge_s) = run_parallel(0xfa90, 0xf201, rn, rm, q_in, ge_in);
    let s_lo = i32::from((rn as u16) as i16) + i32::from((rm as u16) as i16);
    let s_hi = i32::from(((rn >> 16) as u16) as i16) + i32::from(((rm >> 16) as u16) as i16);
    let exp_s = (u32::from(s_hi as u16) << 16) | u32::from(s_lo as u16);
    let exp_ge_s = (if s_lo >= 0 { 0x3 } else { 0 }) | (if s_hi >= 0 { 0xc } else { 0 });
    assert_eq!(got_s, exp_s);
    assert_eq!(ge_s, exp_ge_s);

    // UADD16 r2, r0, r1: 0xfa90, 0xf241
    let (got_u, _, ge_u) = run_parallel(0xfa90, 0xf241, rn, rm, q_in, ge_in);
    let u_lo = u32::from(rn as u16) + u32::from(rm as u16);
    let u_hi = u32::from((rn >> 16) as u16) + u32::from((rm >> 16) as u16);
    let exp_u = ((u_hi & 0xffff) << 16) | (u_lo & 0xffff);
    let exp_ge_u =
        (if u_lo >= 0x1_0000 { 0x3 } else { 0 }) | (if u_hi >= 0x1_0000 { 0xc } else { 0 });
    assert_eq!(got_u, exp_u);
    assert_eq!(ge_u, exp_ge_u);
}

#[kani::proof]
fn verify_ssub16_and_usub16_lanes_and_ge() {
    let rn: u32 = kani::any();
    let rm: u32 = kani::any();
    let q_in: bool = kani::any();
    let ge_in: u8 = kani::any::<u8>() & 0x0f;

    // SSUB16 r2, r0, r1: 0xfad0, 0xf201
    let (got_s, _, ge_s) = run_parallel(0xfad0, 0xf201, rn, rm, q_in, ge_in);
    let s_lo = i32::from((rn as u16) as i16) - i32::from((rm as u16) as i16);
    let s_hi = i32::from(((rn >> 16) as u16) as i16) - i32::from(((rm >> 16) as u16) as i16);
    let exp_s = (u32::from(s_hi as u16) << 16) | u32::from(s_lo as u16);
    let exp_ge_s = (if s_lo >= 0 { 0x3 } else { 0 }) | (if s_hi >= 0 { 0xc } else { 0 });
    assert_eq!(got_s, exp_s);
    assert_eq!(ge_s, exp_ge_s);

    // USUB16 r2, r0, r1: 0xfad0, 0xf241
    let (got_u, _, ge_u) = run_parallel(0xfad0, 0xf241, rn, rm, q_in, ge_in);
    let u_lo = i32::from(rn as u16) - i32::from(rm as u16);
    let u_hi = i32::from((rn >> 16) as u16) - i32::from((rm >> 16) as u16);
    let exp_u = (u32::from(u_hi as u16) << 16) | u32::from(u_lo as u16);
    let exp_ge_u = (if u_lo >= 0 { 0x3 } else { 0 }) | (if u_hi >= 0 { 0xc } else { 0 });
    assert_eq!(got_u, exp_u);
    assert_eq!(ge_u, exp_ge_u);
}

#[kani::proof]
fn verify_qadd16_and_uqadd16_saturation_and_flags() {
    let rn: u32 = kani::any();
    let rm: u32 = kani::any();
    let q_in: bool = kani::any();
    let ge_in: u8 = kani::any::<u8>() & 0x0f;

    // QADD16 r2, r0, r1: 0xfa90, 0xf211
    let (got_q, _, ge_q) = run_parallel(0xfa90, 0xf211, rn, rm, q_in, ge_in);
    let q_lo = (i32::from((rn as u16) as i16) + i32::from((rm as u16) as i16)).clamp(-32768, 32767)
        as i16 as u16;
    let q_hi = (i32::from(((rn >> 16) as u16) as i16) + i32::from(((rm >> 16) as u16) as i16))
        .clamp(-32768, 32767) as i16 as u16;
    assert_eq!(got_q, (u32::from(q_hi) << 16) | u32::from(q_lo));
    assert_eq!(ge_q, ge_in);

    // UQADD16 r2, r0, r1: 0xfa90, 0xf251
    let (got_uq, _, ge_uq) = run_parallel(0xfa90, 0xf251, rn, rm, q_in, ge_in);
    let uq_lo = (u32::from(rn as u16) + u32::from(rm as u16)).min(0xffff) as u16;
    let uq_hi = (u32::from((rn >> 16) as u16) + u32::from((rm >> 16) as u16)).min(0xffff) as u16;
    assert_eq!(got_uq, (u32::from(uq_hi) << 16) | u32::from(uq_lo));
    assert_eq!(ge_uq, ge_in);
}

#[kani::proof]
fn verify_sasx_and_ssax_exchange_lanes_and_ge() {
    let rn: u32 = kani::any();
    let rm: u32 = kani::any();
    let q_in: bool = kani::any();
    let ge_in: u8 = kani::any::<u8>() & 0x0f;

    let rn_lo = i32::from((rn as u16) as i16);
    let rn_hi = i32::from(((rn >> 16) as u16) as i16);
    let rm_lo = i32::from((rm as u16) as i16);
    let rm_hi = i32::from(((rm >> 16) as u16) as i16);

    // SASX r2, r0, r1: 0xfaa0, 0xf201
    // DDI 0403E.e §A7.7.120:
    //   diff = SInt(R[n]<15:0>) - SInt(R[m]<31:16>) -> R[d]<15:0>, GE[1:0]
    //   sum  = SInt(R[n]<31:16>) + SInt(R[m]<15:0>) -> R[d]<31:16>, GE[3:2]
    let (got_asx, _, ge_asx) = run_parallel(0xfaa0, 0xf201, rn, rm, q_in, ge_in);
    let diff = rn_lo - rm_hi;
    let sum = rn_hi + rm_lo;
    assert_eq!(
        got_asx,
        (u32::from(sum as u16) << 16) | u32::from(diff as u16)
    );
    let exp_ge_asx = (if diff >= 0 { 0x3 } else { 0 }) | (if sum >= 0 { 0xc } else { 0 });
    assert_eq!(ge_asx, exp_ge_asx);

    // SSAX r2, r0, r1: 0xfae0, 0xf201
    // DDI 0403E.e §A7.7.154:
    //   sum  = SInt(R[n]<15:0>) + SInt(R[m]<31:16>) -> R[d]<15:0>, GE[1:0]
    //   diff = SInt(R[n]<31:16>) - SInt(R[m]<15:0>) -> R[d]<31:16>, GE[3:2]
    let (got_sax, _, ge_sax) = run_parallel(0xfae0, 0xf201, rn, rm, q_in, ge_in);
    let sum_lo = rn_lo + rm_hi;
    let diff_hi = rn_hi - rm_lo;
    assert_eq!(
        got_sax,
        (u32::from(diff_hi as u16) << 16) | u32::from(sum_lo as u16)
    );
    let exp_ge_sax = (if sum_lo >= 0 { 0x3 } else { 0 }) | (if diff_hi >= 0 { 0xc } else { 0 });
    assert_eq!(ge_sax, exp_ge_sax);
}

#[kani::proof]
fn verify_sel_byte_selection_from_apsr_ge() {
    let rn: u32 = kani::any();
    let rm: u32 = kani::any();
    let flags = any_flags();
    let q_in: bool = kani::any();
    let ge_in: u8 = kani::any::<u8>() & 0x0f;

    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_reg(0, rn);
    cpu.kani_set_reg(1, rm);
    cpu.kani_set_apsr(flags, q_in, ge_in);

    // SEL r2, r0, r1: 0xfaa0, 0xf281
    let Operation::Alu(op) = decode32(0xfaa0, 0xf281) else {
        panic!("expected Alu");
    };
    cpu.kani_exec_alu(op, false).unwrap();

    // DDI 0403E.e §A7.7.125: byte i = if APSR.GE<i> == 1 then R[n]<i> else R[m]<i>
    let mut expected = 0_u32;
    for i in 0..4 {
        let byte = if (ge_in >> i) & 1 != 0 {
            (rn >> (8 * i)) & 0xff
        } else {
            (rm >> (8 * i)) & 0xff
        };
        expected |= byte << (8 * i);
    }
    assert_eq!(cpu.registers()[2], expected);
    assert_eq!(cpu.flags(), flags);
    assert_eq!(cpu.kani_q(), q_in);
    assert_eq!(cpu.kani_ge(), ge_in);
}

#[kani::proof]
fn verify_usad8_and_usada8_absolute_differences() {
    let rn: u32 = kani::any();
    let rm: u32 = kani::any();
    let ra: u32 = kani::any();
    let flags = any_flags();
    let q_in: bool = kani::any();
    let ge_in: u8 = kani::any::<u8>() & 0x0f;

    let mut sum_abs = 0_u32;
    for i in 0..4 {
        let x = (rn >> (8 * i)) as u8;
        let y = (rm >> (8 * i)) as u8;
        sum_abs += u32::from(if x >= y { x - y } else { y - x });
    }

    // USAD8 r3, r0, r1: 0xfb70, 0xf301
    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_reg(0, rn);
    cpu.kani_set_reg(1, rm);
    cpu.kani_set_apsr(flags, q_in, ge_in);
    let Operation::Alu(op) = decode32(0xfb70, 0xf301) else {
        panic!("expected Alu");
    };
    cpu.kani_exec_alu(op, false).unwrap();
    assert_eq!(cpu.registers()[3], sum_abs);
    assert_eq!(cpu.flags(), flags);
    assert_eq!(cpu.kani_q(), q_in);
    assert_eq!(cpu.kani_ge(), ge_in);

    // USADA8 r3, r0, r1, r2: 0xfb70, 0x2301
    let mut cpu2 = Cpu::new(1).unwrap();
    cpu2.kani_set_reg(0, rn);
    cpu2.kani_set_reg(1, rm);
    cpu2.kani_set_reg(2, ra);
    cpu2.kani_set_apsr(flags, q_in, ge_in);
    let Operation::Alu(op2) = decode32(0xfb70, 0x2301) else {
        panic!("expected Alu");
    };
    cpu2.kani_exec_alu(op2, false).unwrap();
    assert_eq!(cpu2.registers()[3], ra.wrapping_add(sum_abs));
    assert_eq!(cpu2.flags(), flags);
    assert_eq!(cpu2.kani_q(), q_in);
    assert_eq!(cpu2.kani_ge(), ge_in);
}
