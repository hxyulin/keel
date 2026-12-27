//! Integer ALU semantics. See Arm DDI 0403E.e, Shift_C and AddWithCarry.

use super::{Fault, Flags, SP};
use keel_disasm::thumb::{
    Alu, Binary,
    alu::{Arithmetic, Extension, FlagWrite, LongMultiply, Operand, Saturating, Shift, Unary},
};

pub(super) fn execute(
    op: Alu,
    r: &mut [u32; 16],
    flags: &mut Flags,
    in_it: bool,
    q: &mut bool,
) -> Result<(), Fault> {
    let reg = |index: u8| r[index as usize];
    let input = |index: Option<u8>| index.map_or(0, reg);
    let writes = |mode| match mode {
        FlagWrite::Narrow => !in_it,
        FlagWrite::Set => true,
        FlagWrite::Keep => false,
    };
    let (rd, value) = match op {
        Alu::Data {
            kind,
            rd,
            rn,
            rhs,
            flags: mode,
        } => {
            let mut result = *flags;
            let y = match rhs {
                Operand::Immediate { value, carry } => {
                    result.c = carry.unwrap_or(flags.c);
                    value
                }
                Operand::Register {
                    rm,
                    shift: kind,
                    amount,
                } => shift(&mut result, kind, reg(rm), amount),
            };
            let x = input(rn);
            // ADC and SBC consume the original carry, even if the barrel
            // shifter produced a different carry while evaluating Operand2.
            let value = match kind {
                Arithmetic::And => x & y,
                Arithmetic::Bic => x & !y,
                Arithmetic::Orr => x | y,
                Arithmetic::Orn => x | !y,
                Arithmetic::Eor => x ^ y,
                Arithmetic::Add => result.add(x, y),
                Arithmetic::Sub => result.sub(x, y),
                Arithmetic::Rsb => result.sub(y, x),
                Arithmetic::Adc => add_with_carry(&mut result, x, y, flags.c),
                Arithmetic::Sbc => add_with_carry(&mut result, x, !y, flags.c),
            };
            if rd.is_none() || writes(mode) {
                result.nz(value);
                *flags = result;
            }
            let Some(rd) = rd else { return Ok(()) };
            (rd, value)
        }
        Alu::RegisterShift {
            kind,
            rd,
            rn,
            rm,
            flags: mode,
        } => {
            let mut result = *flags;
            let value = shift(&mut result, kind, reg(rn), reg(rm) as u8);
            if writes(mode) {
                *flags = result;
            }
            (rd, value)
        }
        Alu::StackAdd { rd, rm } => (rd, reg(rd).wrapping_add(reg(rm))),
        Alu::StackMove { rd, rm } => (rd, reg(rm)),
        Alu::AddWide {
            rd,
            rn,
            imm,
            subtract,
        } => {
            let delta = if subtract {
                -i32::from(imm)
            } else {
                i32::from(imm)
            };
            (rd, reg(rn).wrapping_add_signed(delta))
        }
        Alu::Adr { rd, target } => (rd, target),
        Alu::Extract {
            rd,
            rn,
            lsb,
            width,
            signed,
        } => {
            let high = reg(rn) << (32 - width - lsb);
            let value = if signed {
                ((high as i32) >> (32 - width)) as u32
            } else {
                high >> (32 - width)
            };
            (rd, value)
        }
        Alu::Insert { rd, rn, lsb, width } => {
            let mask = (u32::MAX >> (32 - width)) << lsb;
            (rd, (reg(rd) & !mask) | ((input(rn) << lsb) & mask))
        }
        Alu::Pack {
            rd,
            rn,
            rm,
            top,
            amount,
        } => {
            let (keep, other) = if top {
                (0xffff_0000, ((reg(rm) as i32) >> amount.min(31)) as u32)
            } else {
                (0x0000_ffff, reg(rm) << amount)
            };
            (rd, (reg(rn) & keep) | (other & !keep))
        }
        Alu::Unary { kind, rd, rm } => {
            let x = reg(rm);
            let value = match kind {
                Unary::Rev => x.swap_bytes(),
                Unary::Rev16 => x.swap_bytes().rotate_right(16),
                Unary::Revsh => (x as i16).swap_bytes() as u32,
                Unary::Rbit => x.reverse_bits(),
                Unary::Clz => x.leading_zeros(),
            };
            (rd, value)
        }
        Alu::Extend {
            kind,
            rd,
            rn,
            rm,
            rotate,
        } => {
            let x = reg(rm).rotate_right(rotate.into());
            (rd, extend(kind, input(rn), x))
        }
        Alu::Saturating { kind, rd, rn, rm } => (rd, saturating(kind, reg(rn), reg(rm))),
        Alu::Multiply { rd, rn, rm, ra } => {
            (rd, reg(rn).wrapping_mul(reg(rm)).wrapping_add(input(ra)))
        }
        Alu::Mls { rd, rn, rm, ra } => (rd, reg(ra).wrapping_sub(reg(rn).wrapping_mul(reg(rm)))),
        Alu::SignedHalf {
            rd,
            rn,
            rm,
            ra,
            top_n,
            top_m,
        } => {
            let half = |x: u32, top| {
                if top {
                    (x as i32) >> 16
                } else {
                    x as i16 as i32
                }
            };
            let product = half(reg(rn), top_n) * half(reg(rm), top_m);
            let (value, overflow) = product.overflowing_add(input(ra) as i32);
            *q |= overflow;
            (rd, value as u32)
        }
        Alu::SignedHigh { rd, rn, rm, round } => {
            let product = signed_product(reg(rn), reg(rm));
            (rd, ((product + (i64::from(round) << 31)) >> 32) as u32)
        }
        Alu::Long {
            kind,
            lo,
            hi,
            rn,
            rm,
        } => {
            let (x, y) = (reg(rn), reg(rm));
            let product = match kind {
                LongMultiply::Smull | LongMultiply::Smlal => signed_product(x, y) as u64,
                LongMultiply::Umull | LongMultiply::Umlal | LongMultiply::Umaal => {
                    u64::from(x) * u64::from(y)
                }
            };
            let (low, high) = (u64::from(reg(lo)), u64::from(reg(hi)));
            let addend = match kind {
                LongMultiply::Smull | LongMultiply::Umull => 0,
                LongMultiply::Smlal | LongMultiply::Umlal => (high << 32) | low,
                LongMultiply::Umaal => high + low,
            };
            let value = product.wrapping_add(addend);
            r[lo as usize] = value as u32;
            (hi, (value >> 32) as u32)
        }
    };
    // DDI 0403E.e p. A5-127 makes writes of nonzero SP[1:0] unpredictable.
    if rd as usize == SP && !value.is_multiple_of(4) {
        return Err(Fault::InvalidSp(value));
    }
    r[rd as usize] = value;
    Ok(())
}

fn add_with_carry(flags: &mut Flags, x: u32, y: u32, carry: bool) -> u32 {
    let sum = u64::from(x) + u64::from(y) + u64::from(carry);
    let result = sum as u32;
    flags.c = sum > u64::from(u32::MAX);
    flags.v = ((x ^ result) & (y ^ result)) >> 31 != 0;
    result
}

fn shift(flags: &mut Flags, kind: Shift, value: u32, count: u8) -> u32 {
    let count = u32::from(count);
    let rotated = match kind {
        Shift::Lsl => return flags.binary(Binary::Lsl, value, count),
        Shift::Lsr => return flags.binary(Binary::Lsr, value, count),
        Shift::Asr => return flags.binary(Binary::Asr, value, count),
        Shift::Ror => value.rotate_right(count),
        Shift::Rrx => (u32::from(flags.c) << 31) | (value >> 1),
    };
    if kind == Shift::Rrx {
        flags.c = value & 1 != 0;
    } else if count != 0 {
        flags.c = rotated >> 31 != 0;
    }
    flags.nz(rotated);
    rotated
}

fn signed_product(x: u32, y: u32) -> i64 {
    i64::from(x as i32) * i64::from(y as i32)
}

fn extend(kind: Extension, base: u32, x: u32) -> u32 {
    let value = match kind {
        Extension::Sxth => x as i16 as u32,
        Extension::Uxth => x & 0xffff,
        Extension::Sxtb => x as i8 as u32,
        Extension::Uxtb => x & 0xff,
        Extension::Sxtb16 | Extension::Uxtb16 => {
            // SXTAB16 and UXTAB16 add within each lane with no carry between lanes.
            let lane = |offset: u32| {
                let byte = (x >> offset) as u8;
                let y = if kind == Extension::Sxtb16 {
                    byte as i8 as u16
                } else {
                    u16::from(byte)
                };
                u32::from(((base >> offset) as u16).wrapping_add(y)) << offset
            };
            return lane(0) | lane(16);
        }
    };
    base.wrapping_add(value)
}

fn saturating(kind: Saturating, x: u32, y: u32) -> u32 {
    let width = match kind {
        Saturating::Uqadd8 | Saturating::Uqsub8 => 8,
        Saturating::Uqadd16 | Saturating::Uqsub16 => 16,
    };
    let mask = (1_u32 << width) - 1;
    let mut result = 0;
    for offset in (0..32).step_by(width) {
        let (a, b) = ((x >> offset) & mask, (y >> offset) & mask);
        let value = match kind {
            Saturating::Uqadd8 | Saturating::Uqadd16 => (a + b).min(mask),
            Saturating::Uqsub8 | Saturating::Uqsub16 => a.saturating_sub(b),
        };
        result |= value << offset;
    }
    result
}
