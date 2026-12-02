//! Packed VSIB forms retain explicit encoded width and short-result semantics.
use super::{Intrinsic, Type, VectorType};
use keel_asm_ir::x86::EvexMnemonic;
#[derive(Clone, Copy, Debug)]
pub struct X86Avx512VlIndexed {
    pub name: &'static str,
    pub opcode: EvexMnemonic,
    pub encoded_bits: u16,
    pub index: VectorType,
    pub data: VectorType,
    pub active_lanes: u8,
    pub scatter: bool,
    pub params: &'static [Type],
    pub returns: &'static [Type],
}
impl Intrinsic {
    /// AVX512F plus AVX512VL signed-index memory operation with a scalar mask.
    pub fn x86_avx512_vl_indexed(self) -> Option<X86Avx512VlIndexed> {
        self.x86_avx512_indexed()
            .filter(|form| form.encoded_bits < 512)
    }

    /// Signed-index memory operations with scalar masks and exact VSIB widths.
    pub fn x86_avx512_indexed(self) -> Option<X86Avx512VlIndexed> {
        macro_rules! descriptor {
            ($name:expr, $opcode:ident, $index:ident, $data:ident, $mask:ident, $scatter:literal) => {{
                const D: Type = Type::Vector(VectorType::$data);
                let index = VectorType::$index;
                let data = VectorType::$data;
                X86Avx512VlIndexed {
                    name: $name,
                    opcode: EvexMnemonic::$opcode,
                    encoded_bits: (index.bytes().max(data.bytes()) * 8) as u16,
                    index,
                    data,
                    active_lanes: index.lanes().min(data.lanes()),
                    scatter: $scatter,
                    params: &[
                        Type::Ptr,
                        Type::Vector(VectorType::$index),
                        D,
                        Type::$mask,
                        Type::I32,
                    ],
                    returns: if $scatter { &[] } else { &[D] },
                }
            }};
        }
        macro_rules! forms {
            ($(
                ($gather:ident, $gname:literal), ($scatter:ident, $sname:literal) {
                    $(
                        $prefix:literal, $width:literal, $index:ident, $data:ident, $mask:ident:
                        $gid:ident, $sid:ident;
                    )+
                }
            )+) => {
                Some(match self {
                    $($(
                        Self::$gid => descriptor!(concat!($prefix, $gname, $width),
                            $gather, $index, $data, $mask, false),
                        Self::$sid => descriptor!(concat!($prefix, $sname, $width),
                            $scatter, $index, $data, $mask, true),
                    )+)+
                    _ => return None,
                })
            };
        }
        forms! {
            (Vpgatherdd, "vpgatherdd"), (Vpscatterdd, "vpscatterdd") {
                "x86_avx512vl_", "128", I32x4, I32x4, I8: X86Avx512VlVpgatherdd128, X86Avx512VlVpscatterdd128;
                "x86_avx512vl_", "256", I32x8, I32x8, I8: X86Avx512VlVpgatherdd256, X86Avx512VlVpscatterdd256;
                "x86_avx512_", "", I32x16, I32x16, I16: X86Avx512Vpgatherdd, X86Avx512Vpscatterdd;
            }
            (Vgatherdps, "vgatherdps"), (Vscatterdps, "vscatterdps") {
                "x86_avx512vl_", "128", I32x4, F32x4, I8: X86Avx512VlVgatherdps128, X86Avx512VlVscatterdps128;
                "x86_avx512vl_", "256", I32x8, F32x8, I8: X86Avx512VlVgatherdps256, X86Avx512VlVscatterdps256;
                "x86_avx512_", "", I32x16, F32x16, I16: X86Avx512Vgatherdps, X86Avx512Vscatterdps;
            }
            (Vpgatherdq, "vpgatherdq"), (Vpscatterdq, "vpscatterdq") {
                "x86_avx512vl_", "128", I32x4, I64x2, I8: X86Avx512VlVpgatherdq128, X86Avx512VlVpscatterdq128;
                "x86_avx512vl_", "256", I32x4, I64x4, I8: X86Avx512VlVpgatherdq256, X86Avx512VlVpscatterdq256;
                "x86_avx512_", "", I32x8, I64x8, I8: X86Avx512Vpgatherdq, X86Avx512Vpscatterdq;
            }
            (Vgatherdpd, "vgatherdpd"), (Vscatterdpd, "vscatterdpd") {
                "x86_avx512vl_", "128", I32x4, F64x2, I8: X86Avx512VlVgatherdpd128, X86Avx512VlVscatterdpd128;
                "x86_avx512vl_", "256", I32x4, F64x4, I8: X86Avx512VlVgatherdpd256, X86Avx512VlVscatterdpd256;
                "x86_avx512_", "", I32x8, F64x8, I8: X86Avx512Vgatherdpd, X86Avx512Vscatterdpd;
            }
            (Vpgatherqd, "vpgatherqd"), (Vpscatterqd, "vpscatterqd") {
                "x86_avx512vl_", "128", I64x2, I32x4, I8: X86Avx512VlVpgatherqd128, X86Avx512VlVpscatterqd128;
                "x86_avx512vl_", "256", I64x4, I32x4, I8: X86Avx512VlVpgatherqd256, X86Avx512VlVpscatterqd256;
                "x86_avx512_", "", I64x8, I32x8, I8: X86Avx512Vpgatherqd, X86Avx512Vpscatterqd;
            }
            (Vgatherqps, "vgatherqps"), (Vscatterqps, "vscatterqps") {
                "x86_avx512vl_", "128", I64x2, F32x4, I8: X86Avx512VlVgatherqps128, X86Avx512VlVscatterqps128;
                "x86_avx512vl_", "256", I64x4, F32x4, I8: X86Avx512VlVgatherqps256, X86Avx512VlVscatterqps256;
                "x86_avx512_", "", I64x8, F32x8, I8: X86Avx512Vgatherqps, X86Avx512Vscatterqps;
            }
            (Vpgatherqq, "vpgatherqq"), (Vpscatterqq, "vpscatterqq") {
                "x86_avx512vl_", "128", I64x2, I64x2, I8: X86Avx512VlVpgatherqq128, X86Avx512VlVpscatterqq128;
                "x86_avx512vl_", "256", I64x4, I64x4, I8: X86Avx512VlVpgatherqq256, X86Avx512VlVpscatterqq256;
                "x86_avx512_", "", I64x8, I64x8, I8: X86Avx512Vpgatherqq, X86Avx512Vpscatterqq;
            }
            (Vgatherqpd, "vgatherqpd"), (Vscatterqpd, "vscatterqpd") {
                "x86_avx512vl_", "128", I64x2, F64x2, I8: X86Avx512VlVgatherqpd128, X86Avx512VlVscatterqpd128;
                "x86_avx512vl_", "256", I64x4, F64x4, I8: X86Avx512VlVgatherqpd256, X86Avx512VlVscatterqpd256;
                "x86_avx512_", "", I64x8, F64x8, I8: X86Avx512Vgatherqpd, X86Avx512Vscatterqpd;
            }
        }
    }
}
