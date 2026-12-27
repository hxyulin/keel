//! Integer data processing. Operand extraction follows DDI 0403E.e §§A5.3 and A7.7.

use super::{Alu, alu::*, general_index};

// i:imm3:imm8 is shared by plain, move-wide and modified immediates.
pub(super) fn imm12(first: u16, second: u16) -> u16 {
    ((first & 0x400) << 1) | ((second >> 4) & 0x700) | (second & 0xff)
}

fn optional(index: u16) -> Option<Option<u8>> {
    if index == 15 {
        Some(None)
    } else {
        general_index(index).map(Some)
    }
}

fn shift_amount(second: u16) -> u8 {
    (((second >> 10) & 0x1c) | ((second >> 6) & 3)) as u8
}

pub(super) fn immediate(first: u16, second: u16, pc: u32) -> Option<Alu> {
    let d = (second >> 8) & 15;
    let n = first & 15;
    let imm = imm12(first, second);
    if first & 0x200 == 0 {
        let value = expand(imm)?;
        let carry = (imm >= 0x400).then_some(value >> 31 != 0);
        return arithmetic(first, d, Operand::Immediate { value, carry });
    }
    Some(match first & 0xfbf0 {
        0xf200 | 0xf2a0 => {
            let subtract = first & 0x80 != 0;
            if n == 15 {
                let delta = if subtract {
                    -i32::from(imm)
                } else {
                    i32::from(imm)
                };
                Alu::Adr {
                    rd: general_index(d)?,
                    target: (pc & !3).wrapping_add_signed(delta),
                }
            } else {
                let rd = if n == 13 && d == 13 {
                    13
                } else {
                    general_index(d)?
                };
                Alu::AddWide {
                    rd,
                    rn: n as u8,
                    imm,
                    subtract,
                }
            }
        }
        _ if second & 0x20 == 0 => {
            let rd = general_index(d)?;
            let lsb = shift_amount(second);
            let end = (second & 31) as u8;
            match first & 0xfff0 {
                0xf340 | 0xf3c0 if lsb + end < 32 => Alu::Extract {
                    rd,
                    rn: general_index(n)?,
                    lsb,
                    width: end + 1,
                    signed: first & 0x80 == 0,
                },
                0xf360 if end >= lsb => Alu::Insert {
                    rd,
                    rn: optional(n)?,
                    lsb,
                    width: end - lsb + 1,
                },
                _ => return None,
            }
        }
        _ => return None,
    })
}

// ThumbExpandImm reserves zero in the three replicated-byte forms.
fn expand(imm12: u16) -> Option<u32> {
    let byte = u32::from(imm12 & 0xff);
    match imm12 >> 8 {
        0 => Some(byte),
        1..=3 if byte == 0 => None,
        1 => Some(byte * 0x0001_0001),
        2 => Some(byte * 0x0100_0100),
        3 => Some(byte * 0x0101_0101),
        _ => Some((0x80 | (byte & 0x7f)).rotate_right(u32::from(imm12 >> 7))),
    }
}

pub(super) fn shifted(first: u16, second: u16) -> Option<Alu> {
    let d = (second >> 8) & 15;
    let rm = general_index(second & 15)?;
    let amount = shift_amount(second);
    let kind = (second >> 4) & 3;
    let shift = match kind {
        0 => Shift::Lsl,
        1 => Shift::Lsr,
        2 => Shift::Asr,
        _ if amount == 0 => Shift::Rrx,
        _ => Shift::Ror,
    };
    let amount = if amount == 0 && matches!(kind, 1 | 2) {
        32
    } else {
        amount
    };
    if first & 0xfff0 == 0xeac0 && matches!(kind, 0 | 2) {
        return Some(Alu::Pack {
            rd: general_index(d)?,
            rn: general_index(first & 15)?,
            rm,
            top: kind == 2,
            amount,
        });
    }
    if d == 13 && (kind != 0 || amount > 3) {
        return None;
    }
    arithmetic(first, d, Operand::Register { rm, shift, amount })
}

// Rd=PC selects comparisons. Rn=PC selects MOV or MVN, which use zero as
// the first input. Neither form reads or writes the architectural PC.
fn arithmetic(first: u16, d: u16, rhs: Operand) -> Option<Alu> {
    use Arithmetic::*;
    let kind = match (first >> 5) & 15 {
        0 => And,
        1 => Bic,
        2 => Orr,
        3 => Orn,
        4 => Eor,
        8 => Add,
        10 => Adc,
        11 => Sbc,
        13 => Sub,
        14 => Rsb,
        _ => return None,
    };
    let n = first & 15;
    let flags = FlagWrite::wide(first);
    let rn = match n {
        15 if matches!(kind, Orr | Orn) => None,
        13 if matches!(kind, Add | Sub) => Some(13),
        _ => Some(general_index(n)?),
    };
    let rd = match d {
        15 if flags == FlagWrite::Set && matches!(kind, And | Eor | Add | Sub) => None,
        13 if n == 13 => Some(13),
        _ => Some(general_index(d)?),
    };
    Some(Alu::Data {
        kind,
        rd,
        rn,
        rhs,
        flags,
    })
}

pub(super) fn register(first: u16, second: u16) -> Option<Alu> {
    let rd = general_index((second >> 8) & 15)?;
    let rm = general_index(second & 15)?;
    let op = (first >> 4) & 15;
    let sub = (second >> 4) & 15;
    if op <= 5 && matches!(sub, 8..=11) {
        use Extension::*;
        let kind = [Sxth, Uxth, Sxtb16, Uxtb16, Sxtb, Uxtb][usize::from(op)];
        return Some(Alu::Extend {
            kind,
            rd,
            rn: optional(first & 15)?,
            rm,
            rotate: ((sub & 3) * 8) as u8,
        });
    }
    let rn = general_index(first & 15)?;
    if op <= 7 && sub == 0 {
        let kind = [Shift::Lsl, Shift::Lsr, Shift::Asr, Shift::Ror][usize::from(op >> 1)];
        return Some(Alu::RegisterShift {
            kind,
            rd,
            rn,
            rm,
            flags: FlagWrite::wide(first),
        });
    }
    if rn == rm && matches!((op, sub), (9, 10) | (11, 8)) {
        let kind = if op == 9 { Unary::Rbit } else { Unary::Clz };
        return Some(Alu::Unary { kind, rd, rm });
    }
    let kind = match (op, sub) {
        (8, 5) => Saturating::Uqadd8,
        (9, 5) => Saturating::Uqadd16,
        (12, 5) => Saturating::Uqsub8,
        (13, 5) => Saturating::Uqsub16,
        _ => return None,
    };
    Some(Alu::Saturating { kind, rd, rn, rm })
}

pub(super) fn multiply(first: u16, second: u16) -> Option<Alu> {
    let rd = general_index((second >> 8) & 15)?;
    let rn = general_index(first & 15)?;
    let rm = general_index(second & 15)?;
    let ra = optional(second >> 12)?;
    let op = (first >> 4) & 15;
    let sub = (second >> 4) & 15;
    Some(match (op, sub) {
        (0, 0) => Alu::Multiply { rd, rn, rm, ra },
        (0, 1) => Alu::Mls {
            rd,
            rn,
            rm,
            ra: ra?,
        },
        (1, 0..=3) => Alu::SignedHalf {
            rd,
            rn,
            rm,
            ra,
            top_n: sub & 2 != 0,
            top_m: sub & 1 != 0,
        },
        (5, 0 | 1) if ra.is_none() => Alu::SignedHigh {
            rd,
            rn,
            rm,
            round: sub == 1,
        },
        _ if ra != Some(rd) => {
            let kind = match (op, sub) {
                (8, 0) => LongMultiply::Smull,
                (10, 0) => LongMultiply::Umull,
                (12, 0) => LongMultiply::Smlal,
                (14, 0) => LongMultiply::Umlal,
                (14, 6) => LongMultiply::Umaal,
                _ => return None,
            };
            Alu::Long {
                kind,
                lo: ra?,
                hi: rd,
                rn,
                rm,
            }
        }
        _ => return None,
    })
}
