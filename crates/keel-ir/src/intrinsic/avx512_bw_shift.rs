//! Raw BW word shifts saturate counts, unlike portable IR modulo shifts.
use super::avx512_forms::{forms, masked_descriptor, shift_params};
use super::{Intrinsic, Type, VectorType};
use keel_asm_ir::x86::EvexMnemonic;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X86Avx512BwShiftKind {
    Immediate,
    Shared,
    Variable,
}
#[derive(Clone, Copy, Debug)]
pub struct X86Avx512BwShift {
    pub name: &'static str,
    pub kind: X86Avx512BwShiftKind,
    pub vector: VectorType,
    pub mask: Type,
    pub opcode: EvexMnemonic,
    pub params: &'static [Type],
    pub returns: &'static [Type],
}
impl Intrinsic {
    pub fn x86_avx512_bw_shift(self) -> Option<X86Avx512BwShift> {
        use X86Avx512BwShiftKind::*;
        macro_rules! descriptor {
            ($kind:ident, $name:expr, $lane:ident, $width:literal, $opcode:ident) => {
                masked_descriptor!(
                    X86Avx512BwShift, $kind; $name, $lane, $width, $opcode;
                    vector = (VECTOR_SHAPE, V, M);
                    shift_params!($kind, V, M) => &[V],
                    mask: M,
                )
            };
        }
        forms!(self, descriptor, bw;
            I16 {
                Immediate, Vpsllw, "slliw" =>
                    [128: X86Avx512BwSlliw128, 256: X86Avx512BwSlliw256, 512: X86Avx512BwSlliw512];
                Shared, Vpsllw, "sllw" =>
                    [128: X86Avx512BwSllw128, 256: X86Avx512BwSllw256, 512: X86Avx512BwSllw512];
                Variable, Vpsllvw, "sllvw" =>
                    [128: X86Avx512BwSllvw128, 256: X86Avx512BwSllvw256, 512: X86Avx512BwSllvw512];
                Immediate, Vpsrlw, "srliw" =>
                    [128: X86Avx512BwSrliw128, 256: X86Avx512BwSrliw256, 512: X86Avx512BwSrliw512];
                Shared, Vpsrlw, "srlw" =>
                    [128: X86Avx512BwSrlw128, 256: X86Avx512BwSrlw256, 512: X86Avx512BwSrlw512];
                Variable, Vpsrlvw, "srlvw" =>
                    [128: X86Avx512BwSrlvw128, 256: X86Avx512BwSrlvw256, 512: X86Avx512BwSrlvw512];
                Immediate, Vpsraw, "sraiw" =>
                    [128: X86Avx512BwSraiw128, 256: X86Avx512BwSraiw256, 512: X86Avx512BwSraiw512];
                Shared, Vpsraw, "sraw" =>
                    [128: X86Avx512BwSraw128, 256: X86Avx512BwSraw256, 512: X86Avx512BwSraw512];
                Variable, Vpsravw, "sravw" =>
                    [128: X86Avx512BwSravw128, 256: X86Avx512BwSravw256, 512: X86Avx512BwSravw512];
            }
        )
    }
}
