//! Pure masked VL integer operations with independent merge values.
use super::avx512_forms::{forms, masked_descriptor, masked_shape};
use super::{Intrinsic, Type, VectorType};
use keel_asm_ir::x86::EvexMnemonic;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X86Avx512VlIntegerKind {
    Abs,
    Multiply,
    Ternary,
    Test,
}
#[derive(Clone, Copy, Debug)]
pub struct X86Avx512VlInteger {
    pub name: &'static str,
    pub opcode: EvexMnemonic,
    pub vector: VectorType,
    pub kind: X86Avx512VlIntegerKind,
    pub params: &'static [Type],
    pub returns: &'static [Type],
}
impl Intrinsic {
    pub fn x86_avx512_vl_integer(self) -> Option<X86Avx512VlInteger> {
        use X86Avx512VlIntegerKind::*;
        macro_rules! descriptor {
            ($kind:ident, $name:expr, $lane:ident, $width:literal, $opcode:ident) => {
                masked_descriptor!(
                    X86Avx512VlInteger, $kind; $name, $lane, $width, $opcode;
                    vector = (VECTOR_SHAPE, V, M);
                    {
                        const D: Type = Type::Vector(masked_shape($width, Type::I32).0);
                        match $kind {
                            Abs => &[V, M, V],
                            Multiply => &[V, M, D, D],
                            Ternary => &[V, M, V, V, V, Type::I32],
                            Test => &[V, V, M],
                        }
                    } => if matches!($kind, Test) { &[M] } else { &[V] },
                )
            };
        }
        forms!(self, descriptor, f;
            I32 {
                Abs, Vpabsd, "pabsd" =>
                    [128: X86Avx512VlPabsd128, 256: X86Avx512VlPabsd256];
                Ternary, Vpternlogd, "pternlogd" =>
                    [128: X86Avx512VlPternlogd128, 256: X86Avx512VlPternlogd256];
                Test, Vptestmd, "ptestmd" =>
                    [128: X86Avx512VlPtestmd128, 256: X86Avx512VlPtestmd256];
                Test, Vptestnmd, "ptestnmd" =>
                    [128: X86Avx512VlPtestnmd128, 256: X86Avx512VlPtestnmd256];
            }
            I64 {
                Abs, Vpabsq, "pabsq" =>
                    [128: X86Avx512VlPabsq128, 256: X86Avx512VlPabsq256];
                Multiply, Vpmuldq, "pmuldq" =>
                    [128: X86Avx512VlPmuldq128, 256: X86Avx512VlPmuldq256];
                Multiply, Vpmuludq, "pmuludq" =>
                    [128: X86Avx512VlPmuludq128, 256: X86Avx512VlPmuludq256];
                Ternary, Vpternlogq, "pternlogq" =>
                    [128: X86Avx512VlPternlogq128, 256: X86Avx512VlPternlogq256];
                Test, Vptestmq, "ptestmq" =>
                    [128: X86Avx512VlPtestmq128, 256: X86Avx512VlPtestmq256];
                Test, Vptestnmq, "ptestnmq" =>
                    [128: X86Avx512VlPtestnmq128, 256: X86Avx512VlPtestnmq256];
            }
        )
    }
}
