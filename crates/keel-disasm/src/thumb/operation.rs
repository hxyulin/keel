//! Typed operations shared by instruction formatting and execution.

use super::{Access, Alu, Encoding, Float, ItState, SpecialRegister, memory, reg, registers};

/// A branch predicate or the unconditional predicate allowed in an IT block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Condition {
    /// Equal.
    Eq,
    /// Not equal.
    Ne,
    /// Unsigned higher or same (carry set).
    Hs,
    /// Unsigned lower (carry clear).
    Lo,
    /// Negative.
    Mi,
    /// Nonnegative.
    Pl,
    /// Signed overflow.
    Vs,
    /// No signed overflow.
    Vc,
    /// Unsigned higher.
    Hi,
    /// Unsigned lower or same.
    Ls,
    /// Signed greater than or equal.
    Ge,
    /// Signed less than.
    Lt,
    /// Signed greater than.
    Gt,
    /// Signed less than or equal.
    Le,
    /// Always, valid only for IT.
    Al,
}

impl Condition {
    pub(super) fn decode(bits: u16) -> Option<Self> {
        [
            Self::Eq,
            Self::Ne,
            Self::Hs,
            Self::Lo,
            Self::Mi,
            Self::Pl,
            Self::Vs,
            Self::Vc,
            Self::Hi,
            Self::Ls,
            Self::Ge,
            Self::Lt,
            Self::Gt,
            Self::Le,
        ]
        .get(usize::from(bits))
        .copied()
    }

    pub(super) fn suffix(self) -> &'static str {
        match self {
            Self::Eq => "eq",
            Self::Ne => "ne",
            Self::Hs => "hs",
            Self::Lo => "lo",
            Self::Mi => "mi",
            Self::Pl => "pl",
            Self::Vs => "vs",
            Self::Vc => "vc",
            Self::Hi => "hi",
            Self::Ls => "ls",
            Self::Ge => "ge",
            Self::Lt => "lt",
            Self::Gt => "gt",
            Self::Le => "le",
            Self::Al => "al",
        }
    }
}

/// Two-register operations that update N and Z outside an IT block.
/// Shifts also update C when the low byte of the count is nonzero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Binary {
    And,
    Eor,
    Lsl,
    Lsr,
    Asr,
    Orr,
    Mul,
}

/// A byte displacement or a register containing a byte displacement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Offset {
    Immediate(u16),
    Register(u8),
}

/// The width, direction and sign extension of one memory access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transfer {
    Str,
    Strh,
    Strb,
    Ldrsb,
    Ldr,
    Ldrh,
    Ldrb,
    Ldrsh,
}

impl Transfer {
    pub(super) fn mnemonic(self) -> &'static str {
        match self {
            Self::Str => "str",
            Self::Strh => "strh",
            Self::Strb => "strb",
            Self::Ldrsb => "ldrsb",
            Self::Ldr => "ldr",
            Self::Ldrh => "ldrh",
            Self::Ldrb => "ldrb",
            Self::Ldrsh => "ldrsh",
        }
    }
}

/// Execution subset decoded by [`Instruction::operation`](super::Instruction::operation).
///
/// Registers use their architectural numbers. Direct targets are absolute byte
/// addresses with the Thumb state bit cleared. Implicit flag updates are suppressed
/// inside IT blocks. CMP always sets NZCV when its condition passes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    /// Integer arithmetic, bit manipulation and multiply-accumulate instructions.
    Alu(Alu),
    /// Indexed, multiple and exclusive memory transfers.
    Access(Access),
    /// Scalar FPv5-D16 and floating-point register transfers.
    Float(Float),
    /// Move the zero-extended immediate into Rd and update N and Z.
    Movs {
        rd: u8,
        imm: u8,
    },
    /// Add the immediate to Rd and update NZCV.
    Adds {
        rd: u8,
        imm: u8,
    },
    /// Subtract the immediate from Rd and update NZCV.
    Subs {
        rd: u8,
        imm: u8,
    },
    /// Set NZCV from Rn minus the immediate.
    Cmp {
        rn: u8,
        imm: u8,
    },
    /// Compare Rn with Rm.
    CmpReg {
        rn: u8,
        rm: u8,
    },
    /// Combine Rd and Rm and write the result to Rd.
    Binary {
        kind: Binary,
        rd: u8,
        rm: u8,
    },
    /// Sign extend the low byte.
    Sxtb {
        rd: u8,
        rm: u8,
    },
    /// Sign extend the low halfword.
    Sxth {
        rd: u8,
        rm: u8,
    },
    /// Zero extend the low byte.
    Uxtb {
        rd: u8,
        rm: u8,
    },
    /// Zero extend the low halfword.
    Uxth {
        rd: u8,
        rm: u8,
    },
    /// Add Rn and Rm into Rd and update NZCV.
    AddReg {
        rd: u8,
        rn: u8,
        rm: u8,
    },
    /// Subtract Rm from Rn into Rd and update NZCV.
    SubReg {
        rd: u8,
        rn: u8,
        rm: u8,
    },
    /// Divide signed Rn by Rm, truncating toward zero without updating flags.
    Sdiv {
        rd: u8,
        rn: u8,
        rm: u8,
    },
    /// Divide unsigned Rn by Rm without updating flags.
    Udiv {
        rd: u8,
        rn: u8,
        rm: u8,
    },
    /// Add Rm to Rd without updating flags.
    Add {
        rd: u8,
        rm: u8,
    },
    /// Copy Rm into Rd without updating flags. Rd = PC is a simple Thumb branch.
    Mov {
        rd: u8,
        rm: u8,
    },
    /// Write a zero-extended 16-bit immediate into Rd.
    Movw {
        rd: u8,
        imm: u16,
    },
    /// Replace the upper halfword of Rd.
    Movt {
        rd: u8,
        imm: u16,
    },
    /// Read or write Rt at Rn plus offset. Rn=15 means Align(PC+4, 4).
    Transfer {
        kind: Transfer,
        rt: u8,
        rn: u8,
        offset: Offset,
    },
    /// Write the resolved PC-relative address to Rd.
    Adr {
        rd: u8,
        target: u32,
    },
    /// Add an unsigned byte displacement to SP and store the result in Rd.
    AddSp {
        rd: u8,
        imm: u16,
    },
    /// Subtract a byte count from SP.
    SubSp {
        imm: u16,
    },
    /// Full descending stack save. Bit 14 selects LR.
    Push {
        mask: u16,
    },
    /// Full descending stack restore. Bit 15 selects PC.
    Pop {
        mask: u16,
    },
    /// Begin an IT block using the encoded condition sequence.
    It(ItState),
    /// Branch unconditionally when the condition is absent.
    Branch {
        condition: Option<Condition>,
        target: u32,
    },
    /// Branch and link.
    Bl {
        target: u32,
    },
    /// Branch to Rm, including its instruction-set state bit.
    Bx {
        rm: u8,
    },
    /// Branch to a Thumb address and save the return address in LR.
    Blx {
        rm: u8,
    },
    /// Branch when Rn is zero (CBZ) or nonzero (CBNZ).
    CompareBranch {
        rn: u8,
        nonzero: bool,
        target: u32,
    },
    /// Branch via an unsigned byte or halfword offset from a jump table.
    TableBranch {
        rn: u8,
        rm: u8,
        halfword: bool,
    },
    /// Change PRIMASK.
    Cps {
        disable: bool,
    },
    /// Change FAULTMASK and optionally PRIMASK.
    CpsFault {
        disable: bool,
        primask: bool,
    },
    /// Read the current architectural exception number.
    MrsIpsr {
        rd: u8,
    },
    /// Read PRIMASK or APSR.
    Mrs {
        rd: u8,
        primask: bool,
    },
    /// Write PRIMASK or APSR.NZCVQ.
    Msr {
        rn: u8,
        primask: bool,
    },
    MrsSpecial {
        rd: u8,
        reg: SpecialRegister,
    },
    /// APSR mask bit zero selects GE and bit one selects NZCVQ.
    MsrSpecial {
        rn: u8,
        reg: SpecialRegister,
        mask: u8,
    },
    /// Invalidate the local exclusive monitor.
    Clrex,
    /// Data synchronization barrier, full system.
    Dsb,
    /// Data memory barrier, full system.
    Dmb,
    /// Instruction synchronization barrier, full system.
    Isb,
    /// Send an event.
    Sev,
    /// Wait for an event.
    Wfe,
    /// Deliberately undefined instruction.
    Udf {
        imm: u8,
    },
    /// Breakpoint with the encoded comment.
    Bkpt {
        imm: u8,
    },
    /// No operation.
    Nop,
}

impl Operation {
    pub(super) fn assembly(self, encoding: Encoding) -> String {
        let register = |index: u8| reg(u16::from(index));
        let width = match encoding {
            Encoding::Narrow(_) => "",
            Encoding::Wide(_) => ".w",
        };
        match self {
            Self::Alu(op) => op.assembly(encoding),
            Self::Access(op) => op.assembly(),
            Self::Float(op) => op.assembly(),
            Self::Movs { rd, imm } => format!("movs {}, #{imm}", register(rd)),
            Self::Adds { rd, imm } => format!("adds {}, #{imm}", register(rd)),
            Self::Subs { rd, imm } => format!("subs {}, #{imm}", register(rd)),
            Self::Cmp { rn, imm } => format!("cmp {}, #{imm}", register(rn)),
            Self::CmpReg { rn, rm } => format!("cmp {}, {}", register(rn), register(rm)),
            Self::Binary { kind, rd, rm } => {
                let (rd, rm) = (register(rd), register(rm));
                let op = match kind {
                    Binary::And => "ands",
                    Binary::Eor => "eors",
                    Binary::Lsl => "lsls",
                    Binary::Lsr => "lsrs",
                    Binary::Asr => "asrs",
                    Binary::Orr => "orrs",
                    Binary::Mul => return format!("muls {rd}, {rm}, {rd}"),
                };
                format!("{op} {rd}, {rm}")
            }
            Self::Sxtb { rd, rm } => format!("sxtb {}, {}", register(rd), register(rm)),
            Self::Sxth { rd, rm } => format!("sxth {}, {}", register(rd), register(rm)),
            Self::Uxtb { rd, rm } => format!("uxtb {}, {}", register(rd), register(rm)),
            Self::Uxth { rd, rm } => format!("uxth {}, {}", register(rd), register(rm)),
            Self::AddReg { rd, rn, rm } => {
                format!("adds {}, {}, {}", register(rd), register(rn), register(rm))
            }
            Self::SubReg { rd, rn, rm } => {
                format!("subs {}, {}, {}", register(rd), register(rn), register(rm))
            }
            Self::Sdiv { rd, rn, rm } => {
                format!("sdiv {}, {}, {}", register(rd), register(rn), register(rm))
            }
            Self::Udiv { rd, rn, rm } => {
                format!("udiv {}, {}, {}", register(rd), register(rn), register(rm))
            }
            Self::Add { rd, rm } => format!("add {}, {}", register(rd), register(rm)),
            Self::Mov { rd, rm } => format!("mov {}, {}", register(rd), register(rm)),
            Self::Movw { rd, imm } => format!("movw {}, #{imm}", register(rd)),
            Self::Movt { rd, imm } => format!("movt {}, #{imm}", register(rd)),
            Self::Transfer {
                kind,
                rt,
                rn,
                offset,
            } => {
                let address = match offset {
                    Offset::Immediate(imm) => memory(rn.into(), imm.into()),
                    Offset::Register(rm) => format!("[{}, {}]", register(rn), register(rm)),
                };
                format!("{} {}, {address}", kind.mnemonic(), register(rt))
            }
            Self::Adr { rd, target } => format!("adr {}, 0x{target:x}", register(rd)),
            Self::AddSp { rd: 13, imm } => format!("add sp, #{imm}"),
            Self::AddSp { rd, imm } => format!("add {}, sp, #{imm}", register(rd)),
            Self::SubSp { imm } => format!("sub sp, #{imm}"),
            Self::Push { mask } => format!("push {}", registers(mask)),
            Self::Pop { mask } => format!("pop {}", registers(mask)),
            Self::It(state) => state.mnemonic(),
            Self::Branch { condition, target } => {
                let suffix = condition.map_or("", Condition::suffix);
                format!("b{suffix}{width} 0x{target:x}")
            }
            Self::Bl { target } => format!("bl 0x{target:x}"),
            Self::Bx { rm } => format!("bx {}", register(rm)),
            Self::Blx { rm } => format!("blx {}", register(rm)),
            Self::CompareBranch {
                rn,
                nonzero,
                target,
            } => {
                let name = if nonzero { "cbnz" } else { "cbz" };
                format!("{name} {}, 0x{target:x}", register(rn))
            }
            Self::TableBranch { rn, rm, halfword } => {
                let (rn, rm) = (register(rn), register(rm));
                if halfword {
                    format!("tbh [{rn}, {rm}, lsl #1]")
                } else {
                    format!("tbb [{rn}, {rm}]")
                }
            }
            Self::Cps { disable } => if disable { "cpsid i" } else { "cpsie i" }.into(),
            Self::CpsFault { disable, primask } => {
                let op = if disable { "cpsid" } else { "cpsie" };
                let masks = if primask { "if" } else { "f" };
                format!("{op} {masks}")
            }
            Self::MrsIpsr { rd } => format!("mrs {}, ipsr", register(rd)),
            Self::Mrs { rd, primask } => {
                let src = if primask { "primask" } else { "apsr" };
                format!("mrs {}, {src}", register(rd))
            }
            Self::Msr { rn, primask } => {
                let dst = if primask { "primask" } else { "apsr_nzcvq" };
                format!("msr {dst}, {}", register(rn))
            }
            Self::MrsSpecial { rd, reg } => format!("mrs {}, {}", register(rd), reg.name()),
            Self::MsrSpecial { rn, reg, mask } => {
                let suffix = if reg.includes_apsr() {
                    match mask {
                        1 => "_g",
                        2 => "_nzcvq",
                        _ => "_nzcvqg",
                    }
                } else {
                    ""
                };
                format!("msr {}{suffix}, {}", reg.name(), register(rn))
            }
            Self::Clrex => "clrex".into(),
            Self::Dsb => "dsb sy".into(),
            Self::Dmb => "dmb sy".into(),
            Self::Isb => "isb sy".into(),
            Self::Sev => format!("sev{width}"),
            Self::Wfe => format!("wfe{width}"),
            Self::Udf { imm } => format!("udf #{imm}"),
            Self::Bkpt { imm } => format!("bkpt #{imm}"),
            Self::Nop => format!("nop{width}"),
        }
    }
}
