//! Shared generated x86 instruction forms. Compiler semantics are separate.
mod condition_codes;
mod features;
pub use condition_codes::{condition_code_name, isa_condition_code_name, parse_condition_code};
mod evex_forms;
mod generated;
mod mnemonic_index;
pub use evex_forms::EVEX_FORMS;
mod register_names;
pub(super) use features::{feature_policy, opcode_features};
pub use register_names::register_name;
pub(super) mod fixed;
/// Public width-specific spellings derived from the fixed adapter schema.
pub use fixed::fixed_width_mnemonic;
pub(super) mod v2;
mod v3;
mod vex_aliases;
pub use generated::FORMS;
pub use v3::{V3_FORMS, forms as v3_forms, has_vsib as v3_has_vsib};
pub(super) use vex_aliases::vex_alias;

use super::{Register, RegisterClass};

/// Imported ISA operand kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum OperandKind {
    Abs,
    Agen,
    AgenNoRel,
    Bnd,
    Cr,
    Dr,
    Fpr,
    Gpr8,
    Gpr16,
    Gpr32,
    Gpr64,
    Gpr16_32_32,
    Gpr16_32_64,
    Gpr32_32_64,
    GprAsz,
    Imm,
    ImplicitImm1,
    ImplicitReg,
    Mask,
    Mem,
    MemVsibX,
    MemVsibY,
    MemVsibZ,
    Mib,
    Mmx,
    Moffs,
    Rel,
    Sreg,
    Tmm,
    Xmm,
    Ymm,
    Zmm,
}

impl OperandKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Abs => "abs",
            Self::Agen => "agen",
            Self::AgenNoRel => "agen_norel",
            Self::Bnd => "bnd",
            Self::Cr => "cr",
            Self::Dr => "dr",
            Self::Fpr => "fpr",
            Self::Gpr8 => "gpr8",
            Self::Gpr16 => "gpr16",
            Self::Gpr32 => "gpr32",
            Self::Gpr64 => "gpr64",
            Self::Gpr16_32_32 => "gpr16_32_32",
            Self::Gpr16_32_64 => "gpr16_32_64",
            Self::Gpr32_32_64 => "gpr32_32_64",
            Self::GprAsz => "gpr_asz",
            Self::Imm => "imm",
            Self::ImplicitImm1 => "implicit_imm1",
            Self::ImplicitReg => "implicit_reg",
            Self::Mask => "mask",
            Self::Mem => "mem",
            Self::MemVsibX => "mem_vsibx",
            Self::MemVsibY => "mem_vsiby",
            Self::MemVsibZ => "mem_vsibz",
            Self::Mib => "mib",
            Self::Mmx => "mmx",
            Self::Moffs => "moffs",
            Self::Rel => "rel",
            Self::Sreg => "sreg",
            Self::Tmm => "tmm",
            Self::Xmm => "xmm",
            Self::Ymm => "ymm",
            Self::Zmm => "zmm",
        }
    }

    pub const fn is_gpr(self) -> bool {
        matches!(
            self,
            Self::Gpr8
                | Self::Gpr16
                | Self::Gpr32
                | Self::Gpr64
                | Self::Gpr16_32_32
                | Self::Gpr16_32_64
                | Self::Gpr32_32_64
                | Self::GprAsz
        )
    }

    pub const fn register_class(self) -> Option<RegisterClass> {
        Some(match self {
            Self::Gpr8
            | Self::Gpr16
            | Self::Gpr32
            | Self::Gpr64
            | Self::Gpr16_32_32
            | Self::Gpr16_32_64
            | Self::Gpr32_32_64
            | Self::GprAsz => RegisterClass::Gpr,
            Self::Xmm => RegisterClass::Xmm,
            Self::Mmx => RegisterClass::Mmx,
            Self::Ymm => RegisterClass::Ymm,
            Self::Fpr => RegisterClass::X87,
            Self::Sreg => RegisterClass::Segment,
            Self::Cr => RegisterClass::Control,
            Self::Dr => RegisterClass::Debug,
            Self::Zmm => RegisterClass::Zmm,
            Self::Mask => RegisterClass::Mask,
            Self::Tmm => RegisterClass::Tile,
            _ => return None,
        })
    }
}

/// Imported ISA operand encoding location.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum OperandEncoding {
    None,
    Disp16_32_64,
    Is4,
    Jimm8,
    Jimm16_32_32,
    Jimm32,
    Jimm64,
    Mask,
    ModrmReg,
    ModrmRm,
    NdsNdd,
    Opcode,
    Simm8,
    Simm16_32_32,
    Simm16_32_64,
    Uimm8,
    Uimm16,
}

impl OperandEncoding {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Disp16_32_64 => "disp16_32_64",
            Self::Is4 => "is4",
            Self::Jimm8 => "jimm8",
            Self::Jimm16_32_32 => "jimm16_32_32",
            Self::Jimm32 => "jimm32",
            Self::Jimm64 => "jimm64",
            Self::Mask => "mask",
            Self::ModrmReg => "modrm_reg",
            Self::ModrmRm => "modrm_rm",
            Self::NdsNdd => "ndsndd",
            Self::Opcode => "opcode",
            Self::Simm8 => "simm8",
            Self::Simm16_32_32 => "simm16_32_32",
            Self::Simm16_32_64 => "simm16_32_64",
            Self::Uimm8 => "uimm8",
            Self::Uimm16 => "uimm16",
        }
    }

    pub const fn is_signed_imm(self) -> bool {
        matches!(self, Self::Simm8 | Self::Simm16_32_32 | Self::Simm16_32_64)
    }
}

/// Imported implicit register selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ImplicitRegister {
    None,
    Al,
    Ax,
    Eax,
    Rax,
    Cl,
    Ecx,
    Rcx,
    Dx,
    Edx,
    Rdx,
    OszAx,
    AszAx,
    St0,
    Fs,
    Gs,
}

impl ImplicitRegister {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Al => "al",
            Self::Ax => "ax",
            Self::Eax => "eax",
            Self::Rax => "rax",
            Self::Cl => "cl",
            Self::Ecx => "ecx",
            Self::Rcx => "rcx",
            Self::Dx => "dx",
            Self::Edx => "edx",
            Self::Rdx => "rdx",
            Self::OszAx => "osz_ax",
            Self::AszAx => "asz_ax",
            Self::St0 => "st0",
            Self::Fs => "fs",
            Self::Gs => "gs",
        }
    }

    #[inline]
    pub const fn matches(self, r: Register, size: u16, address: u16) -> bool {
        match self {
            Self::None => false,
            Self::Al => {
                matches!(r.class, RegisterClass::Gpr)
                    && r.number == 0
                    && r.width == 8
                    && !r.high_byte
            }
            Self::Ax => {
                matches!(r.class, RegisterClass::Gpr)
                    && r.number == 0
                    && r.width == 16
                    && !r.high_byte
            }
            Self::Eax => {
                matches!(r.class, RegisterClass::Gpr)
                    && r.number == 0
                    && r.width == 32
                    && !r.high_byte
            }
            Self::Rax => {
                matches!(r.class, RegisterClass::Gpr)
                    && r.number == 0
                    && r.width == 64
                    && !r.high_byte
            }
            Self::Cl => {
                matches!(r.class, RegisterClass::Gpr)
                    && r.number == 1
                    && r.width == 8
                    && !r.high_byte
            }
            Self::Ecx => {
                matches!(r.class, RegisterClass::Gpr)
                    && r.number == 1
                    && r.width == 32
                    && !r.high_byte
            }
            Self::Rcx => {
                matches!(r.class, RegisterClass::Gpr)
                    && r.number == 1
                    && r.width == 64
                    && !r.high_byte
            }
            Self::Dx => {
                matches!(r.class, RegisterClass::Gpr)
                    && r.number == 2
                    && r.width == 16
                    && !r.high_byte
            }
            Self::Edx => {
                matches!(r.class, RegisterClass::Gpr)
                    && r.number == 2
                    && r.width == 32
                    && !r.high_byte
            }
            Self::Rdx => {
                matches!(r.class, RegisterClass::Gpr)
                    && r.number == 2
                    && r.width == 64
                    && !r.high_byte
            }
            Self::OszAx => {
                matches!(r.class, RegisterClass::Gpr)
                    && r.number == 0
                    && r.width == size
                    && !r.high_byte
            }
            Self::AszAx => {
                matches!(r.class, RegisterClass::Gpr)
                    && r.number == 0
                    && r.width == address
                    && !r.high_byte
            }
            Self::St0 => matches!(r.class, RegisterClass::X87) && r.number == 0,
            Self::Fs => matches!(r.class, RegisterClass::Segment) && r.number == 4,
            Self::Gs => matches!(r.class, RegisterClass::Segment) && r.number == 5,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct IsaOperand {
    pub kind: OperandKind,
    pub encoding: OperandEncoding,
    pub register: ImplicitRegister,
    /// Encoded memory/immediate widths in bytes for operand sizes 16/32/64.
    pub widths: [u16; 3],
}
impl IsaOperand {
    #[inline]
    pub const fn bytes(self, size: u16) -> u16 {
        self.widths[match size {
            16 => 0,
            64 => 2,
            _ => 1,
        }]
    }

    /// General-purpose register width for these operand and address sizes.
    #[inline]
    pub const fn gpr_width(self, size: u16, address: u16) -> Option<u16> {
        Some(match self.kind {
            OperandKind::Gpr8 => 8,
            OperandKind::Gpr16 => 16,
            OperandKind::Gpr32 => 32,
            OperandKind::Gpr64 => 64,
            OperandKind::Gpr16_32_64 => size,
            OperandKind::Gpr32_32_64 if size == 64 => 64,
            OperandKind::Gpr16_32_32 if size == 16 => 16,
            OperandKind::Gpr32_32_64 | OperandKind::Gpr16_32_32 => 32,
            OperandKind::GprAsz => address,
            _ => return None,
        })
    }

    /// Register class of a vector index in a VSIB memory operand.
    #[inline]
    pub const fn vsib_index_class(self) -> Option<RegisterClass> {
        match self.kind {
            OperandKind::MemVsibX => Some(RegisterClass::Xmm),
            OperandKind::MemVsibY => Some(RegisterClass::Ymm),
            OperandKind::MemVsibZ => Some(RegisterClass::Zmm),
            _ => None,
        }
    }

    /// ISA register kind of a vector index in a VSIB memory operand.
    #[inline]
    pub const fn vsib_index_kind(self) -> Option<&'static str> {
        match self.kind {
            OperandKind::MemVsibX => Some("xmm"),
            OperandKind::MemVsibY => Some("ymm"),
            OperandKind::MemVsibZ => Some("zmm"),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct IsaForm {
    pub mnemonic: &'static str,
    pub vex: bool,
    pub map: u8,
    pub byte: u8,
    /// -1 means ignored, -2 means any except F3, otherwise the required prefix.
    pub prefix: i16,
    pub sizes: u8,
    pub addresses: u8,
    pub osz: OperandSizeRule,
    pub mod_mask: u8,
    pub reg_mask: u8,
    pub rm_mask: u8,
    pub w: i8,
    pub b: i8,
    pub vector: u16,
    /// REX2 policy: -1 forbids, 0 permits, 1 requires the prefix.
    pub rex2: i8,
    pub lock: bool,
    pub rep: bool,
    pub repne: bool,
    pub gather: bool,
    pub ignore_mod: bool,
    pub far: bool,
    pub decode: bool,
    pub group1: i8,
    pub operands: &'static [IsaOperand],
    pub isa: &'static str,
    pub extension: &'static str,
    /// Upstream's explicit privilege metadata, when present. Absence is unknown.
    pub cpl: Option<u8>,
}

/// Imported rules for interpreting operand-size prefixes in long mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperandSizeRule {
    /// Use the normal 16/32/64-bit prefix selection.
    Default,
    /// The instruction operates on bytes regardless of operand-size prefixes.
    Byte,
    /// Default to 64 bits, with a 16-bit operand-size override.
    Default64,
    /// Always use 64-bit operands.
    Force64,
    /// The imported long-mode rule selects 64-bit operands.
    Force32Or64,
    /// REX.W selects 64 bits; otherwise use 32 bits, ignoring 66.
    Force32OrRexW,
    /// Ignore 66 and select 32 or 64 bits through REX.W.
    Ignore66,
    /// Use normal prefix selection; separate form filters constrain REX.W.
    RexW32,
}

impl IsaForm {
    pub fn allows_size(self, bits: u16) -> bool {
        self.sizes
            & match bits {
                16 => 1,
                8 | 32 => 2,
                64 => 4,
                _ => 0,
            }
            != 0
    }
    /// Effective operand size after interpreting legacy 66 and REX.W.
    pub fn operand_size(self, p66: bool, w: bool) -> u16 {
        match self.osz {
            OperandSizeRule::Byte => 8,
            OperandSizeRule::Force64 | OperandSizeRule::Force32Or64 => 64,
            OperandSizeRule::Default64 => {
                if p66 {
                    16
                } else {
                    64
                }
            }
            OperandSizeRule::Ignore66 | OperandSizeRule::Force32OrRexW => {
                if w {
                    64
                } else {
                    32
                }
            }
            OperandSizeRule::Default | OperandSizeRule::RexW32 => {
                if w {
                    64
                } else if p66 && self.prefix != 0x66 {
                    16
                } else {
                    32
                }
            }
        }
    }
    pub fn opcode(self) -> ([u8; 3], usize) {
        match self.map {
            0 => ([self.byte, 0, 0], 1),
            1 => ([0x0f, self.byte, 0], 2),
            2 => ([0x0f, 0x38, self.byte], 3),
            3 => ([0x0f, 0x3a, self.byte], 3),
            _ => unreachable!(),
        }
    }
}

pub fn forms(mnemonic: &str) -> &'static [IsaForm] {
    mnemonic_index::forms(mnemonic)
}

pub fn decode_forms(vex: bool, map: u8, byte: u8) -> impl Iterator<Item = &'static IsaForm> {
    let indices = if map < 4 {
        let (start, end) = generated::DECODE_RANGES
            [usize::from(vex) * 1024 + usize::from(map) * 256 + usize::from(byte)];
        &generated::DECODE_ORDER[usize::from(start)..usize::from(end)]
    } else {
        &[]
    };
    indices.iter().map(|index| &FORMS[usize::from(*index)])
}

pub fn evex_decode_forms(
    map: u8,
    byte: u8,
) -> impl Iterator<Item = &'static super::evex::EvexForm> {
    let indices = if map < 4 {
        let (start, end) = evex_forms::DECODE_RANGES[usize::from(map) * 256 + usize::from(byte)];
        &evex_forms::DECODE_ORDER[usize::from(start)..usize::from(end)]
    } else {
        &[]
    };
    indices.iter().map(|n| &EVEX_FORMS[usize::from(*n)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isa_operand_layout_and_implicit_register_matching() {
        assert_eq!(std::mem::size_of::<IsaOperand>(), 10);
        let registers = [
            "al", "ah", "cl", "ax", "dx", "eax", "ecx", "edx", "rax", "rcx", "rdx", "rbx", "r8",
            "fs", "gs", "es", "st", "xmm0",
        ];
        let implicits = [
            ImplicitRegister::None,
            ImplicitRegister::Al,
            ImplicitRegister::Ax,
            ImplicitRegister::Eax,
            ImplicitRegister::Rax,
            ImplicitRegister::Cl,
            ImplicitRegister::Ecx,
            ImplicitRegister::Rcx,
            ImplicitRegister::Dx,
            ImplicitRegister::Edx,
            ImplicitRegister::Rdx,
            ImplicitRegister::OszAx,
            ImplicitRegister::AszAx,
            ImplicitRegister::St0,
            ImplicitRegister::Fs,
            ImplicitRegister::Gs,
        ];
        for reg_name in registers {
            let r = Register::parse(reg_name).unwrap();
            let rendered = r.to_string();
            for implicit in implicits {
                for size in [8u16, 16, 32, 64] {
                    for address in [32u16, 64] {
                        let expected = match implicit {
                            ImplicitRegister::None => false,
                            ImplicitRegister::St0 => r.class == RegisterClass::X87 && r.number == 0,
                            ImplicitRegister::OszAx => {
                                rendered
                                    == Register {
                                        class: RegisterClass::Gpr,
                                        number: 0,
                                        width: size,
                                        high_byte: false,
                                    }
                                    .to_string()
                            }
                            ImplicitRegister::AszAx => {
                                rendered
                                    == Register {
                                        class: RegisterClass::Gpr,
                                        number: 0,
                                        width: address,
                                        high_byte: false,
                                    }
                                    .to_string()
                            }
                            other => rendered == other.as_str(),
                        };
                        assert_eq!(
                            implicit.matches(r, size, address),
                            expected,
                            "implicit={implicit:?}, reg={reg_name}, size={size}, address={address}"
                        );
                    }
                }
            }
        }
    }
}
