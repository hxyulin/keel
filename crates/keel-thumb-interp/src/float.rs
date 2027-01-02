//! Scalar FPv5-D16 with the reset FPSCR mode (round to nearest even, gradual
//! underflow). FPSCR.NZCV and conversion rounding are modeled. Host IEEE arithmetic determines
//! NaN payloads. FP arithmetic exception status and traps are outside the model.

use crate::{Bus, Fault, Flags, PC};
use keel_disasm::thumb::{Float, FloatBinary, FloatReg, FloatRound, FloatUnary};
use std::cmp::Ordering;

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub(super) struct Fpu {
    words: [u32; 32],
    nzcv: Flags,
    rounding: u8,
}

impl Fpu {
    #[cfg(kani)]
    pub(super) fn kani_word(&self, index: usize) -> u32 {
        self.words[index]
    }

    #[cfg(kani)]
    pub(super) fn kani_set_word(&mut self, index: usize, value: u32) {
        self.words[index] = value;
    }

    #[cfg(kani)]
    pub(super) fn kani_set_rmode(&mut self, rmode: u8) {
        self.rounding = rmode & 3;
    }

    // Arm DDI 0403E.e, Figure B1-4. Leave the reserved word above FPSCR
    // untouched. Software is responsible for preserving S16-S31.
    pub(super) fn save_context(&mut self, addr: u32, bus: &mut impl Bus) -> Result<(), Fault> {
        let mut saved = [[0; 4]; 17];
        for (word, value) in saved[..16].iter_mut().zip(&self.words) {
            *word = value.to_le_bytes();
        }
        saved[16] = self.status().to_le_bytes();
        bus.write(addr, saved.as_flattened())?;
        // Arm leaves live FPSCR unspecified. Follow the STM32H7 clear in PM0253 §4.7.7.
        self.set_status(0);
        Ok(())
    }

    pub(super) fn restore_context(&mut self, addr: u32, bus: &mut impl Bus) -> Result<(), Fault> {
        let mut saved = [[0; 4]; 17];
        bus.read(addr, saved.as_flattened_mut())?;
        for (value, word) in self.words.iter_mut().zip(&saved[..16]) {
            *value = u32::from_le_bytes(*word);
        }
        self.set_status(u32::from_le_bytes(saved[16]));
        Ok(())
    }

    pub(super) fn execute(
        &mut self,
        op: Float,
        r: &mut [u32; 16],
        flags: &mut Flags,
        bus: &mut impl Bus,
    ) -> Result<(), Fault> {
        match op {
            Float::Vmrs => *flags = self.nzcv,
            Float::Status { to_core, rt } => {
                let core = &mut r[rt as usize];
                if to_core {
                    *core = self.status();
                } else {
                    self.set_status(*core);
                }
            }
            Float::Core {
                to_core,
                fp,
                rt,
                rt2,
            } => {
                for (i, reg) in std::iter::once(rt).chain(rt2).enumerate() {
                    let arm = &mut r[reg as usize];
                    let word = &mut self.words[fp.word() + i];
                    if to_core {
                        *arm = *word;
                    } else {
                        *word = *arm;
                    }
                }
            }
            Float::Transfer {
                load,
                rd,
                rn,
                offset,
            } => {
                let base = if rn == 15 {
                    r[PC].wrapping_add(4) & !3
                } else {
                    r[rn as usize]
                };
                let addr = base.wrapping_add_signed(offset.into());
                self.transfer(load, rd, rd.words(), addr, bus)?;
            }
            Float::Multiple {
                load,
                rd,
                rn,
                words,
                decrement,
                writeback,
            } => {
                let base = &mut r[rn as usize];
                let bytes = u32::from(words) * 4;
                let addr = if decrement {
                    base.wrapping_sub(bytes)
                } else {
                    *base
                };
                self.transfer(load, rd, usize::from(words), addr, bus)?;
                if writeback {
                    *base = if decrement {
                        addr
                    } else {
                        addr.wrapping_add(bytes)
                    };
                }
            }
            Float::Immediate { rd, bits_f32 } => self.put(rd, f32::from_bits(bits_f32).into()),
            Float::Convert { rd, rm } => self.put(rd, self.value(rm)),
            Float::FromInt { rd, sm, signed } => {
                let bits = self.words[sm as usize];
                let value = if signed {
                    f64::from(bits as i32)
                } else {
                    f64::from(bits)
                };
                self.put(rd, value);
            }
            Float::ToInt {
                sd,
                rm,
                signed,
                truncate,
            } => {
                let mode = if truncate {
                    FloatRound::Zero
                } else {
                    FloatRound::Current
                };
                self.convert_to_int(sd, rm, signed, mode);
            }
            Float::DirectedToInt {
                sd,
                rm,
                signed,
                mode,
            } => self.convert_to_int(sd, rm, signed, mode),
            Float::Round { rd, rm, mode } => {
                let value = self.value(rm);
                if value.is_nan() {
                    self.copy(rd, rm);
                    let last = rd.word() + rd.words() - 1;
                    let quiet_bit = if rd.words() == 1 { 22 } else { 19 };
                    self.words[last] |= 1 << quiet_bit;
                } else {
                    self.put(rd, self.round(value, mode));
                }
            }
            Float::Fixed {
                reg,
                to_fixed: true,
                signed,
                bits,
                fraction,
            } => {
                // Scaling is exact. Casts truncate and saturate as in ToInt above.
                let scaled = self.value(reg) * (1_u64 << fraction) as f64;
                let value = match (signed, bits) {
                    (true, 16) => i64::from(scaled as i16) as u64,
                    (true, _) => i64::from(scaled as i32) as u64,
                    (false, 16) => u64::from(scaled as u16),
                    (false, _) => u64::from(scaled as u32),
                };
                // The result is extended to the full register, including a D register.
                self.words[reg.word()] = value as u32;
                if reg.words() == 2 {
                    self.words[reg.word() + 1] = (value >> 32) as u32;
                }
            }
            Float::Fixed {
                reg,
                to_fixed: false,
                signed,
                bits,
                fraction,
            } => {
                let word = self.words[reg.word()];
                let value = match (signed, bits) {
                    (true, 16) => f64::from(word as i16),
                    (true, _) => f64::from(word as i32),
                    (false, 16) => f64::from(word as u16),
                    (false, _) => f64::from(word),
                };
                self.put(reg, value / (1_u64 << fraction) as f64);
            }
            Float::Compare { rd, rm, .. } => {
                // DDI 0403E.e FPCompare. Only VMRS publishes this result to APSR.
                let relation = self
                    .value(rd)
                    .partial_cmp(&rm.map_or(0.0, |reg| self.value(reg)));
                self.nzcv = Flags {
                    n: relation == Some(Ordering::Less),
                    z: relation == Some(Ordering::Equal),
                    c: relation != Some(Ordering::Less),
                    v: relation.is_none(),
                };
            }
            Float::Select {
                condition,
                rd,
                rn,
                rm,
            } => {
                let source = if flags.passes(condition) { rn } else { rm };
                self.copy(rd, source);
            }
            Float::Unary { kind, rd, rm } => {
                // Keep raw bits, including signaling NaNs, for the non-arithmetic operations.
                self.copy(rd, rm);
                let hi = rd.word() + rd.words() - 1;
                match kind {
                    FloatUnary::Mov => {}
                    FloatUnary::Abs => self.words[hi] &= 0x7fff_ffff,
                    FloatUnary::Neg => self.words[hi] ^= 0x8000_0000,
                    FloatUnary::Sqrt => match rd {
                        FloatReg::S(_) => self.words[hi] = self.single(rd).sqrt().to_bits(),
                        FloatReg::D(_) => self.put(rd, self.value(rd).sqrt()),
                    },
                }
            }
            Float::Binary { kind, rd, rn, rm } => self.binary(kind, rd, rn, rm),
        }
        Ok(())
    }

    fn status(&self) -> u32 {
        self.nzcv.bits() | (u32::from(self.rounding) << 22)
    }

    fn set_status(&mut self, status: u32) {
        self.nzcv = Flags::from_apsr(status);
        self.rounding = ((status >> 22) & 3) as u8;
    }

    fn round(&self, value: f64, mode: FloatRound) -> f64 {
        let mode = match mode {
            FloatRound::Current | FloatRound::CurrentExact => [
                FloatRound::Nearest,
                FloatRound::PlusInfinity,
                FloatRound::MinusInfinity,
                FloatRound::Zero,
            ][usize::from(self.rounding)],
            _ => mode,
        };
        match mode {
            FloatRound::Away => value.round(),
            FloatRound::Nearest => value.round_ties_even(),
            FloatRound::PlusInfinity => value.ceil(),
            FloatRound::MinusInfinity => value.floor(),
            FloatRound::Zero => value.trunc(),
            FloatRound::Current | FloatRound::CurrentExact => unreachable!(),
        }
    }

    fn convert_to_int(&mut self, sd: u8, rm: FloatReg, signed: bool, mode: FloatRound) {
        let rounded = self.round(self.value(rm), mode);
        // Rust casts truncate, saturate overflow and return zero for NaNs.
        self.words[sd as usize] = if signed {
            rounded as i32 as u32
        } else {
            rounded as u32
        };
    }

    fn copy(&mut self, rd: FloatReg, rm: FloatReg) {
        let start = rm.word();
        self.words.copy_within(start..start + rm.words(), rd.word());
    }

    fn single(&self, reg: FloatReg) -> f32 {
        f32::from_bits(self.words[reg.word()])
    }

    fn value(&self, reg: FloatReg) -> f64 {
        match reg {
            FloatReg::S(_) => self.single(reg).into(),
            FloatReg::D(_) => {
                let low = u64::from(self.words[reg.word()]);
                let high = u64::from(self.words[reg.word() + 1]);
                f64::from_bits(low | (high << 32))
            }
        }
    }

    fn put(&mut self, reg: FloatReg, value: f64) {
        let i = reg.word();
        match reg {
            FloatReg::S(_) => self.words[i] = (value as f32).to_bits(),
            FloatReg::D(_) => {
                self.words[i] = value.to_bits() as u32;
                self.words[i + 1] = (value.to_bits() >> 32) as u32;
            }
        }
    }

    fn transfer(
        &mut self,
        load: bool,
        rd: FloatReg,
        count: usize,
        addr: u32,
        bus: &mut impl Bus,
    ) -> Result<(), Fault> {
        // The Cortex-M7 requires word alignment even for a doubleword VLDR.
        if !addr.is_multiple_of(4) {
            return Err(if load {
                Fault::Read(addr)
            } else {
                Fault::Write(addr)
            });
        }
        let mut buffer = [0_u8; 128];
        let data = &mut buffer[..count * 4];
        let words = &mut self.words[rd.word()..rd.word() + count];
        if load {
            bus.read(addr, data)?;
            for (word, bytes) in words.iter_mut().zip(data.as_chunks::<4>().0) {
                *word = u32::from_le_bytes(*bytes);
            }
        } else {
            for (word, bytes) in words.iter().zip(data.as_chunks_mut::<4>().0) {
                *bytes = word.to_le_bytes();
            }
            bus.write(addr, data)?;
        }
        Ok(())
    }

    fn binary(&mut self, kind: FloatBinary, rd: FloatReg, rn: FloatReg, rm: FloatReg) {
        // Single and double must each round at their own width. VMLA rounds
        // its product separately, whereas VFMA rounds the full expression once.
        // ARMv7-M FPNeg flips the sign bit even on NaNs (DDI 0403E.e §§A7.7.240, A7.7.245),
        // FPProcessNaNs prioritizes sNaN over qNaN (op1 before op2), and FPDefaultNaN
        // has sign bit 0 (DDI 0403E.e §A2.2.1).
        macro_rules! evaluate {
            ($read:ident, $type:ty, $sign:expr, $default_nan:expr) => {{
                let quiet_bit = 1 << (<$type>::MANTISSA_DIGITS - 2);
                let neg = |v: $type| <$type>::from_bits(v.to_bits() ^ $sign);
                let process_nans = |lhs: $type, rhs: $type| -> Option<$type> {
                    if lhs.is_nan() && lhs.to_bits() & quiet_bit == 0 {
                        Some(<$type>::from_bits(lhs.to_bits() | quiet_bit))
                    } else if rhs.is_nan() && rhs.to_bits() & quiet_bit == 0 {
                        Some(<$type>::from_bits(rhs.to_bits() | quiet_bit))
                    } else if lhs.is_nan() {
                        Some(lhs)
                    } else if rhs.is_nan() {
                        Some(rhs)
                    } else {
                        None
                    }
                };
                let canonicalize_default_nan = |v: $type| -> $type {
                    if v.is_nan() {
                        <$type>::from_bits($default_nan)
                    } else {
                        v
                    }
                };
                let fp_add = |lhs: $type, rhs: $type| -> $type {
                    process_nans(lhs, rhs).unwrap_or_else(|| canonicalize_default_nan(lhs + rhs))
                };
                let fp_sub = |lhs: $type, rhs: $type| -> $type {
                    process_nans(lhs, rhs).unwrap_or_else(|| canonicalize_default_nan(lhs - rhs))
                };
                let fp_mul = |lhs: $type, rhs: $type| -> $type {
                    process_nans(lhs, rhs).unwrap_or_else(|| canonicalize_default_nan(lhs * rhs))
                };
                let fp_div = |lhs: $type, rhs: $type| -> $type {
                    process_nans(lhs, rhs).unwrap_or_else(|| canonicalize_default_nan(lhs / rhs))
                };
                let (a, x, y) = (self.$read(rd), self.$read(rn), self.$read(rm));
                match kind {
                    FloatBinary::Mla => fp_add(a, fp_mul(x, y)),
                    FloatBinary::Mls => fp_add(a, neg(fp_mul(x, y))),
                    FloatBinary::Nmls => fp_add(neg(a), fp_mul(x, y)),
                    FloatBinary::Nmla => fp_add(neg(a), neg(fp_mul(x, y))),
                    FloatBinary::Mul => fp_mul(x, y),
                    FloatBinary::Nmul => neg(fp_mul(x, y)),
                    FloatBinary::Add => fp_add(x, y),
                    FloatBinary::Sub => fp_sub(x, y),
                    FloatBinary::Div => fp_div(x, y),
                    FloatBinary::Fma => x.mul_add(y, a),
                    FloatBinary::Fms => neg(x).mul_add(y, a),
                    FloatBinary::Fnma => neg(x).mul_add(y, neg(a)),
                    FloatBinary::Fnms => x.mul_add(y, neg(a)),
                    FloatBinary::MaxNum | FloatBinary::MinNum => {
                        // A signaling NaN must propagate even if the other operand is numeric.
                        if x.is_nan() && x.to_bits() & quiet_bit == 0 {
                            <$type>::from_bits(x.to_bits() | quiet_bit)
                        } else if y.is_nan() && y.to_bits() & quiet_bit == 0 {
                            <$type>::from_bits(y.to_bits() | quiet_bit)
                        } else if y.is_nan() {
                            x
                        } else if x.is_nan() {
                            y
                        } else if kind == FloatBinary::MaxNum {
                            if x == 0.0 && y == 0.0 {
                                <$type>::from_bits(x.to_bits() & y.to_bits())
                            } else {
                                x.max(y)
                            }
                        } else if x == 0.0 && y == 0.0 {
                            <$type>::from_bits(x.to_bits() | y.to_bits())
                        } else {
                            x.min(y)
                        }
                    }
                }
            }};
        }
        match rd {
            FloatReg::S(_) => {
                self.words[rd.word()] =
                    evaluate!(single, f32, 0x8000_0000_u32, 0x7fc0_0000_u32).to_bits()
            }
            FloatReg::D(_) => self.put(
                rd,
                evaluate!(
                    value,
                    f64,
                    0x8000_0000_0000_0000_u64,
                    0x7ff8_0000_0000_0000_u64
                ),
            ),
        }
    }
}
