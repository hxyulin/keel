//! Packed-prefix transfers distinguish source-selection and destination masks.
use super::{Intrinsic, Type, VectorType};
use keel_asm_ir::x86::EvexMnemonic;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X86Avx512VlPackKind {
    Compress,
    Expand,
    CompressStore,
    ExpandLoad,
}
#[derive(Clone, Copy, Debug)]
pub struct X86Avx512VlPack {
    pub name: &'static str,
    pub vector: VectorType,
    pub kind: X86Avx512VlPackKind,
    pub opcode: EvexMnemonic,
    pub params: &'static [Type],
    pub returns: &'static [Type],
}
impl Intrinsic {
    /// Exact packed-prefix transfers requiring AVX512F and AVX512VL.
    pub fn x86_avx512_vl_pack(self) -> Option<X86Avx512VlPack> {
        self.x86_avx512_pack()
            .filter(|form| form.vector.bytes() < 64)
    }

    /// Exact packed-prefix transfers, including 512-bit AVX512F forms.
    pub fn x86_avx512_pack(self) -> Option<X86Avx512VlPack> {
        macro_rules! descriptor {
            ($kind:ident, $name:expr, $vector:ident, $mask:ident, $opcode:ident) => {{
                const V: Type = Type::Vector(VectorType::$vector);
                use X86Avx512VlPackKind::*;
                X86Avx512VlPack {
                    name: $name,
                    vector: VectorType::$vector,
                    kind: $kind,
                    opcode: EvexMnemonic::$opcode,
                    params: match $kind {
                        Compress | Expand => &[V, Type::$mask, V],
                        CompressStore | ExpandLoad => &[Type::Ptr, V, Type::$mask],
                    },
                    returns: match $kind {
                        CompressStore => &[],
                        _ => &[V],
                    },
                }
            }};
        }
        macro_rules! forms {
            ($(
                $stem:literal, $compress:ident, $expand:ident {
                    $(
                        $prefix:literal, $width:literal, $vector:ident, $mask:ident:
                        $reg_compress:ident, $store:ident, $reg_expand:ident, $load:ident;
                    )+
                }
            )+) => {
                Some(match self {
                    $($(
                        Self::$reg_compress => descriptor!(Compress,
                            concat!($prefix, "compress", $stem, $width), $vector, $mask, $compress),
                        Self::$store => descriptor!(CompressStore,
                            concat!($prefix, "compressstore", $stem, $width), $vector, $mask, $compress),
                        Self::$reg_expand => descriptor!(Expand,
                            concat!($prefix, "expand", $stem, $width), $vector, $mask, $expand),
                        Self::$load => descriptor!(ExpandLoad,
                            concat!($prefix, "expandload", $stem, $width), $vector, $mask, $expand),
                    )+)+
                    _ => return None,
                })
            };
        }
        forms! {
            "d", Vpcompressd, Vpexpandd {
                "x86_avx512vl_", "128", I32x4, I8:
                X86Avx512VlCompressd128, X86Avx512VlCompressStored128,
                X86Avx512VlExpandd128, X86Avx512VlExpandLoadd128;
                "x86_avx512vl_", "256", I32x8, I8:
                X86Avx512VlCompressd256, X86Avx512VlCompressStored256,
                X86Avx512VlExpandd256, X86Avx512VlExpandLoadd256;
                "x86_avx512_", "", I32x16, I16:
                X86Avx512Compressd, X86Avx512CompressStored,
                X86Avx512Expandd, X86Avx512ExpandLoadd;
            }
            "q", Vpcompressq, Vpexpandq {
                "x86_avx512vl_", "128", I64x2, I8:
                X86Avx512VlCompressq128, X86Avx512VlCompressStoreq128,
                X86Avx512VlExpandq128, X86Avx512VlExpandLoadq128;
                "x86_avx512vl_", "256", I64x4, I8:
                X86Avx512VlCompressq256, X86Avx512VlCompressStoreq256,
                X86Avx512VlExpandq256, X86Avx512VlExpandLoadq256;
                "x86_avx512_", "", I64x8, I8:
                X86Avx512Compressq, X86Avx512CompressStoreq,
                X86Avx512Expandq, X86Avx512ExpandLoadq;
            }
            "ps", Vcompressps, Vexpandps {
                "x86_avx512vl_", "128", F32x4, I8:
                X86Avx512VlCompressps128, X86Avx512VlCompressStoreps128,
                X86Avx512VlExpandps128, X86Avx512VlExpandLoadps128;
                "x86_avx512vl_", "256", F32x8, I8:
                X86Avx512VlCompressps256, X86Avx512VlCompressStoreps256,
                X86Avx512VlExpandps256, X86Avx512VlExpandLoadps256;
                "x86_avx512_", "", F32x16, I16:
                X86Avx512Compressps, X86Avx512CompressStoreps,
                X86Avx512Expandps, X86Avx512ExpandLoadps;
            }
            "pd", Vcompresspd, Vexpandpd {
                "x86_avx512vl_", "128", F64x2, I8:
                X86Avx512VlCompresspd128, X86Avx512VlCompressStorepd128,
                X86Avx512VlExpandpd128, X86Avx512VlExpandLoadpd128;
                "x86_avx512vl_", "256", F64x4, I8:
                X86Avx512VlCompresspd256, X86Avx512VlCompressStorepd256,
                X86Avx512VlExpandpd256, X86Avx512VlExpandLoadpd256;
                "x86_avx512_", "", F64x8, I8:
                X86Avx512Compresspd, X86Avx512CompressStorepd,
                X86Avx512Expandpd, X86Avx512ExpandLoadpd;
            }
        }
    }
}
