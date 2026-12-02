//! Lane-local BW byte shuffles and full-vector word permutations are distinct.
use super::avx512_forms::{forms, masked_descriptor};
use super::{Intrinsic, Type, VectorType};
use keel_asm_ir::x86::EvexMnemonic;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X86Avx512BwPermuteKind {
    ByteShuffle,
    Align,
    HalfHigh,
    HalfLow,
    Permute,
    TwoTable,
    ShiftLeft,
    ShiftRight,
}
impl X86Avx512BwPermuteKind {
    pub const fn control_index(self) -> Option<usize> {
        match self {
            Self::Align => Some(4),
            Self::HalfHigh | Self::HalfLow => Some(3),
            Self::ShiftLeft | Self::ShiftRight => Some(1),
            _ => None,
        }
    }
    pub const fn unmasked(self) -> bool {
        matches!(self, Self::ShiftLeft | Self::ShiftRight)
    }
}
#[derive(Clone, Copy, Debug)]
pub struct X86Avx512BwPermute {
    pub name: &'static str,
    pub kind: X86Avx512BwPermuteKind,
    pub vector: VectorType,
    pub mask: Type,
    pub opcode: EvexMnemonic,
    pub params: &'static [Type],
    pub returns: &'static [Type],
}
impl Intrinsic {
    /// Pure BW shuffles require VL only for their 128- and 256-bit forms.
    pub fn x86_avx512_bw_permute(self) -> Option<X86Avx512BwPermute> {
        use X86Avx512BwPermuteKind::*;
        macro_rules! descriptor {
            ($kind:ident, $name:expr, $lane:ident, $width:literal, $opcode:ident) => {
                masked_descriptor!(
                    X86Avx512BwPermute, $kind; $name, $lane, $width, $opcode;
                    vector = (VECTOR_SHAPE, V, M);
                    match $kind {
                        ByteShuffle | Permute => &[V, M, V, V],
                        Align => &[V, M, V, V, Type::I32],
                        HalfHigh | HalfLow => &[V, M, V, Type::I32],
                        TwoTable => &[V, M, V, V, V],
                        ShiftLeft | ShiftRight => &[V, Type::I32],
                    } => &[V], mask: M,
                )
            };
        }
        forms!(self, descriptor, bw;
            I8 {
                ByteShuffle, Vpshufb, "pshufb" =>
                    [128: X86Avx512BwPshufb128, 256: X86Avx512BwPshufb256, 512: X86Avx512BwPshufb512];
                Align, Vpalignr, "palignr" =>
                    [128: X86Avx512BwPalignr128, 256: X86Avx512BwPalignr256, 512: X86Avx512BwPalignr512];
            }
            I16 {
                HalfHigh, Vpshufhw, "pshufhw" =>
                    [128: X86Avx512BwPshufhw128, 256: X86Avx512BwPshufhw256, 512: X86Avx512BwPshufhw512];
                HalfLow, Vpshuflw, "pshuflw" =>
                    [128: X86Avx512BwPshuflw128, 256: X86Avx512BwPshuflw256, 512: X86Avx512BwPshuflw512];
                Permute, Vpermw, "permw" =>
                    [128: X86Avx512BwPermw128, 256: X86Avx512BwPermw256, 512: X86Avx512BwPermw512];
                TwoTable, Vpermt2w, "permt2w" =>
                    [128: X86Avx512BwPermt2w128, 256: X86Avx512BwPermt2w256, 512: X86Avx512BwPermt2w512];
            }
            I8 {
                ShiftLeft, Vpslldq, "pslldq" => [512: X86Avx512BwPslldq512];
                ShiftRight, Vpsrldq, "psrldq" => [512: X86Avx512BwPsrldq512];
            }
        )
    }
}
