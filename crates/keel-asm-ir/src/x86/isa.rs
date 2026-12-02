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
pub use generated::FORMS;
pub use v3::V3_FORMS;

#[derive(Clone, Copy, Debug)]
pub struct IsaOperand {
    pub kind: &'static str,
    pub encoding: &'static str,
    pub register: &'static str,
    /// Encoded memory/immediate widths in bytes for operand sizes 16/32/64.
    pub widths: [u16; 3],
}
impl IsaOperand {
    pub fn bytes(self, size: u16) -> u16 {
        self.widths[match size {
            16 => 0,
            64 => 2,
            _ => 1,
        }]
    }

    /// General-purpose register width for these operand and address sizes.
    pub fn gpr_width(self, size: u16, address: u16) -> Option<u16> {
        Some(match self.kind {
            "gpr8" => 8,
            "gpr16" => 16,
            "gpr32" => 32,
            "gpr64" => 64,
            "gpr16_32_64" => size,
            "gpr32_32_64" if size == 64 => 64,
            "gpr16_32_32" if size == 16 => 16,
            "gpr32_32_64" | "gpr16_32_32" => 32,
            "gpr_asz" => address,
            _ => return None,
        })
    }

    /// ISA register kind of a vector index in a VSIB memory operand.
    pub fn vsib_index_kind(self) -> Option<&'static str> {
        match self.kind {
            "mem_vsibx" => Some("xmm"),
            "mem_vsiby" => Some("ymm"),
            "mem_vsibz" => Some("zmm"),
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
