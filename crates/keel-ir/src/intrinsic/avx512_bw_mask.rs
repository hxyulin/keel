//! BW comparison, predicate-test and sign-mask conversion contracts.
use super::avx512_forms::{forms, masked_descriptor};
use super::{Intrinsic, Type, VectorType};
use keel_asm_ir::x86::EvexMnemonic;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X86Avx512BwMaskKind {
    Compare,
    Test,
    ToMask,
    FromMask,
}
#[derive(Clone, Copy, Debug)]
pub struct X86Avx512BwMask {
    pub name: &'static str,
    pub kind: X86Avx512BwMaskKind,
    pub vector: VectorType,
    pub mask: Type,
    pub opcode: EvexMnemonic,
    pub params: &'static [Type],
    pub returns: &'static [Type],
}
impl Intrinsic {
    pub fn x86_avx512_bw_mask(self) -> Option<X86Avx512BwMask> {
        use X86Avx512BwMaskKind::*;
        macro_rules! descriptor {
            ($kind:ident, $name:expr, $lane:ident, $width:literal, $opcode:ident) => {
                masked_descriptor!(
                    X86Avx512BwMask, $kind; $name, $lane, $width, $opcode;
                    vector = (VECTOR_SHAPE, V, M);
                    match $kind {
                        Compare => &[V, V, M, Type::I32],
                        Test => &[V, V, M],
                        ToMask => &[V],
                        FromMask => &[M],
                    } => if matches!($kind, FromMask) { &[V] } else { &[M] },
                    mask: M,
                )
            };
        }
        forms!(self, descriptor, bw;
            I8 {
                Compare, Vpcmpb, "cmpb" =>
                    [128: X86Avx512BwCmpb128, 256: X86Avx512BwCmpb256, 512: X86Avx512BwCmpb512];
                Compare, Vpcmpub, "cmpub" =>
                    [128: X86Avx512BwCmpub128, 256: X86Avx512BwCmpub256, 512: X86Avx512BwCmpub512];
                Test, Vptestmb, "testb" =>
                    [128: X86Avx512BwTestb128, 256: X86Avx512BwTestb256, 512: X86Avx512BwTestb512];
                Test, Vptestnmb, "testnb" =>
                    [128: X86Avx512BwTestnb128, 256: X86Avx512BwTestnb256, 512: X86Avx512BwTestnb512];
                ToMask, Vpmovb2m, "movb2m" =>
                    [128: X86Avx512BwMovb2m128, 256: X86Avx512BwMovb2m256, 512: X86Avx512BwMovb2m512];
                FromMask, Vpmovm2b, "movm2b" =>
                    [128: X86Avx512BwMovm2b128, 256: X86Avx512BwMovm2b256, 512: X86Avx512BwMovm2b512];
            }
            I16 {
                Compare, Vpcmpw, "cmpw" =>
                    [128: X86Avx512BwCmpw128, 256: X86Avx512BwCmpw256, 512: X86Avx512BwCmpw512];
                Compare, Vpcmpuw, "cmpuw" =>
                    [128: X86Avx512BwCmpuw128, 256: X86Avx512BwCmpuw256, 512: X86Avx512BwCmpuw512];
                Test, Vptestmw, "testw" =>
                    [128: X86Avx512BwTestw128, 256: X86Avx512BwTestw256, 512: X86Avx512BwTestw512];
                Test, Vptestnmw, "testnw" =>
                    [128: X86Avx512BwTestnw128, 256: X86Avx512BwTestnw256, 512: X86Avx512BwTestnw512];
                ToMask, Vpmovw2m, "movw2m" =>
                    [128: X86Avx512BwMovw2m128, 256: X86Avx512BwMovw2m256, 512: X86Avx512BwMovw2m512];
                FromMask, Vpmovm2w, "movm2w" =>
                    [128: X86Avx512BwMovm2w128, 256: X86Avx512BwMovm2w256, 512: X86Avx512BwMovm2w512];
            }
        )
    }
}
