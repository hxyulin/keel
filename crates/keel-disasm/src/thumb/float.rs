//! Scalar Cortex-M7 FPv5 forms. The double-precision register file ends at d15.

use super::{Condition, general_index, memory, reg};
use std::fmt;

/// The D and S register banks overlap. D0 contains S0 and S1, low word first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FloatReg {
    S(u8),
    D(u8),
}

impl FloatReg {
    /// Index of this register's first word in the S register bank.
    pub fn word(self) -> usize {
        match self {
            Self::S(n) => usize::from(n),
            Self::D(n) => 2 * usize::from(n),
        }
    }

    /// Number of 32-bit words occupied by this register.
    pub fn words(self) -> usize {
        match self {
            Self::S(_) => 1,
            Self::D(_) => 2,
        }
    }

    fn size(self) -> &'static str {
        match self {
            Self::S(_) => "f32",
            Self::D(_) => "f64",
        }
    }
}

impl fmt::Display for FloatReg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::S(i) => write!(f, "s{i}"),
            Self::D(i) => write!(f, "d{i}"),
        }
    }
}

/// Operations on one FP source register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FloatUnary {
    Mov,
    Abs,
    Neg,
    Sqrt,
}

/// Operations on two FP sources. Accumulating forms also read the old destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FloatBinary {
    Mla,
    Mls,
    Nmls,
    Nmla,
    Mul,
    Nmul,
    Add,
    Sub,
    Div,
    Fma,
    Fms,
    Fnma,
    Fnms,
    MaxNum,
    MinNum,
}

/// Rounding encodings for VRINT and directed VCVT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FloatRound {
    Away,
    Nearest,
    PlusInfinity,
    MinusInfinity,
    Zero,
    Current,
    CurrentExact,
}

impl FloatRound {
    fn directed(bits: u8) -> Self {
        [
            Self::Away,
            Self::Nearest,
            Self::PlusInfinity,
            Self::MinusInfinity,
        ][usize::from(bits & 3)]
    }

    fn suffix(self) -> char {
        match self {
            Self::Away => 'a',
            Self::Nearest => 'n',
            Self::PlusInfinity => 'p',
            Self::MinusInfinity => 'm',
            Self::Zero => 'z',
            Self::Current => 'r',
            Self::CurrentExact => 'x',
        }
    }
}

/// Decoded FPv5-D16 operations. Core and integer operands use register indices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Float {
    /// Copy the last floating-point comparison flags to APSR.NZCV.
    Vmrs,
    /// Transfer the FPSCR to or from a core register.
    Status { to_core: bool, rt: u8 },
    /// A bitwise transfer between a core register or pair and an S or D register.
    Core {
        to_core: bool,
        fp: FloatReg,
        rt: u8,
        rt2: Option<u8>,
    },
    /// Move an immediate. Every representable constant is exact in both precisions.
    Immediate { rd: FloatReg, bits_f32: u32 },
    /// Load or store a single register at a byte offset.
    Transfer {
        load: bool,
        rd: FloatReg,
        rn: u8,
        offset: i16,
    },
    /// A contiguous sequence starting at rd. The count is in 32-bit words.
    Multiple {
        load: bool,
        rd: FloatReg,
        rn: u8,
        words: u8,
        decrement: bool,
        writeback: bool,
    },
    /// Convert between single and double precision.
    Convert { rd: FloatReg, rm: FloatReg },
    /// Convert the integer in Sm to a floating-point value.
    FromInt { rd: FloatReg, sm: u8, signed: bool },
    /// Convert a floating-point value to a 32-bit integer in Sd.
    ToInt {
        sd: u8,
        rm: FloatReg,
        signed: bool,
        truncate: bool,
    },
    DirectedToInt {
        sd: u8,
        rm: FloatReg,
        signed: bool,
        mode: FloatRound,
    },
    Round {
        rd: FloatReg,
        rm: FloatReg,
        mode: FloatRound,
    },
    /// Convert in place between floating point and a 16- or 32-bit fixed-point value.
    Fixed {
        reg: FloatReg,
        to_fixed: bool,
        signed: bool,
        bits: u8,
        fraction: u8,
    },
    Unary {
        kind: FloatUnary,
        rd: FloatReg,
        rm: FloatReg,
    },
    Binary {
        kind: FloatBinary,
        rd: FloatReg,
        rn: FloatReg,
        rm: FloatReg,
    },
    /// Select the first source when the APSR condition passes.
    Select {
        condition: Condition,
        rd: FloatReg,
        rn: FloatReg,
        rm: FloatReg,
    },
    /// Compare with another register or zero, writing FPSCR.NZCV.
    Compare {
        rd: FloatReg,
        rm: Option<FloatReg>,
        signaling: bool,
    },
}

pub(super) fn decode(first: u16, second: u16) -> Option<Float> {
    use FloatReg::{D, S};
    let vd = (second >> 12) as u8;
    let vn = (first & 15) as u8;
    let vm = (second & 15) as u8;
    let d = ((first >> 6) & 1) as u8;
    let n = ((second >> 7) & 1) as u8;
    let m = ((second >> 5) & 1) as u8;
    let load = first & 0x10 != 0;

    if first & 0xffe0 == 0xee00 && second & 0x0f7f == 0x0a10 {
        return Some(Float::Core {
            to_core: load,
            fp: S(2 * vn + n),
            rt: general_index(vd.into())?,
            rt2: None,
        });
    }
    if matches!(first, 0xeee1 | 0xeef1) && second & 0x0fff == 0x0a10 {
        return if load && vd == 15 {
            Some(Float::Vmrs)
        } else {
            Some(Float::Status {
                to_core: load,
                rt: general_index(vd.into())?,
            })
        };
    }
    if first & 0xffe0 == 0xec40 && matches!(second & 0x0fd0, 0x0a10 | 0x0b10) {
        let fp = if second & 0x100 == 0 {
            let start = 2 * vm + m;
            if start == 31 {
                return None;
            }
            S(start)
        } else if m == 0 {
            D(vm)
        } else {
            return None;
        };
        if load && vd == vn {
            return None;
        }
        return Some(Float::Core {
            to_core: load,
            fp,
            rt: general_index(vd.into())?,
            rt2: Some(general_index(vn.into())?),
        });
    }

    // In a single-precision operand the extension bit is the low bit.
    // For double precision it is the high bit and must be zero on this core.
    let double = match (second >> 8) & 15 {
        10 => false,
        11 => true,
        _ => return None,
    };
    let index = |field, extra| {
        if double {
            (extra == 0).then_some(D(field))
        } else {
            Some(S(2 * field + extra))
        }
    };
    let op = first & 0xffb0;
    // VCVT can use different banks for the two operands. Integers always use S registers.
    if op == 0xeeb0 && second & 0x50 == 0x40 {
        let sd = 2 * vd + d;
        let sm = 2 * vm + m;
        match vn {
            7 if n == 1 => {
                let rd = if double {
                    S(sd)
                } else if d == 0 {
                    D(vd)
                } else {
                    return None;
                };
                return Some(Float::Convert {
                    rd,
                    rm: index(vm, m)?,
                });
            }
            8 => {
                return Some(Float::FromInt {
                    rd: index(vd, d)?,
                    sm,
                    signed: n != 0,
                });
            }
            12 | 13 => {
                return Some(Float::ToInt {
                    sd,
                    rm: index(vm, m)?,
                    signed: vn == 13,
                    truncate: n != 0,
                });
            }
            // Arm DDI 0403E.e §A7.7.226. A 16-bit value with a negative fraction is unpredictable.
            10 | 11 | 14 | 15 => {
                let bits = if n == 0 { 16 } else { 32 };
                return Some(Float::Fixed {
                    reg: index(vd, d)?,
                    to_fixed: vn & 4 != 0,
                    signed: vn & 1 == 0,
                    bits,
                    fraction: bits.checked_sub(2 * vm + m)?,
                });
            }
            _ => {}
        }
    }
    if op == 0xfeb0 && vn >= 8 && second & 0x50 == 0x40 {
        let rm = index(vm, m)?;
        let mode = FloatRound::directed(vn);
        return if vn >= 12 {
            Some(Float::DirectedToInt {
                sd: 2 * vd + d,
                rm,
                signed: n != 0,
                mode,
            })
        } else if n == 0 {
            Some(Float::Round {
                rd: index(vd, d)?,
                rm,
                mode,
            })
        } else {
            None
        };
    }
    let rd = index(vd, d)?;
    if first & 0xff20 == 0xed00 {
        if !load && vn == 15 {
            return None;
        }
        let scale = if first & 0x80 == 0 { -4 } else { 4 };
        let offset = (second & 0xff) as i16 * scale;
        return Some(Float::Transfer {
            load,
            rd,
            rn: vn,
            offset,
        });
    }
    if matches!(first & 0xffa0, 0xec80 | 0xeca0 | 0xed20) {
        let words = second as u8;
        let count = usize::from(words);
        if vn == 15 || count == 0 || !count.is_multiple_of(rd.words()) || rd.word() + count > 32 {
            return None;
        }
        return Some(Float::Multiple {
            load,
            rd,
            rn: vn,
            words,
            writeback: first & 0x20 != 0,
            decrement: first & 0x100 != 0,
        });
    }
    if op == 0xeeb0 && second & 0xf0 == 0 {
        // Arm DDI 0403E.e VFPExpandImm.
        let imm = u32::from((vn << 4) | vm);
        let sign = (imm & 0x80) << 24;
        let exponent = if imm & 0x40 == 0 { 128 } else { 124 };
        let bits_f32 = sign | (exponent << 23) | ((imm & 0x3f) << 19);
        return Some(Float::Immediate { rd, bits_f32 });
    }
    if second & 0x10 != 0 {
        return None;
    }
    let rm = index(vm, m)?;
    if op == 0xeeb0 && second & 0x40 != 0 {
        let kind = match (vn, n) {
            (0, 0) => FloatUnary::Mov,
            (0, 1) => FloatUnary::Abs,
            (1, 0) => FloatUnary::Neg,
            (1, 1) => FloatUnary::Sqrt,
            (6 | 7, _) => {
                let mode = match (vn, n) {
                    (6, 0) => FloatRound::Current,
                    (6, _) => FloatRound::Zero,
                    (7, 0) => FloatRound::CurrentExact,
                    _ => return None,
                };
                return Some(Float::Round { rd, rm, mode });
            }
            (4 | 5, _) => {
                if vn == 5 && rm.word() != 0 {
                    return None;
                }
                return Some(Float::Compare {
                    rd,
                    rm: (vn == 4).then_some(rm),
                    signaling: n != 0,
                });
            }
            _ => return None,
        };
        return Some(Float::Unary { kind, rd, rm });
    }
    let rn = index(vn, n)?;
    let kind = match (op, second & 0x40) {
        (0xee00, 0) => FloatBinary::Mla,
        (0xee00, _) => FloatBinary::Mls,
        (0xee10, 0) => FloatBinary::Nmls,
        (0xee10, _) => FloatBinary::Nmla,
        (0xee20, 0) => FloatBinary::Mul,
        (0xee20, _) => FloatBinary::Nmul,
        (0xee30, 0) => FloatBinary::Add,
        (0xee30, _) => FloatBinary::Sub,
        (0xee80, 0) => FloatBinary::Div,
        (0xee90, 0) => FloatBinary::Fnms,
        (0xee90, _) => FloatBinary::Fnma,
        (0xeea0, 0) => FloatBinary::Fma,
        (0xeea0, _) => FloatBinary::Fms,
        (0xfe00 | 0xfe10 | 0xfe20 | 0xfe30, 0) => {
            let condition = [Condition::Eq, Condition::Vs, Condition::Ge, Condition::Gt]
                [usize::from((op >> 4) & 3)];
            return Some(Float::Select {
                condition,
                rd,
                rn,
                rm,
            });
        }
        (0xfe80, 0) => FloatBinary::MaxNum,
        (0xfe80, _) => FloatBinary::MinNum,
        _ => return None,
    };
    Some(Float::Binary { kind, rd, rn, rm })
}

impl Float {
    /// Whether this floating-point encoding may appear in an IT block.
    pub fn allowed_in_it(self) -> bool {
        !matches!(
            self,
            Self::Select { .. }
                | Self::DirectedToInt { .. }
                | Self::Binary {
                    kind: FloatBinary::MaxNum | FloatBinary::MinNum,
                    ..
                }
                | Self::Round {
                    mode: FloatRound::Away
                        | FloatRound::Nearest
                        | FloatRound::PlusInfinity
                        | FloatRound::MinusInfinity,
                    ..
                }
        )
    }

    pub(super) fn assembly(self) -> String {
        match self {
            Self::Vmrs => "vmrs apsr_nzcv, fpscr".into(),
            Self::Status { to_core, rt } => {
                let rt = reg(rt.into());
                if to_core {
                    format!("vmrs {rt}, fpscr")
                } else {
                    format!("vmsr fpscr, {rt}")
                }
            }
            Self::Core {
                to_core,
                fp,
                rt,
                rt2,
            } => {
                let mut core = reg(rt.into()).to_owned();
                if let Some(rt2) = rt2 {
                    core.push_str(", ");
                    core.push_str(reg(rt2.into()));
                }
                let fp = match (fp, rt2) {
                    (FloatReg::S(s), Some(_)) => format!("s{s}, s{}", s + 1),
                    _ => fp.to_string(),
                };
                if to_core {
                    format!("vmov {core}, {fp}")
                } else {
                    format!("vmov {fp}, {core}")
                }
            }
            Self::Immediate { rd, bits_f32 } => {
                format!("vmov.{} {rd}, #{:?}", rd.size(), f32::from_bits(bits_f32))
            }
            Self::Transfer {
                load,
                rd,
                rn,
                offset,
            } => {
                let name = if load { "vldr" } else { "vstr" };
                format!("{name} {rd}, {}", memory(rn.into(), offset.into()))
            }
            Self::Multiple {
                load,
                rd,
                rn,
                words,
                decrement,
                writeback,
            } => {
                let list = (0..usize::from(words) / rd.words())
                    .map(|delta| {
                        match rd {
                            FloatReg::S(i) => FloatReg::S(i + delta as u8),
                            FloatReg::D(i) => FloatReg::D(i + delta as u8),
                        }
                        .to_string()
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                if rn == 13 && writeback && load != decrement {
                    let name = if load { "vpop" } else { "vpush" };
                    return format!("{name} {{{list}}}");
                }
                let name = if load { "vldm" } else { "vstm" };
                let mode = if decrement { "db" } else { "ia" };
                let wb = if writeback { "!" } else { "" };
                format!("{name}{mode} {}{wb}, {{{list}}}", reg(rn.into()))
            }
            Self::FromInt { rd, sm, signed } => {
                let int = if signed { "s32" } else { "u32" };
                format!("vcvt.{}.{int} {rd}, s{sm}", rd.size())
            }
            Self::ToInt {
                sd,
                rm,
                signed,
                truncate,
            } => {
                let int = if signed { "s32" } else { "u32" };
                let name = if truncate { "vcvt" } else { "vcvtr" };
                format!("{name}.{int}.{} s{sd}, {rm}", rm.size())
            }
            Self::Round { rd, rm, mode } => {
                format!("vrint{}.{} {rd}, {rm}", mode.suffix(), rd.size())
            }
            Self::DirectedToInt {
                sd,
                rm,
                signed,
                mode,
            } => {
                let int = if signed { "s32" } else { "u32" };
                format!("vcvt{}.{int}.{} s{sd}, {rm}", mode.suffix(), rm.size())
            }
            Self::Fixed {
                reg,
                to_fixed,
                signed,
                bits,
                fraction,
            } => {
                let fixed = format!("{}{bits}", if signed { 's' } else { 'u' });
                let (to, from) = if to_fixed {
                    (fixed.as_str(), reg.size())
                } else {
                    (reg.size(), fixed.as_str())
                };
                format!("vcvt.{to}.{from} {reg}, {reg}, #{fraction}")
            }
            Self::Convert { rd, rm } => format!("vcvt.{}.{} {rd}, {rm}", rd.size(), rm.size()),
            Self::Compare { rd, rm, signaling } => {
                let name = if signaling { "vcmpe" } else { "vcmp" };
                let right = rm.map_or_else(|| "#0".to_owned(), |r| r.to_string());
                format!("{name}.{} {rd}, {right}", rd.size())
            }
            Self::Unary { kind, rd, rm } => {
                let name = match kind {
                    FloatUnary::Mov => "vmov",
                    FloatUnary::Abs => "vabs",
                    FloatUnary::Neg => "vneg",
                    FloatUnary::Sqrt => "vsqrt",
                };
                format!("{name}.{} {rd}, {rm}", rd.size())
            }
            Self::Select {
                condition,
                rd,
                rn,
                rm,
            } => format!("vsel{}.{} {rd}, {rn}, {rm}", condition.suffix(), rd.size()),
            Self::Binary { kind, rd, rn, rm } => {
                let name = match kind {
                    FloatBinary::Mla => "vmla",
                    FloatBinary::Mls => "vmls",
                    FloatBinary::Nmls => "vnmls",
                    FloatBinary::Nmla => "vnmla",
                    FloatBinary::Mul => "vmul",
                    FloatBinary::Nmul => "vnmul",
                    FloatBinary::Add => "vadd",
                    FloatBinary::Sub => "vsub",
                    FloatBinary::Div => "vdiv",
                    FloatBinary::Fma => "vfma",
                    FloatBinary::Fms => "vfms",
                    FloatBinary::Fnma => "vfnma",
                    FloatBinary::Fnms => "vfnms",
                    FloatBinary::MaxNum => "vmaxnm",
                    FloatBinary::MinNum => "vminnm",
                };
                format!("{name}.{} {rd}, {rn}, {rm}", rd.size())
            }
        }
    }
}
