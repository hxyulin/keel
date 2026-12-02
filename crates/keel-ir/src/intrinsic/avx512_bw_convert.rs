//! Byte/word conversion width, produced lanes and memory footprint are distinct.
use super::avx512_forms::{form_name, masked_shape};
use super::*;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X86Avx512BwConvertKind {
    Widen,
    WidenLoad,
    Narrow,
    NarrowStore,
}
#[derive(Clone, Copy, Debug)]
pub struct X86Avx512BwConvert {
    pub name: &'static str,
    pub kind: X86Avx512BwConvertKind,
    pub encoded_bits: u16,
    pub byte: VectorType,
    pub word: VectorType,
    pub mask: Type,
    pub memory_bytes: u16,
    pub opcode: EvexMnemonic,
    pub params: &'static [Type],
    pub returns: &'static [Type],
}
impl Intrinsic {
    pub fn x86_avx512_bw_convert(self) -> Option<X86Avx512BwConvert> {
        macro_rules! descriptor {
            ($kind:ident, $name:expr, $width:literal, $opcode:ident) => {{
                // The narrow operand uses half the encoded width and at least one XMM.
                const BYTES: VectorType = if $width == 512 {
                    VectorType::I8x32
                } else {
                    VectorType::I8x16
                };
                const WORDS: (VectorType, Type) = masked_shape($width, Type::I16);
                const B: Type = Type::Vector(BYTES);
                const W: Type = Type::Vector(WORDS.0);
                const M: Type = WORDS.1;
                use X86Avx512BwConvertKind::*;
                X86Avx512BwConvert {
                    name: $name,
                    kind: $kind,
                    encoded_bits: $width,
                    byte: BYTES,
                    word: WORDS.0,
                    mask: M,
                    memory_bytes: $width / 16,
                    opcode: EvexMnemonic::$opcode,
                    params: match $kind {
                        Widen => &[W, M, B],
                        WidenLoad => &[Type::Ptr, W, M],
                        Narrow => &[B, M, W],
                        NarrowStore => &[Type::Ptr, W, M],
                    },
                    returns: match $kind {
                        Widen | WidenLoad => &[W],
                        Narrow => &[B],
                        NarrowStore => &[],
                    },
                }
            }};
        }
        macro_rules! forms {
            (
                $($reg:ident, $memory:ident, $opcode:ident, $stem:literal, $suffix:literal => [
                    ($reg128:ident, $mem128:ident),
                    ($reg256:ident, $mem256:ident),
                    ($reg512:ident, $mem512:ident),
                ],)+
            ) => {
                Some(match self {
                    $(
                        Self::$reg128 => descriptor!($reg, form_name!(bw, $stem, 128), 128, $opcode),
                        Self::$mem128 => descriptor!($memory, concat!("x86_avx512bw_", $stem, $suffix, "128"), 128, $opcode),
                        Self::$reg256 => descriptor!($reg, form_name!(bw, $stem, 256), 256, $opcode),
                        Self::$mem256 => descriptor!($memory, concat!("x86_avx512bw_", $stem, $suffix, "256"), 256, $opcode),
                        Self::$reg512 => descriptor!($reg, form_name!(bw, $stem, 512), 512, $opcode),
                        Self::$mem512 => descriptor!($memory, concat!("x86_avx512bw_", $stem, $suffix, "512"), 512, $opcode),
                    )+
                    _ => return None,
                })
            };
        }
        forms! {
            Widen, WidenLoad, Vpmovsxbw, "pmovsxbw", "load" => [
                (X86Avx512BwPmovsxbw128, X86Avx512BwPmovsxbwLoad128),
                (X86Avx512BwPmovsxbw256, X86Avx512BwPmovsxbwLoad256),
                (X86Avx512BwPmovsxbw512, X86Avx512BwPmovsxbwLoad512),
            ],
            Widen, WidenLoad, Vpmovzxbw, "pmovzxbw", "load" => [
                (X86Avx512BwPmovzxbw128, X86Avx512BwPmovzxbwLoad128),
                (X86Avx512BwPmovzxbw256, X86Avx512BwPmovzxbwLoad256),
                (X86Avx512BwPmovzxbw512, X86Avx512BwPmovzxbwLoad512),
            ],
            Narrow, NarrowStore, Vpmovwb, "pmovwb", "store" => [
                (X86Avx512BwPmovwb128, X86Avx512BwPmovwbStore128),
                (X86Avx512BwPmovwb256, X86Avx512BwPmovwbStore256),
                (X86Avx512BwPmovwb512, X86Avx512BwPmovwbStore512),
            ],
            Narrow, NarrowStore, Vpmovswb, "pmovswb", "store" => [
                (X86Avx512BwPmovswb128, X86Avx512BwPmovswbStore128),
                (X86Avx512BwPmovswb256, X86Avx512BwPmovswbStore256),
                (X86Avx512BwPmovswb512, X86Avx512BwPmovswbStore512),
            ],
            Narrow, NarrowStore, Vpmovuswb, "pmovuswb", "store" => [
                (X86Avx512BwPmovuswb128, X86Avx512BwPmovuswbStore128),
                (X86Avx512BwPmovuswb256, X86Avx512BwPmovuswbStore256),
                (X86Avx512BwPmovuswb512, X86Avx512BwPmovuswbStore512),
            ],
        }
    }
}
