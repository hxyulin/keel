//! Legal packed VL permutation forms retain independent merge and index types.
use super::avx512_forms::{forms, masked_descriptor};
use super::{Intrinsic, Type, VectorType, X86Avx512PermuteKind};
use keel_asm_ir::x86::EvexMnemonic;
#[derive(Clone, Copy, Debug)]
pub struct X86Avx512VlPermute {
    pub name: &'static str,
    pub opcode: EvexMnemonic,
    pub kind: X86Avx512PermuteKind,
    pub vector: VectorType,
    pub params: &'static [Type],
    pub returns: &'static [Type],
}
impl Intrinsic {
    /// Legal AVX512F plus AVX512VL register permutations at their exact widths.
    pub fn x86_avx512_vl_permute(self) -> Option<X86Avx512VlPermute> {
        self.avx512_permute_form()
            .filter(|form| form.vector.bytes() < 64)
    }

    pub(super) fn avx512_permute_form(self) -> Option<X86Avx512VlPermute> {
        use X86Avx512PermuteKind::*;
        macro_rules! descriptor {
            ($kind:ident, $name:expr, $lane:ident, $width:literal, $opcode:ident) => {
                masked_descriptor!(
                    X86Avx512VlPermute, $kind; $name, $lane, $width, $opcode;
                    vector = (VECTOR_SHAPE, V, M);
                    {
                        const I: Type = Type::Vector(VECTOR_SHAPE.mask());
                        match $kind {
                            Full | Local => &[V, M, V, I],
                            TwoIndex | TwoTable => &[V, M, V, I, V],
                            Immediate => &[V, M, V, Type::I32],
                            PairImmediate => &[V, M, V, V, Type::I32],
                            Pair => &[V, M, V, V],
                            Unary => &[V, M, V],
                        }
                    } => &[V],
                )
            };
        }
        forms!(self, descriptor, f;
            I32 {
                TwoIndex, Vpermi2d, "vpermi2d" =>
                    [128: X86Avx512VlVpermi2d128, 256: X86Avx512VlVpermi2d256, 512: X86Avx512Vpermi2d];
                TwoTable, Vpermt2d, "vpermt2d" =>
                    [128: X86Avx512VlVpermt2d128, 256: X86Avx512VlVpermt2d256, 512: X86Avx512Vpermt2d];
                Immediate, Vpshufd, "vpshufd" =>
                    [128: X86Avx512VlVpshufd128, 256: X86Avx512VlVpshufd256, 512: X86Avx512Vpshufd];
                PairImmediate, Valignd, "valignd" =>
                    [128: X86Avx512VlValignd128, 256: X86Avx512VlValignd256, 512: X86Avx512Valignd];
                Pair, Vpunpckldq, "vpunpckldq" =>
                    [128: X86Avx512VlVpunpckldq128, 256: X86Avx512VlVpunpckldq256, 512: X86Avx512Vpunpckldq];
                Pair, Vpunpckhdq, "vpunpckhdq" =>
                    [128: X86Avx512VlVpunpckhdq128, 256: X86Avx512VlVpunpckhdq256, 512: X86Avx512Vpunpckhdq];
                Full, Vpermd, "vpermd" =>
                    [256: X86Avx512VlVpermd256, 512: X86Avx512Vpermd];
                PairImmediate, Vshufi32x4, "vshufi32x4" =>
                    [256: X86Avx512VlVshufi32x4256, 512: X86Avx512Vshufi32x4];
            }
            I64 {
                TwoIndex, Vpermi2q, "vpermi2q" =>
                    [128: X86Avx512VlVpermi2q128, 256: X86Avx512VlVpermi2q256, 512: X86Avx512Vpermi2q];
                TwoTable, Vpermt2q, "vpermt2q" =>
                    [128: X86Avx512VlVpermt2q128, 256: X86Avx512VlVpermt2q256, 512: X86Avx512Vpermt2q];
                PairImmediate, Valignq, "valignq" =>
                    [128: X86Avx512VlValignq128, 256: X86Avx512VlValignq256, 512: X86Avx512Valignq];
                Pair, Vpunpcklqdq, "vpunpcklqdq" =>
                    [128: X86Avx512VlVpunpcklqdq128, 256: X86Avx512VlVpunpcklqdq256, 512: X86Avx512Vpunpcklqdq];
                Pair, Vpunpckhqdq, "vpunpckhqdq" =>
                    [128: X86Avx512VlVpunpckhqdq128, 256: X86Avx512VlVpunpckhqdq256, 512: X86Avx512Vpunpckhqdq];
                Full, Vpermq, "vpermq" =>
                    [256: X86Avx512VlVpermq256, 512: X86Avx512Vpermq];
                Immediate, Vpermq, "vpermqimm" =>
                    [256: X86Avx512VlVpermqImm256, 512: X86Avx512VpermqImm];
                PairImmediate, Vshufi64x2, "vshufi64x2" =>
                    [256: X86Avx512VlVshufi64x2256, 512: X86Avx512Vshufi64x2];
            }
            F32 {
                TwoIndex, Vpermi2ps, "vpermi2ps" =>
                    [128: X86Avx512VlVpermi2ps128, 256: X86Avx512VlVpermi2ps256, 512: X86Avx512Vpermi2ps];
                TwoTable, Vpermt2ps, "vpermt2ps" =>
                    [128: X86Avx512VlVpermt2ps128, 256: X86Avx512VlVpermt2ps256, 512: X86Avx512Vpermt2ps];
                Local, Vpermilps, "vpermilps" =>
                    [128: X86Avx512VlVpermilps128, 256: X86Avx512VlVpermilps256, 512: X86Avx512Vpermilps];
                Immediate, Vpermilps, "vpermilpsimm" =>
                    [128: X86Avx512VlVpermilpsImm128, 256: X86Avx512VlVpermilpsImm256, 512: X86Avx512VpermilpsImm];
                PairImmediate, Vshufps, "vshufps" =>
                    [128: X86Avx512VlVshufps128, 256: X86Avx512VlVshufps256, 512: X86Avx512Vshufps];
                Pair, Vunpcklps, "vunpcklps" =>
                    [128: X86Avx512VlVunpcklps128, 256: X86Avx512VlVunpcklps256, 512: X86Avx512Vunpcklps];
                Pair, Vunpckhps, "vunpckhps" =>
                    [128: X86Avx512VlVunpckhps128, 256: X86Avx512VlVunpckhps256, 512: X86Avx512Vunpckhps];
                Unary, Vmovshdup, "vmovshdup" =>
                    [128: X86Avx512VlVmovshdup128, 256: X86Avx512VlVmovshdup256, 512: X86Avx512Vmovshdup];
                Unary, Vmovsldup, "vmovsldup" =>
                    [128: X86Avx512VlVmovsldup128, 256: X86Avx512VlVmovsldup256, 512: X86Avx512Vmovsldup];
                Full, Vpermps, "vpermps" =>
                    [256: X86Avx512VlVpermps256, 512: X86Avx512Vpermps];
                PairImmediate, Vshuff32x4, "vshuff32x4" =>
                    [256: X86Avx512VlVshuff32x4256, 512: X86Avx512Vshuff32x4];
            }
            F64 {
                TwoIndex, Vpermi2pd, "vpermi2pd" =>
                    [128: X86Avx512VlVpermi2pd128, 256: X86Avx512VlVpermi2pd256, 512: X86Avx512Vpermi2pd];
                TwoTable, Vpermt2pd, "vpermt2pd" =>
                    [128: X86Avx512VlVpermt2pd128, 256: X86Avx512VlVpermt2pd256, 512: X86Avx512Vpermt2pd];
                Local, Vpermilpd, "vpermilpd" =>
                    [128: X86Avx512VlVpermilpd128, 256: X86Avx512VlVpermilpd256, 512: X86Avx512Vpermilpd];
                Immediate, Vpermilpd, "vpermilpdimm" =>
                    [128: X86Avx512VlVpermilpdImm128, 256: X86Avx512VlVpermilpdImm256, 512: X86Avx512VpermilpdImm];
                PairImmediate, Vshufpd, "vshufpd" =>
                    [128: X86Avx512VlVshufpd128, 256: X86Avx512VlVshufpd256, 512: X86Avx512Vshufpd];
                Pair, Vunpcklpd, "vunpcklpd" =>
                    [128: X86Avx512VlVunpcklpd128, 256: X86Avx512VlVunpcklpd256, 512: X86Avx512Vunpcklpd];
                Pair, Vunpckhpd, "vunpckhpd" =>
                    [128: X86Avx512VlVunpckhpd128, 256: X86Avx512VlVunpckhpd256, 512: X86Avx512Vunpckhpd];
                Unary, Vmovddup, "vmovddup" =>
                    [128: X86Avx512VlVmovddup128, 256: X86Avx512VlVmovddup256, 512: X86Avx512Vmovddup];
                Full, Vpermpd, "vpermpd" =>
                    [256: X86Avx512VlVpermpd256, 512: X86Avx512Vpermpd];
                Immediate, Vpermpd, "vpermpdimm" =>
                    [256: X86Avx512VlVpermpdImm256, 512: X86Avx512VpermpdImm];
                PairImmediate, Vshuff64x2, "vshuff64x2" =>
                    [256: X86Avx512VlVshuff64x2256, 512: X86Avx512Vshuff64x2];
            }
        )
    }
}
