//! Dword/qword shifts saturate counts; rotations reduce counts modulo lane width.
use super::avx512_forms::{forms, masked_descriptor, shift_params};
use super::{Intrinsic, Type, VectorType};
use keel_asm_ir::x86::EvexMnemonic;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X86Avx512VlShiftKind {
    Immediate,
    Shared,
    Variable,
}
#[derive(Clone, Copy, Debug)]
pub struct X86Avx512VlShift {
    pub name: &'static str,
    pub kind: X86Avx512VlShiftKind,
    pub vector: VectorType,
    pub opcode: EvexMnemonic,
    pub params: &'static [Type],
    pub returns: &'static [Type],
}
impl Intrinsic {
    /// Count form and exact lane shape for pure AVX512F plus AVX512VL shifts/rotates.
    pub fn x86_avx512_vl_shift(self) -> Option<X86Avx512VlShift> {
        use X86Avx512VlShiftKind::*;
        macro_rules! descriptor {
            ($kind:ident, $name:expr, $lane:ident, $width:literal, $opcode:ident) => {
                masked_descriptor!(
                    X86Avx512VlShift, $kind; $name, $lane, $width, $opcode;
                    vector = (VECTOR_SHAPE, V, M);
                    shift_params!($kind, V, M) => &[V],
                )
            };
        }
        forms!(self, descriptor, f;
            I32 {
                Immediate, Vpslld, "sllid" =>
                    [128: X86Avx512VlSllid128, 256: X86Avx512VlSllid256];
                Immediate, Vpsrld, "srlid" =>
                    [128: X86Avx512VlSrlid128, 256: X86Avx512VlSrlid256];
                Immediate, Vpsrad, "sraid" =>
                    [128: X86Avx512VlSraid128, 256: X86Avx512VlSraid256];
                Shared, Vpslld, "slld" =>
                    [128: X86Avx512VlSlld128, 256: X86Avx512VlSlld256];
                Shared, Vpsrld, "srld" =>
                    [128: X86Avx512VlSrld128, 256: X86Avx512VlSrld256];
                Shared, Vpsrad, "srad" =>
                    [128: X86Avx512VlSrad128, 256: X86Avx512VlSrad256];
                Variable, Vpsllvd, "sllvd" =>
                    [128: X86Avx512VlSllvd128, 256: X86Avx512VlSllvd256];
                Variable, Vpsrlvd, "srlvd" =>
                    [128: X86Avx512VlSrlvd128, 256: X86Avx512VlSrlvd256];
                Variable, Vpsravd, "sravd" =>
                    [128: X86Avx512VlSravd128, 256: X86Avx512VlSravd256];
                Immediate, Vprold, "rold" =>
                    [128: X86Avx512VlRold128, 256: X86Avx512VlRold256];
                Immediate, Vprord, "rord" =>
                    [128: X86Avx512VlRord128, 256: X86Avx512VlRord256];
                Variable, Vprolvd, "rolvd" =>
                    [128: X86Avx512VlRolvd128, 256: X86Avx512VlRolvd256];
                Variable, Vprorvd, "rorvd" =>
                    [128: X86Avx512VlRorvd128, 256: X86Avx512VlRorvd256];
            }
            I64 {
                Immediate, Vpsllq, "slliq" =>
                    [128: X86Avx512VlSlliq128, 256: X86Avx512VlSlliq256];
                Immediate, Vpsrlq, "srliq" =>
                    [128: X86Avx512VlSrliq128, 256: X86Avx512VlSrliq256];
                Immediate, Vpsraq, "sraiq" =>
                    [128: X86Avx512VlSraiq128, 256: X86Avx512VlSraiq256];
                Shared, Vpsllq, "sllq" =>
                    [128: X86Avx512VlSllq128, 256: X86Avx512VlSllq256];
                Shared, Vpsrlq, "srlq" =>
                    [128: X86Avx512VlSrlq128, 256: X86Avx512VlSrlq256];
                Shared, Vpsraq, "sraq" =>
                    [128: X86Avx512VlSraq128, 256: X86Avx512VlSraq256];
                Variable, Vpsllvq, "sllvq" =>
                    [128: X86Avx512VlSllvq128, 256: X86Avx512VlSllvq256];
                Variable, Vpsrlvq, "srlvq" =>
                    [128: X86Avx512VlSrlvq128, 256: X86Avx512VlSrlvq256];
                Variable, Vpsravq, "sravq" =>
                    [128: X86Avx512VlSravq128, 256: X86Avx512VlSravq256];
                Immediate, Vprolq, "rolq" =>
                    [128: X86Avx512VlRolq128, 256: X86Avx512VlRolq256];
                Immediate, Vprorq, "rorq" =>
                    [128: X86Avx512VlRorq128, 256: X86Avx512VlRorq256];
                Variable, Vprolvq, "rolvq" =>
                    [128: X86Avx512VlRolvq128, 256: X86Avx512VlRolvq256];
                Variable, Vprorvq, "rorvq" =>
                    [128: X86Avx512VlRorvq128, 256: X86Avx512VlRorvq256];
            }
        )
    }
}
