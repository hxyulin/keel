//! Formal equivalence proofs for Arm DDI 0403E.e `Shift_C` carry-out rules
//! (`LSL`, `LSR`, `ASR`, `ROR`, `RRX`) and `IT` block condition evaluation and
//! flag-suppression semantics.
//!
//! Reference: Arm DDI 0403E.e §§A2.2.1 (`Shift_C`), A7.3 (`ConditionPassed`),
//! A7.3.3 (`ITSTATE`), A7.7.38 (`IT`).

use crate::{any_flags, decode16, decode32};
use keel_disasm::thumb::alu::{Alu, Arithmetic, FlagWrite, Operand, Shift};
use keel_disasm::thumb::{Binary, ItState, Operation};
use keel_thumb_interp::{Cpu, Flags};

/// Independent specification of Arm DDI 0403E.e `LSL_C` / `Shift_C(LSL)`.
fn spec_lsl_c(x: u32, amount: u32, carry_in: bool) -> (u32, bool) {
    if amount == 0 {
        (x, carry_in)
    } else if amount < 32 {
        let res = x << amount;
        let carry = ((x >> (32 - amount)) & 1) != 0;
        (res, carry)
    } else if amount == 32 {
        (0, (x & 1) != 0)
    } else {
        (0, false)
    }
}

/// Independent specification of Arm DDI 0403E.e `LSR_C` / `Shift_C(LSR)`.
fn spec_lsr_c(x: u32, amount: u32, carry_in: bool) -> (u32, bool) {
    if amount == 0 {
        (x, carry_in)
    } else if amount < 32 {
        let res = x >> amount;
        let carry = ((x >> (amount - 1)) & 1) != 0;
        (res, carry)
    } else if amount == 32 {
        (0, (x >> 31) != 0)
    } else {
        (0, false)
    }
}

/// Independent specification of Arm DDI 0403E.e `ASR_C` / `Shift_C(ASR)`.
fn spec_asr_c(x: u32, amount: u32, carry_in: bool) -> (u32, bool) {
    if amount == 0 {
        (x, carry_in)
    } else if amount < 32 {
        let res = ((x as i32) >> amount) as u32;
        let carry = ((x >> (amount - 1)) & 1) != 0;
        (res, carry)
    } else {
        let sign = (x >> 31) != 0;
        (if sign { u32::MAX } else { 0 }, sign)
    }
}

/// Independent specification of Arm DDI 0403E.e `ROR_C` / `Shift_C(ROR)`.
fn spec_ror_c(x: u32, amount: u32, carry_in: bool) -> (u32, bool) {
    if amount == 0 {
        (x, carry_in)
    } else {
        let m = amount % 32;
        let res = if m == 0 {
            x
        } else {
            (x >> m) | (x << (32 - m))
        };
        let carry = (res >> 31) != 0;
        (res, carry)
    }
}

/// Independent specification of Arm DDI 0403E.e `RRX_C`.
fn spec_rrx_c(x: u32, carry_in: bool) -> (u32, bool) {
    let res = (u32::from(carry_in) << 31) | (x >> 1);
    let carry = (x & 1) != 0;
    (res, carry)
}

/// Independent specification of Arm DDI 0403E.e §A7.3 `ConditionPassed(cond)`.
fn spec_condition_passed(cond: u8, f: Flags) -> bool {
    let base = match cond >> 1 {
        0 => f.z,
        1 => f.c,
        2 => f.n,
        3 => f.v,
        4 => f.c && !f.z,
        5 => f.n == f.v,
        6 => (f.n == f.v) && !f.z,
        7 => true,
        _ => unreachable!(),
    };
    if (cond & 1) == 1 && cond != 0b1111 {
        !base
    } else {
        base
    }
}

fn assert_shift_flags(got: Flags, init: Flags, res: u32, carry: bool) {
    assert_eq!(got.n, (res as i32) < 0);
    assert_eq!(got.z, res == 0);
    assert_eq!(got.c, carry);
    assert_eq!(got.v, init.v);
}

#[kani::proof]
fn verify_shift_c_lsl_register_and_immediate() {
    let x: u32 = kani::any();
    let shift_reg: u32 = kani::any();
    let init = any_flags();

    let (exp_reg, exp_c_reg) = spec_lsl_c(x, shift_reg & 0xff, init.c);

    // Narrow LSLS r0, r1 (0x4088)
    let op_narrow = Operation::Binary {
        kind: Binary::Lsl,
        rd: 0,
        rm: 1,
    };
    assert_eq!(decode16(0x4088), op_narrow);
    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_reg(0, x);
    cpu.kani_set_reg(1, shift_reg);
    cpu.kani_set_flags(init);
    cpu.kani_step_operation(op_narrow, 2).unwrap();
    assert_eq!(cpu.registers()[0], exp_reg);
    assert_shift_flags(cpu.flags(), init, exp_reg, exp_c_reg);

    // Wide LSLS.W r2, r0, r1 (0xfa10, 0xf201)
    let op_wide = Alu::RegisterShift {
        kind: Shift::Lsl,
        rd: 2,
        rn: 0,
        rm: 1,
        flags: FlagWrite::Set,
    };
    assert_eq!(decode32(0xfa10, 0xf201), Operation::Alu(op_wide));
    let mut cpu2 = Cpu::new(1).unwrap();
    cpu2.kani_set_reg(0, x);
    cpu2.kani_set_reg(1, shift_reg);
    cpu2.kani_set_flags(init);
    cpu2.kani_exec_alu(op_wide, false).unwrap();
    assert_eq!(cpu2.registers()[2], exp_reg);
    assert_shift_flags(cpu2.flags(), init, exp_reg, exp_c_reg);

    // Wide LSLS.W r2, r0, #imm (imm in 0..32)
    let imm: u8 = kani::any();
    kani::assume(imm < 32);
    let op_imm = Alu::Data {
        kind: Arithmetic::Orr,
        rd: Some(2),
        rn: None,
        rhs: Operand::Register {
            rm: 0,
            shift: Shift::Lsl,
            amount: imm,
        },
        flags: FlagWrite::Set,
    };
    let mut cpu3 = Cpu::new(1).unwrap();
    cpu3.kani_set_reg(0, x);
    cpu3.kani_set_flags(init);
    cpu3.kani_exec_alu(op_imm, false).unwrap();
    let (exp_imm, exp_c_imm) = spec_lsl_c(x, u32::from(imm), init.c);
    assert_eq!(cpu3.registers()[2], exp_imm);
    assert_shift_flags(cpu3.flags(), init, exp_imm, exp_c_imm);
}

#[kani::proof]
fn verify_shift_c_lsr_register_and_immediate() {
    let x: u32 = kani::any();
    let shift_reg: u32 = kani::any();
    let init = any_flags();

    let (exp_reg, exp_c_reg) = spec_lsr_c(x, shift_reg & 0xff, init.c);

    // Narrow LSRS r0, r1 (0x40c8)
    let op_narrow = Operation::Binary {
        kind: Binary::Lsr,
        rd: 0,
        rm: 1,
    };
    assert_eq!(decode16(0x40c8), op_narrow);
    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_reg(0, x);
    cpu.kani_set_reg(1, shift_reg);
    cpu.kani_set_flags(init);
    cpu.kani_step_operation(op_narrow, 2).unwrap();
    assert_eq!(cpu.registers()[0], exp_reg);
    assert_shift_flags(cpu.flags(), init, exp_reg, exp_c_reg);

    // Wide LSRS.W r2, r0, r1 (0xfa30, 0xf201)
    let op_wide = Alu::RegisterShift {
        kind: Shift::Lsr,
        rd: 2,
        rn: 0,
        rm: 1,
        flags: FlagWrite::Set,
    };
    assert_eq!(decode32(0xfa30, 0xf201), Operation::Alu(op_wide));
    let mut cpu2 = Cpu::new(1).unwrap();
    cpu2.kani_set_reg(0, x);
    cpu2.kani_set_reg(1, shift_reg);
    cpu2.kani_set_flags(init);
    cpu2.kani_exec_alu(op_wide, false).unwrap();
    assert_eq!(cpu2.registers()[2], exp_reg);
    assert_shift_flags(cpu2.flags(), init, exp_reg, exp_c_reg);

    // Wide LSRS.W r2, r0, #imm5 (imm5 == 0 decodes as LSR #32)
    let imm5: u8 = kani::any();
    kani::assume(imm5 < 32);
    let shift_n = if imm5 == 0 { 32 } else { imm5 };
    let op_imm = Alu::Data {
        kind: Arithmetic::Orr,
        rd: Some(2),
        rn: None,
        rhs: Operand::Register {
            rm: 0,
            shift: Shift::Lsr,
            amount: shift_n,
        },
        flags: FlagWrite::Set,
    };
    let mut cpu3 = Cpu::new(1).unwrap();
    cpu3.kani_set_reg(0, x);
    cpu3.kani_set_flags(init);
    cpu3.kani_exec_alu(op_imm, false).unwrap();
    let (exp_imm, exp_c_imm) = spec_lsr_c(x, u32::from(shift_n), init.c);
    assert_eq!(cpu3.registers()[2], exp_imm);
    assert_shift_flags(cpu3.flags(), init, exp_imm, exp_c_imm);
}

#[kani::proof]
fn verify_shift_c_asr_register_and_immediate() {
    let x: u32 = kani::any();
    let shift_reg: u32 = kani::any();
    let init = any_flags();

    let (exp_reg, exp_c_reg) = spec_asr_c(x, shift_reg & 0xff, init.c);

    // Narrow ASRS r0, r1 (0x4108)
    let op_narrow = Operation::Binary {
        kind: Binary::Asr,
        rd: 0,
        rm: 1,
    };
    assert_eq!(decode16(0x4108), op_narrow);
    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_reg(0, x);
    cpu.kani_set_reg(1, shift_reg);
    cpu.kani_set_flags(init);
    cpu.kani_step_operation(op_narrow, 2).unwrap();
    assert_eq!(cpu.registers()[0], exp_reg);
    assert_shift_flags(cpu.flags(), init, exp_reg, exp_c_reg);

    // Wide ASRS.W r2, r0, r1 (0xfa50, 0xf201)
    let op_wide = Alu::RegisterShift {
        kind: Shift::Asr,
        rd: 2,
        rn: 0,
        rm: 1,
        flags: FlagWrite::Set,
    };
    assert_eq!(decode32(0xfa50, 0xf201), Operation::Alu(op_wide));
    let mut cpu2 = Cpu::new(1).unwrap();
    cpu2.kani_set_reg(0, x);
    cpu2.kani_set_reg(1, shift_reg);
    cpu2.kani_set_flags(init);
    cpu2.kani_exec_alu(op_wide, false).unwrap();
    assert_eq!(cpu2.registers()[2], exp_reg);
    assert_shift_flags(cpu2.flags(), init, exp_reg, exp_c_reg);

    // Wide ASRS.W r2, r0, #imm5 (imm5 == 0 decodes as ASR #32)
    let imm5: u8 = kani::any();
    kani::assume(imm5 < 32);
    let shift_n = if imm5 == 0 { 32 } else { imm5 };
    let op_imm = Alu::Data {
        kind: Arithmetic::Orr,
        rd: Some(2),
        rn: None,
        rhs: Operand::Register {
            rm: 0,
            shift: Shift::Asr,
            amount: shift_n,
        },
        flags: FlagWrite::Set,
    };
    let mut cpu3 = Cpu::new(1).unwrap();
    cpu3.kani_set_reg(0, x);
    cpu3.kani_set_flags(init);
    cpu3.kani_exec_alu(op_imm, false).unwrap();
    let (exp_imm, exp_c_imm) = spec_asr_c(x, u32::from(shift_n), init.c);
    assert_eq!(cpu3.registers()[2], exp_imm);
    assert_shift_flags(cpu3.flags(), init, exp_imm, exp_c_imm);
}

#[kani::proof]
fn verify_shift_c_ror_register_and_immediate() {
    let x: u32 = kani::any();
    let shift_reg: u32 = kani::any();
    let init = any_flags();

    let (exp_reg, exp_c_reg) = spec_ror_c(x, shift_reg & 0xff, init.c);

    // Narrow RORS r0, r1 (0x41c8)
    let op_narrow = Alu::RegisterShift {
        kind: Shift::Ror,
        rd: 0,
        rn: 0,
        rm: 1,
        flags: FlagWrite::Narrow,
    };
    assert_eq!(decode16(0x41c8), Operation::Alu(op_narrow));
    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_reg(0, x);
    cpu.kani_set_reg(1, shift_reg);
    cpu.kani_set_flags(init);
    cpu.kani_exec_alu(op_narrow, false).unwrap();
    assert_eq!(cpu.registers()[0], exp_reg);
    assert_shift_flags(cpu.flags(), init, exp_reg, exp_c_reg);

    // Wide RORS.W r2, r0, r1 (0xfa70, 0xf201)
    let op_wide = Alu::RegisterShift {
        kind: Shift::Ror,
        rd: 2,
        rn: 0,
        rm: 1,
        flags: FlagWrite::Set,
    };
    assert_eq!(decode32(0xfa70, 0xf201), Operation::Alu(op_wide));
    let mut cpu2 = Cpu::new(1).unwrap();
    cpu2.kani_set_reg(0, x);
    cpu2.kani_set_reg(1, shift_reg);
    cpu2.kani_set_flags(init);
    cpu2.kani_exec_alu(op_wide, false).unwrap();
    assert_eq!(cpu2.registers()[2], exp_reg);
    assert_shift_flags(cpu2.flags(), init, exp_reg, exp_c_reg);

    // Wide RORS.W r2, r0, #imm5 (imm5 in 1..32; imm5 == 0 is RRX)
    let imm5: u8 = kani::any();
    kani::assume((1..32).contains(&imm5));
    let op_imm = Alu::Data {
        kind: Arithmetic::Orr,
        rd: Some(2),
        rn: None,
        rhs: Operand::Register {
            rm: 0,
            shift: Shift::Ror,
            amount: imm5,
        },
        flags: FlagWrite::Set,
    };
    let mut cpu3 = Cpu::new(1).unwrap();
    cpu3.kani_set_reg(0, x);
    cpu3.kani_set_flags(init);
    cpu3.kani_exec_alu(op_imm, false).unwrap();
    let (exp_imm, exp_c_imm) = spec_ror_c(x, u32::from(imm5), init.c);
    assert_eq!(cpu3.registers()[2], exp_imm);
    assert_shift_flags(cpu3.flags(), init, exp_imm, exp_c_imm);
}

#[kani::proof]
fn verify_shift_c_rrx() {
    let x: u32 = kani::any();
    let init = any_flags();
    let (exp, exp_c) = spec_rrx_c(x, init.c);

    // RRXS r2, r0: 0xea5f, 0x0230 (type=11, imm5=0, S=1)
    let op_s = Alu::Data {
        kind: Arithmetic::Orr,
        rd: Some(2),
        rn: None,
        rhs: Operand::Register {
            rm: 0,
            shift: Shift::Rrx,
            amount: 0,
        },
        flags: FlagWrite::Set,
    };
    assert_eq!(decode32(0xea5f, 0x0230), Operation::Alu(op_s));
    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_reg(0, x);
    cpu.kani_set_flags(init);
    cpu.kani_exec_alu(op_s, false).unwrap();
    assert_eq!(cpu.registers()[2], exp);
    assert_shift_flags(cpu.flags(), init, exp, exp_c);

    // RRX r2, r0: 0xea4f, 0x0230 (S=0 preserves all flags)
    let op_ns = Alu::Data {
        kind: Arithmetic::Orr,
        rd: Some(2),
        rn: None,
        rhs: Operand::Register {
            rm: 0,
            shift: Shift::Rrx,
            amount: 0,
        },
        flags: FlagWrite::Keep,
    };
    assert_eq!(decode32(0xea4f, 0x0230), Operation::Alu(op_ns));
    let mut cpu2 = Cpu::new(1).unwrap();
    cpu2.kani_set_reg(0, x);
    cpu2.kani_set_flags(init);
    cpu2.kani_exec_alu(op_ns, false).unwrap();
    assert_eq!(cpu2.registers()[2], exp);
    assert_eq!(cpu2.flags(), init);
}

#[kani::proof]
fn verify_it_condition_evaluation_and_slot_advancement() {
    let firstcond: u8 = kani::any();
    let mask: u8 = kani::any();
    kani::assume(firstcond <= 14);
    kani::assume((1..=15).contains(&mask));
    // DDI 0403E.e §A7.7.38: when firstcond == 0b1110 (AL), only 'T' slots are legal.
    if firstcond == 14 {
        kani::assume(mask.is_power_of_two());
    }

    let flags = any_flags();
    let it_byte = (firstcond << 4) | mask;
    let it_state = ItState::from_bits(it_byte).unwrap();

    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_flags(flags);
    cpu.kani_step_operation(Operation::It(it_state), 2).unwrap();

    // Independent Arm DDI 0403E.e §A7.3.3 ITSTATE advancement.
    let mut spec_it = it_byte;
    let ops = [
        Operation::Movs { rd: 0, imm: 1 },
        Operation::Movs { rd: 1, imm: 2 },
        Operation::Movs { rd: 2, imm: 3 },
        Operation::Movs { rd: 3, imm: 4 },
    ];
    for (slot, op) in ops.into_iter().enumerate() {
        let active = spec_it != 0;
        let should_exec = if active {
            spec_condition_passed(spec_it >> 4, flags)
        } else {
            true
        };
        if active {
            spec_it = if (spec_it & 0x07) == 0 {
                0
            } else {
                (spec_it & 0xe0) | ((spec_it << 1) & 0x1f)
            };
        }

        cpu.kani_step_operation(op, 2).unwrap();

        let expected_reg = if should_exec { (slot + 1) as u32 } else { 0 };
        assert_eq!(cpu.registers()[slot], expected_reg);
        assert_eq!(cpu.kani_it().bits(), spec_it);
        if active {
            assert_eq!(cpu.flags(), flags);
        }
    }
    assert_eq!(cpu.kani_it(), ItState::default());
}

#[kani::proof]
fn verify_it_flag_suppression_for_narrow_ops_and_cmp_updates() {
    let r0: u32 = kani::any();
    let r1: u32 = kani::any();
    let flags = any_flags();
    let firstcond: u8 = kani::any();
    kani::assume(firstcond <= 13);

    // Encode ITTTT <firstcond>: 4 'T' slots => mask = (firstcond[0] replicated 3 times) : 1
    let bit0 = firstcond & 1;
    let mask = (bit0 << 3) | (bit0 << 2) | (bit0 << 1) | 1;
    let it_byte = (firstcond << 4) | mask;
    let it_state = ItState::from_bits(it_byte).unwrap();

    let add_op = Operation::AddReg {
        rd: 2,
        rn: 0,
        rm: 1,
    };
    let lsl_op = Operation::Alu(Alu::Data {
        kind: Arithmetic::Orr,
        rd: Some(3),
        rn: None,
        rhs: Operand::Register {
            rm: 0,
            shift: Shift::Lsl,
            amount: 1,
        },
        flags: FlagWrite::Narrow,
    });
    let cmp_op = Operation::CmpReg { rn: 0, rm: 1 };
    let mov_op = Operation::Movs { rd: 5, imm: 0x5a };
    assert_eq!(decode16(0x1842), add_op);
    assert_eq!(decode16(0x0043), lsl_op);
    assert_eq!(decode16(0x4288), cmp_op);
    assert_eq!(decode16(0x255a), mov_op);

    let mut cpu = Cpu::new(1).unwrap();
    cpu.kani_set_reg(0, r0);
    cpu.kani_set_reg(1, r1);
    cpu.kani_set_flags(flags);

    let pass0 = spec_condition_passed(firstcond, flags);

    cpu.kani_step_operation(Operation::It(it_state), 2).unwrap();

    // Slot 1: narrow ADDS r2, r0, r1 — executes iff pass0, MUST NOT modify APSR.NZCV.
    cpu.kani_step_operation(add_op, 2).unwrap();
    assert_eq!(cpu.flags(), flags);
    assert_eq!(
        cpu.registers()[2],
        if pass0 { r0.wrapping_add(r1) } else { 0 }
    );

    // Slot 2: narrow LSLS r3, r0, #1 — Alu::Data(FlagWrite::Narrow), MUST NOT modify APSR.NZCV.
    cpu.kani_step_operation(lsl_op, 2).unwrap();
    assert_eq!(cpu.flags(), flags);
    assert_eq!(cpu.registers()[3], if pass0 { r0 << 1 } else { 0 });

    // Slot 3: narrow CMP r0, r1 — MUST update APSR.NZCV iff pass0.
    cpu.kani_step_operation(cmp_op, 2).unwrap();
    let expected_flags_after_cmp = if pass0 {
        let (diff, borrow) = r0.overflowing_sub(r1);
        Flags {
            n: (diff as i32) < 0,
            z: diff == 0,
            c: !borrow,
            v: (r0 as i32).overflowing_sub(r1 as i32).1,
        }
    } else {
        flags
    };
    assert_eq!(cpu.flags(), expected_flags_after_cmp);

    // Slot 4: narrow MOVS r5, #0x5a — predicate evaluates against updated flags,
    // and still suppresses implicit flag updates inside IT.
    let pass3 = spec_condition_passed(firstcond, expected_flags_after_cmp);
    cpu.kani_step_operation(mov_op, 2).unwrap();
    assert_eq!(cpu.registers()[5], if pass3 { 0x5a } else { 0 });
    assert_eq!(cpu.flags(), expected_flags_after_cmp);
    assert_eq!(cpu.kani_it(), ItState::default());
}
