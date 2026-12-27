use super::{
    Alu, Binary, Condition, ItState, Offset, Operation, Transfer,
    alu::{Arithmetic, FlagWrite, Operand, Shift, Unary},
    general_index, hint, reg, target,
};

pub(super) fn operation(op: u16, pc: u32) -> Option<Operation> {
    let imm = op as u8;
    let rd = ((op >> 8) & 7) as u8;
    Some(match op {
        0x0000..=0x17ff => {
            let shift = [Shift::Lsl, Shift::Lsr, Shift::Asr][usize::from(op >> 11)];
            let amount = ((op >> 6) & 31) as u8;
            let amount = if amount == 0 && shift != Shift::Lsl {
                32
            } else {
                amount
            };
            Operation::Alu(Alu::Data {
                kind: Arithmetic::Orr,
                rd: Some((op & 7) as u8),
                rn: None,
                rhs: Operand::Register {
                    rm: ((op >> 3) & 7) as u8,
                    shift,
                    amount,
                },
                flags: FlagWrite::Narrow,
            })
        }
        0x1c00..=0x1fff => Operation::Alu(Alu::Data {
            kind: if op & 0x200 == 0 {
                Arithmetic::Add
            } else {
                Arithmetic::Sub
            },
            rd: Some((op & 7) as u8),
            rn: Some(((op >> 3) & 7) as u8),
            rhs: Operand::Immediate {
                value: u32::from((op >> 6) & 7),
                carry: None,
            },
            flags: FlagWrite::Narrow,
        }),
        0x1800..=0x1bff => {
            let rd = (op & 7) as u8;
            let rn = ((op >> 3) & 7) as u8;
            let rm = ((op >> 6) & 7) as u8;
            if op & 0x200 == 0 {
                Operation::AddReg { rd, rn, rm }
            } else {
                Operation::SubReg { rd, rn, rm }
            }
        }
        0x2000..=0x27ff => Operation::Movs { rd, imm },
        0x2800..=0x2fff => Operation::Cmp { rn: rd, imm },
        0x3000..=0x37ff => Operation::Adds { rd, imm },
        0x3800..=0x3fff => Operation::Subs { rd, imm },
        0x4000..=0x43ff => {
            let rd = (op & 7) as u8;
            let rm = ((op >> 3) & 7) as u8;
            let kind = match (op >> 6) & 15 {
                0 => Binary::And,
                1 => Binary::Eor,
                2 => Binary::Lsl,
                3 => Binary::Lsr,
                4 => Binary::Asr,
                10 => return Some(Operation::CmpReg { rn: rd, rm }),
                12 => Binary::Orr,
                13 => Binary::Mul,
                other => return Some(Operation::Alu(remaining_binary(other, rd, rm))),
            };
            Operation::Binary { kind, rd, rm }
        }
        0x4400..=0x46ff => {
            let (d, m) = high_register_fields(op);
            if op & 0x300 == 0x200 && d == 15 {
                return Some(Operation::Mov {
                    rd: 15,
                    rm: general_index(m)?,
                });
            }
            if d == 15 || m == 15 {
                return None;
            }
            let (rd, rm) = (d as u8, m as u8);
            if op & 0x300 == 0x100 {
                return (d.max(m) >= 8).then_some(Operation::CmpReg { rn: rd, rm });
            }
            if d == 13 || m == 13 {
                return if op & 0x200 == 0 {
                    Some(Operation::Alu(Alu::StackAdd { rd, rm }))
                } else if d != m {
                    Some(Operation::Alu(Alu::StackMove { rd, rm }))
                } else {
                    None
                };
            }
            if op & 0x200 == 0 {
                Operation::Add { rd, rm }
            } else {
                Operation::Mov { rd, rm }
            }
        }
        0x4700..=0x477f if op & 7 == 0 => Operation::Bx {
            rm: general_index((op >> 3) & 15)?,
        },
        0x4800..=0x4fff => Operation::Transfer {
            kind: Transfer::Ldr,
            rt: rd,
            rn: 15,
            offset: Offset::Immediate(u16::from(imm) * 4),
        },
        0x5000..=0x8fff => {
            let (kind, offset) = if op < 0x6000 {
                let kind = [
                    Transfer::Str,
                    Transfer::Strh,
                    Transfer::Strb,
                    Transfer::Ldrsb,
                    Transfer::Ldr,
                    Transfer::Ldrh,
                    Transfer::Ldrb,
                    Transfer::Ldrsh,
                ][usize::from((op >> 9) & 7)];
                (kind, Offset::Register(((op >> 6) & 7) as u8))
            } else {
                let (kind, scale) = [
                    (Transfer::Str, 4),
                    (Transfer::Ldr, 4),
                    (Transfer::Strb, 1),
                    (Transfer::Ldrb, 1),
                    (Transfer::Strh, 2),
                    (Transfer::Ldrh, 2),
                ][usize::from((op - 0x6000) >> 11)];
                (kind, Offset::Immediate(((op >> 6) & 31) * scale))
            };
            Operation::Transfer {
                kind,
                rt: (op & 7) as u8,
                rn: ((op >> 3) & 7) as u8,
                offset,
            }
        }
        0x9000..=0x9fff => Operation::Transfer {
            kind: if op & 0x800 == 0 {
                Transfer::Str
            } else {
                Transfer::Ldr
            },
            rt: rd,
            rn: 13,
            offset: Offset::Immediate(u16::from(imm) * 4),
        },
        0xa000..=0xa7ff => Operation::Adr {
            rd,
            target: (pc & !3).wrapping_add(u32::from(imm) * 4),
        },
        0xa800..=0xafff => Operation::AddSp {
            rd,
            imm: u16::from(imm) * 4,
        },
        0xb000..=0xb07f => Operation::AddSp {
            rd: 13,
            imm: u16::from(imm) * 4,
        },
        0xb080..=0xb0ff => Operation::SubSp {
            imm: u16::from(imm & 0x7f) * 4,
        },
        0xb200..=0xb2ff => {
            let rd = (op & 7) as u8;
            let rm = ((op >> 3) & 7) as u8;
            match (op >> 6) & 3 {
                0 => Operation::Sxth { rd, rm },
                1 => Operation::Sxtb { rd, rm },
                2 => Operation::Uxth { rd, rm },
                _ => Operation::Uxtb { rd, rm },
            }
        }
        0xb400..=0xb5ff if op & 0x1ff != 0 => Operation::Push {
            mask: u16::from(imm) | ((op & 0x100) << 6),
        },
        0xba00..=0xbaff => {
            let kind = match (op >> 6) & 3 {
                0 => Unary::Rev,
                1 => Unary::Rev16,
                3 => Unary::Revsh,
                _ => return None,
            };
            Operation::Alu(Alu::Unary {
                kind,
                rd: (op & 7) as u8,
                rm: ((op >> 3) & 7) as u8,
            })
        }
        0xbc00..=0xbdff if op & 0x1ff != 0 => Operation::Pop {
            mask: u16::from(imm) | ((op & 0x100) << 7),
        },
        0xbf00..=0xbfff if op & 15 != 0 => Operation::It(ItState::decode(imm)?),
        0xbe00..=0xbeff => Operation::Bkpt { imm },
        0xbf00 => Operation::Nop,
        0xd000..=0xddff => Operation::Branch {
            condition: Some(Condition::decode((op >> 8) & 15)?),
            target: target(pc, u32::from(imm) << 1, 9),
        },
        0xe000..=0xe7ff => Operation::Branch {
            condition: None,
            target: target(pc, u32::from(op & 0x7ff) << 1, 12),
        },
        _ => return None,
    })
}

fn remaining_binary(op: u16, rd: u8, rm: u8) -> Alu {
    use Arithmetic::*;
    let flags = FlagWrite::Narrow;
    let (kind, dest, rn, rhs) = match op {
        5 => (Adc, Some(rd), Some(rd), Operand::register(rm)),
        6 => (Sbc, Some(rd), Some(rd), Operand::register(rm)),
        7 => {
            return Alu::RegisterShift {
                kind: Shift::Ror,
                rd,
                rn: rd,
                rm,
                flags,
            };
        }
        8 => (And, None, Some(rd), Operand::register(rm)),
        9 => (
            Rsb,
            Some(rd),
            Some(rm),
            Operand::Immediate {
                value: 0,
                carry: None,
            },
        ),
        11 => (Add, None, Some(rd), Operand::register(rm)),
        14 => (Bic, Some(rd), Some(rd), Operand::register(rm)),
        15 => (Orn, Some(rd), None, Operand::register(rm)),
        _ => unreachable!("already decoded as a binary operation"),
    };
    Alu::Data {
        kind,
        rd: dest,
        rn,
        rhs,
        flags,
    }
}

pub(super) fn other_assembly(op: u16, _pc: u32) -> Option<String> {
    Some(match op {
        0x4400..=0x47ff => return high_register(op),
        0xb661 | 0xb663 | 0xb671 | 0xb673 => {
            let name = if op & 0x10 == 0 { "cpsie" } else { "cpsid" };
            let flags = if op & 2 != 0 { "if" } else { "f" };
            format!("{name} {flags}")
        }
        0xbf00..=0xbfff if op & 15 == 0 => hint((op >> 4) & 15)?.into(),
        0xdf00..=0xdfff => format!("svc #{}", op as u8),
        _ => return None,
    })
}

fn high_register_fields(op: u16) -> (u16, u16) {
    ((op & 7) | ((op >> 4) & 8), (op >> 3) & 15)
}

fn high_register(op: u16) -> Option<String> {
    let (d, m) = high_register_fields(op);
    let (rd, rm) = (reg(d), reg(m));
    Some(match (op >> 8) & 3 {
        0 if m == 13 => format!("add {rd}, sp, {rd}"),
        0 if (d, m) != (15, 15) => format!("add {rd}, {rm}"),
        2 if (d, m) != (13, 13) => format!("mov {rd}, {rm}"),
        3 if op & 7 == 0 && m != 15 => {
            let name = if op & 0x80 == 0 { "bx" } else { "blx" };
            format!("{name} {rm}")
        }
        _ => return None,
    })
}
