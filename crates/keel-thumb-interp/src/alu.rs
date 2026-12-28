//! Integer ALU semantics. See Arm DDI 0403E.e, Shift_C and AddWithCarry.

use super::{Fault, Flags, SP};
use keel_disasm::thumb::{
    Alu, Binary,
    alu::{
        Arithmetic, DspMultiply, Extension, FlagWrite, LongMultiply, Operand, ParallelMode,
        ParallelOp, Saturating, ScalarSaturating, Shift, Unary,
    },
};

pub(super) fn execute(
    op: Alu,
    r: &mut [u32; 16],
    flags: &mut Flags,
    in_it: bool,
    q: &mut bool,
    ge: &mut u8,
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
        Alu::Saturating { kind, rd, rn, rm } => {
            let op = match kind {
                Saturating::Uqadd8 => ParallelOp::Add8,
                Saturating::Uqadd16 => ParallelOp::Add16,
                Saturating::Uqsub8 => ParallelOp::Sub8,
                Saturating::Uqsub16 => ParallelOp::Sub16,
            };
            (
                rd,
                parallel(ParallelMode::UnsignedSaturating, op, reg(rn), reg(rm), ge),
            )
        }
        Alu::ScalarSaturating { kind, rd, rn, rm } => {
            let x = i64::from(reg(rn) as i32);
            let mut y = i64::from(reg(rm) as i32);
            if matches!(kind, ScalarSaturating::Qdadd | ScalarSaturating::Qdsub) {
                y = i64::from(clamp(y * 2, true, 32, q) as i32);
            }
            let value = match kind {
                ScalarSaturating::Qadd | ScalarSaturating::Qdadd => x + y,
                ScalarSaturating::Qsub | ScalarSaturating::Qdsub => x - y,
            };
            (rd, clamp(value, true, 32, q))
        }
        Alu::Parallel {
            mode,
            kind,
            rd,
            rn,
            rm,
        } => (rd, parallel(mode, kind, reg(rn), reg(rm), ge)),
        Alu::Clamp {
            rd,
            rn,
            signed,
            bits,
            halfwords,
            shift,
            amount,
        } => {
            let x = reg(rn);
            let value = if halfwords {
                let lo = clamp(i64::from(half(x, false)), signed, bits, q);
                let hi = clamp(i64::from(half(x, true)), signed, bits, q);
                (hi << 16) | (lo & 0xffff)
            } else {
                let shifted = match shift {
                    Shift::Asr => (x as i32) >> amount,
                    _ => (x << amount) as i32,
                };
                clamp(i64::from(shifted), signed, bits, q)
            };
            (rd, value)
        }
        Alu::SelectBytes { rd, rn, rm } => {
            let mask = (0..4).fold(0, |mask, i| {
                mask | (0xff * u32::from((*ge >> i) & 1)) << (8 * i)
            });
            (rd, (reg(rn) & mask) | (reg(rm) & !mask))
        }
        Alu::AbsoluteDifferences { rd, rn, rm, ra } => {
            let differences: u32 = reg(rn)
                .to_le_bytes()
                .into_iter()
                .zip(reg(rm).to_le_bytes())
                .map(|(x, y)| u32::from(x.abs_diff(y)))
                .sum();
            (rd, input(ra).wrapping_add(differences))
        }
        Alu::DspMultiply {
            kind,
            rd,
            rn,
            rm,
            ra,
        } => {
            let (x, y, a) = (reg(rn), reg(rm), input(ra) as i32);
            let value = match kind {
                DspMultiply::WordHalf { top } => {
                    let product = i64::from(x as i32) * i64::from(half(y, top));
                    let result = (product >> 16) + i64::from(a);
                    *q |= i32::try_from(result).is_err();
                    result as u32
                }
                DspMultiply::Dual { subtract, exchange } => {
                    let result = dual_product(x, y, subtract, exchange) + i64::from(a);
                    *q |= i32::try_from(result).is_err();
                    result as u32
                }
                DspMultiply::High { subtract, round } => high_multiply(x, y, a, subtract, round),
            };
            (rd, value)
        }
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
            let product = half(reg(rn), top_n) * half(reg(rm), top_m);
            let (value, overflow) = product.overflowing_add(input(ra) as i32);
            *q |= overflow;
            (rd, value as u32)
        }
        Alu::SignedHigh { rd, rn, rm, round } => {
            (rd, high_multiply(reg(rn), reg(rm), 0, false, round))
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
                LongMultiply::SignedHalf { top_n, top_m } => {
                    (half(x, top_n) * half(y, top_m)) as u64
                }
                LongMultiply::Dual { subtract, exchange } => {
                    dual_product(x, y, subtract, exchange) as u64
                }
                LongMultiply::Umull | LongMultiply::Umlal | LongMultiply::Umaal => {
                    u64::from(x) * u64::from(y)
                }
            };
            let (low, high) = (u64::from(reg(lo)), u64::from(reg(hi)));
            let addend = match kind {
                LongMultiply::Smull | LongMultiply::Umull => 0,
                LongMultiply::Smlal
                | LongMultiply::Umlal
                | LongMultiply::SignedHalf { .. }
                | LongMultiply::Dual { .. } => (high << 32) | low,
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

fn half(x: u32, top: bool) -> i32 {
    let offset = if top { 16 } else { 0 };
    (x >> offset) as i16 as i32
}

fn dual_product(x: u32, y: u32, subtract: bool, exchange: bool) -> i64 {
    let lo = i64::from(half(x, false) * half(y, exchange));
    let hi = i64::from(half(x, true) * half(y, !exchange));
    if subtract { lo - hi } else { lo + hi }
}

fn high_multiply(x: u32, y: u32, a: i32, subtract: bool, round: bool) -> u32 {
    let product = signed_product(x, y);
    let product = if subtract { -product } else { product };
    let sum = (i64::from(a) << 32).wrapping_add(product);
    (sum.wrapping_add(i64::from(round) << 31) >> 32) as u32
}

fn saturation_bounds(signed: bool, bits: u8) -> (i64, i64) {
    if signed {
        let limit = 1_i64 << (bits - 1);
        (-limit, limit - 1)
    } else {
        (0, (1_i64 << bits) - 1)
    }
}

fn clamp(value: i64, signed: bool, bits: u8, q: &mut bool) -> u32 {
    let (min, max) = saturation_bounds(signed, bits);
    let clamped = value.clamp(min, max);
    *q |= clamped != value;
    clamped as u32
}

fn parallel(mode: ParallelMode, op: ParallelOp, x: u32, y: u32, ge: &mut u8) -> u32 {
    use ParallelMode::*;
    use ParallelOp::*;

    let width = if matches!(op, Add8 | Sub8) { 8 } else { 16 };
    let mask = (1_i32 << width) - 1;
    let signed = matches!(mode, Signed | SignedSaturating | SignedHalving);
    let exchange = matches!(op, Asx | Sax);
    let y = if exchange { y.rotate_right(16) } else { y };
    let lane = |value: u32, offset| {
        let bits = (value >> offset) as i32 & mask;
        if signed {
            (bits << (32 - width)) >> (32 - width)
        } else {
            bits
        }
    };

    let mut result = 0;
    let mut new_ge = 0;
    for offset in (0..32).step_by(width) {
        let (a, b) = (lane(x, offset), lane(y, offset));
        let subtract = match op {
            Add8 | Add16 => false,
            Sub8 | Sub16 => true,
            Asx => offset == 0,
            Sax => offset != 0,
        };
        let full = if subtract { a - b } else { a + b };
        let value = match mode {
            Signed | Unsigned => {
                let set = if signed || subtract {
                    full >= 0
                } else {
                    full > mask
                };
                if set {
                    let lanes = if width == 8 { 1 } else { 3 };
                    new_ge |= lanes << (offset / 8);
                }
                full
            }
            SignedSaturating | UnsignedSaturating => {
                let (min, max) = saturation_bounds(signed, width as u8);
                full.clamp(min as i32, max as i32)
            }
            SignedHalving | UnsignedHalving => full >> 1,
        };
        result |= ((value & mask) as u32) << offset;
    }
    if matches!(mode, Signed | Unsigned) {
        *ge = new_ge;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::high_multiply;

    #[test]
    fn rounded_high_multiplication_wraps_a_signed_64_bit_intermediate() {
        // INT_MIN * INT_MIN is +2^62. The accumulator contributes
        // (INT_MAX * 2^32), so the mathematical result exceeds INT64_MAX.
        assert_eq!(
            high_multiply(0x8000_0000, 0x8000_0000, i32::MAX, false, true),
            0xbfff_ffff,
        );
        assert_eq!(
            high_multiply(0x8000_0000, 0x8000_0000, i32::MIN, true, true),
            0x4000_0000,
        );
    }
}
