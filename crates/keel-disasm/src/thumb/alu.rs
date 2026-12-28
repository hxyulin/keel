//! Thumb data processing shared by the disassembler and interpreter.

use super::{Encoding, reg};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arithmetic {
    And,
    Bic,
    Orr,
    Orn,
    Eor,
    Add,
    Adc,
    Sbc,
    Sub,
    Rsb,
}

/// The narrow form writes flags outside IT. Comparisons always write flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlagWrite {
    Narrow,
    Set,
    Keep,
}

impl FlagWrite {
    pub(super) fn wide(first: u16) -> Self {
        if first & 0x10 == 0 {
            Self::Keep
        } else {
            Self::Set
        }
    }

    fn suffix(self) -> &'static str {
        if self == Self::Keep { "" } else { "s" }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shift {
    Lsl,
    Lsr,
    Asr,
    Ror,
    Rrx,
}

impl Shift {
    fn mnemonic(self) -> &'static str {
        match self {
            Self::Lsl => "lsl",
            Self::Lsr => "lsr",
            Self::Asr => "asr",
            Self::Ror => "ror",
            Self::Rrx => "rrx",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operand {
    /// ThumbExpandImm_C leaves C unchanged for unrotated immediates.
    Immediate {
        value: u32,
        carry: Option<bool>,
    },
    Register {
        rm: u8,
        shift: Shift,
        amount: u8,
    },
}

impl Operand {
    pub(super) fn register(rm: u8) -> Self {
        Self::Register {
            rm,
            shift: Shift::Lsl,
            amount: 0,
        }
    }

    fn assembly(self) -> String {
        match self {
            Self::Immediate { value, .. } if value > 0xffff => format!("#0x{value:x}"),
            Self::Immediate { value, .. } => format!("#{value}"),
            Self::Register {
                rm,
                shift: Shift::Rrx,
                ..
            } => format!("{}, rrx", name(rm)),
            Self::Register { rm, amount: 0, .. } => name(rm).to_owned(),
            Self::Register { rm, shift, amount } => {
                format!("{}, {} #{amount}", name(rm), shift.mnemonic())
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unary {
    Rev,
    Rev16,
    Revsh,
    Rbit,
    Clz,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extension {
    Sxth,
    Uxth,
    Sxtb16,
    Uxtb16,
    Sxtb,
    Uxtb,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Saturating {
    Uqadd8,
    Uqadd16,
    Uqsub8,
    Uqsub16,
}

/// A scalar signed saturating operation. The doubled operand is Rm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalarSaturating {
    Qadd,
    Qdadd,
    Qsub,
    Qdsub,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParallelMode {
    Signed,
    SignedSaturating,
    SignedHalving,
    Unsigned,
    UnsignedSaturating,
    UnsignedHalving,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParallelOp {
    Add8,
    Add16,
    /// Add the high lane and subtract the low lane, exchanging Rm's lanes.
    Asx,
    /// Subtract the high lane and add the low lane, exchanging Rm's lanes.
    Sax,
    Sub8,
    Sub16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DspMultiply {
    WordHalf { top: bool },
    Dual { subtract: bool, exchange: bool },
    High { subtract: bool, round: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LongMultiply {
    Smull,
    Umull,
    Smlal,
    Umlal,
    Umaal,
    SignedHalf { top_n: bool, top_m: bool },
    Dual { subtract: bool, exchange: bool },
}

/// Decoded data processing. All register numbers are architectural indices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alu {
    /// A missing destination is a comparison. A missing first input selects
    /// zero for the MOV and MVN aliases of ORR and ORN.
    Data {
        kind: Arithmetic,
        rd: Option<u8>,
        rn: Option<u8>,
        rhs: Operand,
        flags: FlagWrite,
    },
    RegisterShift {
        kind: Shift,
        rd: u8,
        rn: u8,
        rm: u8,
        flags: FlagWrite,
    },
    StackAdd {
        rd: u8,
        rm: u8,
    },
    StackMove {
        rd: u8,
        rm: u8,
    },
    AddWide {
        rd: u8,
        rn: u8,
        imm: u16,
        subtract: bool,
    },
    Adr {
        rd: u8,
        target: u32,
    },
    Extract {
        rd: u8,
        rn: u8,
        lsb: u8,
        width: u8,
        signed: bool,
    },
    Insert {
        rd: u8,
        rn: Option<u8>,
        lsb: u8,
        width: u8,
    },
    Pack {
        rd: u8,
        rn: u8,
        rm: u8,
        top: bool,
        amount: u8,
    },
    Unary {
        kind: Unary,
        rd: u8,
        rm: u8,
    },
    Extend {
        kind: Extension,
        rd: u8,
        rn: Option<u8>,
        rm: u8,
        rotate: u8,
    },
    Saturating {
        kind: Saturating,
        rd: u8,
        rn: u8,
        rm: u8,
    },
    ScalarSaturating {
        kind: ScalarSaturating,
        rd: u8,
        rn: u8,
        rm: u8,
    },
    Parallel {
        mode: ParallelMode,
        kind: ParallelOp,
        rd: u8,
        rn: u8,
        rm: u8,
    },
    /// Signed input, optionally shifted, clamped to the specified integer range.
    Clamp {
        rd: u8,
        rn: u8,
        signed: bool,
        bits: u8,
        halfwords: bool,
        shift: Shift,
        amount: u8,
    },
    SelectBytes {
        rd: u8,
        rn: u8,
        rm: u8,
    },
    AbsoluteDifferences {
        rd: u8,
        rn: u8,
        rm: u8,
        ra: Option<u8>,
    },
    DspMultiply {
        kind: DspMultiply,
        rd: u8,
        rn: u8,
        rm: u8,
        ra: Option<u8>,
    },
    Multiply {
        rd: u8,
        rn: u8,
        rm: u8,
        ra: Option<u8>,
    },
    Mls {
        rd: u8,
        rn: u8,
        rm: u8,
        ra: u8,
    },
    SignedHalf {
        rd: u8,
        rn: u8,
        rm: u8,
        ra: Option<u8>,
        top_n: bool,
        top_m: bool,
    },
    SignedHigh {
        rd: u8,
        rn: u8,
        rm: u8,
        round: bool,
    },
    Long {
        kind: LongMultiply,
        lo: u8,
        hi: u8,
        rn: u8,
        rm: u8,
    },
}

fn name(index: u8) -> &'static str {
    reg(index.into())
}

impl Alu {
    pub(super) fn assembly(self, encoding: Encoding) -> String {
        match self {
            Self::Data {
                kind,
                rd,
                rn,
                rhs,
                flags,
            } => arithmetic(kind, rd, rn, rhs, flags),
            Self::RegisterShift {
                kind,
                rd,
                rn,
                rm,
                flags,
            } => {
                let op = kind.mnemonic();
                let s = flags.suffix();
                if flags == FlagWrite::Narrow {
                    format!("{op}{s} {}, {}", name(rd), name(rm))
                } else {
                    format!("{op}{s}.w {}, {}, {}", name(rd), name(rn), name(rm))
                }
            }
            Self::StackAdd { rd, rm: 13 } => format!("add {}, sp, {}", name(rd), name(rd)),
            Self::StackAdd { rd, rm } => format!("add {}, {}", name(rd), name(rm)),
            Self::StackMove { rd, rm } => format!("mov {}, {}", name(rd), name(rm)),
            Self::AddWide {
                rd,
                rn,
                imm,
                subtract,
            } => {
                let op = if subtract { "subw" } else { "addw" };
                format!("{op} {}, {}, #{imm}", name(rd), name(rn))
            }
            Self::Adr { rd, target } => format!("adr.w {}, 0x{target:x}", name(rd)),
            Self::Extract {
                rd,
                rn,
                lsb,
                width,
                signed,
            } => {
                let op = if signed { "sbfx" } else { "ubfx" };
                format!("{op} {}, {}, #{lsb}, #{width}", name(rd), name(rn))
            }
            Self::Insert { rd, rn, lsb, width } => match rn {
                Some(rn) => format!("bfi {}, {}, #{lsb}, #{width}", name(rd), name(rn)),
                None => format!("bfc {}, #{lsb}, #{width}", name(rd)),
            },
            Self::Pack {
                rd,
                rn,
                rm,
                top,
                amount,
            } => {
                let (op, shift) = if top {
                    ("pkhtb", "asr")
                } else {
                    ("pkhbt", "lsl")
                };
                let mut text = format!("{op} {}, {}, {}", name(rd), name(rn), name(rm));
                if amount != 0 {
                    text.push_str(&format!(", {shift} #{amount}"));
                }
                text
            }
            Self::Unary { kind, rd, rm } => {
                let op = match kind {
                    Unary::Rev => "rev",
                    Unary::Rev16 => "rev16",
                    Unary::Revsh => "revsh",
                    Unary::Rbit => "rbit",
                    Unary::Clz => "clz",
                };
                let wide = matches!(encoding, Encoding::Wide(_))
                    && matches!(kind, Unary::Rev | Unary::Rev16 | Unary::Revsh);
                let suffix = if wide { ".w" } else { "" };
                format!("{op}{suffix} {}, {}", name(rd), name(rm))
            }
            Self::Extend {
                kind,
                rd,
                rn,
                rm,
                rotate,
            } => {
                let (plain, add) = match kind {
                    Extension::Sxth => ("sxth.w", "sxtah"),
                    Extension::Uxth => ("uxth.w", "uxtah"),
                    Extension::Sxtb16 => ("sxtb16", "sxtab16"),
                    Extension::Uxtb16 => ("uxtb16", "uxtab16"),
                    Extension::Sxtb => ("sxtb.w", "sxtab"),
                    Extension::Uxtb => ("uxtb.w", "uxtab"),
                };
                let mut text = match rn {
                    None => format!("{plain} {}, {}", name(rd), name(rm)),
                    Some(rn) => format!("{add} {}, {}, {}", name(rd), name(rn), name(rm)),
                };
                if rotate != 0 {
                    text.push_str(&format!(", ror #{rotate}"));
                }
                text
            }
            Self::Saturating { kind, rd, rn, rm } => {
                let op = match kind {
                    Saturating::Uqadd8 => "uqadd8",
                    Saturating::Uqadd16 => "uqadd16",
                    Saturating::Uqsub8 => "uqsub8",
                    Saturating::Uqsub16 => "uqsub16",
                };
                format!("{op} {}, {}, {}", name(rd), name(rn), name(rm))
            }
            Self::ScalarSaturating { kind, rd, rn, rm } => {
                let op = match kind {
                    ScalarSaturating::Qadd => "qadd",
                    ScalarSaturating::Qdadd => "qdadd",
                    ScalarSaturating::Qsub => "qsub",
                    ScalarSaturating::Qdsub => "qdsub",
                };
                three_registers(op, rd, rn, rm)
            }
            Self::Parallel {
                mode,
                kind,
                rd,
                rn,
                rm,
            } => {
                let prefix = match mode {
                    ParallelMode::Signed => "s",
                    ParallelMode::SignedSaturating => "q",
                    ParallelMode::SignedHalving => "sh",
                    ParallelMode::Unsigned => "u",
                    ParallelMode::UnsignedSaturating => "uq",
                    ParallelMode::UnsignedHalving => "uh",
                };
                let suffix = match kind {
                    ParallelOp::Add8 => "add8",
                    ParallelOp::Add16 => "add16",
                    ParallelOp::Asx => "asx",
                    ParallelOp::Sax => "sax",
                    ParallelOp::Sub8 => "sub8",
                    ParallelOp::Sub16 => "sub16",
                };
                three_registers(&format!("{prefix}{suffix}"), rd, rn, rm)
            }
            Self::Clamp {
                rd,
                rn,
                signed,
                bits,
                halfwords,
                shift,
                amount,
            } => {
                let prefix = if signed { "s" } else { "u" };
                let lanes = if halfwords { "16" } else { "" };
                let mut text = format!("{prefix}sat{lanes} {}, #{bits}, {}", name(rd), name(rn));
                if amount != 0 {
                    text.push_str(&format!(", {} #{amount}", shift.mnemonic()));
                }
                text
            }
            Self::SelectBytes { rd, rn, rm } => three_registers("sel", rd, rn, rm),
            Self::AbsoluteDifferences { rd, rn, rm, ra } => {
                let op = if ra.is_some() { "usada8" } else { "usad8" };
                with_accumulator(three_registers(op, rd, rn, rm), ra)
            }
            Self::DspMultiply {
                kind,
                rd,
                rn,
                rm,
                ra,
            } => {
                let op = match kind {
                    DspMultiply::WordHalf { top } => {
                        let prefix = if ra.is_some() { "smlaw" } else { "smulw" };
                        format!("{prefix}{}", half_suffix(top))
                    }
                    DspMultiply::Dual { subtract, exchange } => {
                        let prefix = match (ra.is_some(), subtract) {
                            (false, false) => "smuad",
                            (false, true) => "smusd",
                            (true, false) => "smlad",
                            (true, true) => "smlsd",
                        };
                        format!("{prefix}{}", if exchange { "x" } else { "" })
                    }
                    DspMultiply::High { subtract, round } => {
                        let prefix = if subtract { "smmls" } else { "smmla" };
                        format!("{prefix}{}", if round { "r" } else { "" })
                    }
                };
                with_accumulator(three_registers(&op, rd, rn, rm), ra)
            }
            Self::Multiply { rd, rn, rm, ra } => match ra {
                None => format!("mul {}, {}, {}", name(rd), name(rn), name(rm)),
                Some(ra) => format!("mla {}, {}, {}, {}", name(rd), name(rn), name(rm), name(ra)),
            },
            Self::Mls { rd, rn, rm, ra } => {
                format!("mls {}, {}, {}, {}", name(rd), name(rn), name(rm), name(ra))
            }
            Self::SignedHalf {
                rd,
                rn,
                rm,
                ra,
                top_n,
                top_m,
            } => {
                let x = if top_n { "t" } else { "b" };
                let y = if top_m { "t" } else { "b" };
                match ra {
                    None => format!("smul{x}{y} {}, {}, {}", name(rd), name(rn), name(rm)),
                    Some(ra) => format!(
                        "smla{x}{y} {}, {}, {}, {}",
                        name(rd),
                        name(rn),
                        name(rm),
                        name(ra)
                    ),
                }
            }
            Self::SignedHigh { rd, rn, rm, round } => {
                let op = if round { "smmulr" } else { "smmul" };
                format!("{op} {}, {}, {}", name(rd), name(rn), name(rm))
            }
            Self::Long {
                kind,
                lo,
                hi,
                rn,
                rm,
            } => {
                let op = match kind {
                    LongMultiply::Smull => "smull",
                    LongMultiply::Umull => "umull",
                    LongMultiply::Smlal => "smlal",
                    LongMultiply::Umlal => "umlal",
                    LongMultiply::Umaal => "umaal",
                    LongMultiply::SignedHalf { top_n, top_m } => {
                        return format!(
                            "smlal{}{} {}, {}, {}, {}",
                            half_suffix(top_n),
                            half_suffix(top_m),
                            name(lo),
                            name(hi),
                            name(rn),
                            name(rm)
                        );
                    }
                    LongMultiply::Dual { subtract, exchange } => {
                        let op = if subtract { "smlsld" } else { "smlald" };
                        let suffix = if exchange { "x" } else { "" };
                        return format!(
                            "{op}{suffix} {}, {}, {}, {}",
                            name(lo),
                            name(hi),
                            name(rn),
                            name(rm)
                        );
                    }
                };
                format!(
                    "{op} {}, {}, {}, {}",
                    name(lo),
                    name(hi),
                    name(rn),
                    name(rm)
                )
            }
        }
    }
}

fn three_registers(op: &str, rd: u8, rn: u8, rm: u8) -> String {
    format!("{op} {}, {}, {}", name(rd), name(rn), name(rm))
}

fn with_accumulator(mut assembly: String, ra: Option<u8>) -> String {
    if let Some(ra) = ra {
        assembly.push_str(", ");
        assembly.push_str(name(ra));
    }
    assembly
}

fn half_suffix(top: bool) -> &'static str {
    if top { "t" } else { "b" }
}

fn arithmetic(
    kind: Arithmetic,
    rd: Option<u8>,
    rn: Option<u8>,
    rhs: Operand,
    flags: FlagWrite,
) -> String {
    use Arithmetic::*;
    let narrow = flags == FlagWrite::Narrow;
    let s = flags.suffix();
    let width = if narrow || matches!(kind, Adc | Sbc) && matches!(rhs, Operand::Immediate { .. }) {
        ""
    } else {
        ".w"
    };
    let Some(rd) = rd else {
        let op = match kind {
            And => "tst",
            Eor => "teq",
            Add => "cmn",
            Sub => "cmp",
            _ => unreachable!("comparison opcode checked during decoding"),
        };
        return format!("{op}{width} {}, {}", name(rn.unwrap()), rhs.assembly());
    };
    let rd = name(rd);
    let Some(rn) = rn else {
        if kind == Orr
            && let Operand::Register { rm, shift, amount } = rhs
        {
            if shift == Shift::Rrx {
                return format!("rrx{s} {rd}, {}", name(rm));
            }
            if amount != 0 {
                return format!(
                    "{}{s}{width} {rd}, {}, #{amount}",
                    shift.mnemonic(),
                    name(rm)
                );
            }
        }
        let op = if kind == Orr { "mov" } else { "mvn" };
        return format!("{op}{s}{width} {rd}, {}", rhs.assembly());
    };
    let op = match kind {
        And => "and",
        Bic => "bic",
        Orr => "orr",
        Orn => "orn",
        Eor => "eor",
        Add => "add",
        Adc => "adc",
        Sbc => "sbc",
        Sub => "sub",
        Rsb => "rsb",
    };
    if narrow && matches!(rhs, Operand::Register { .. }) {
        format!("{op}{s} {rd}, {}", rhs.assembly())
    } else {
        format!("{op}{s}{width} {rd}, {}, {}", name(rn), rhs.assembly())
    }
}
