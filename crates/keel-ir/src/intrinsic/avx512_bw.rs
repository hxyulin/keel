//! Explicit byte/word lane and scalar-mask contracts for AVX512BW.
use super::avx512_forms::{forms, masked_descriptor};
use super::{Intrinsic, Type, VectorType};
use keel_asm_ir::x86::EvexMnemonic;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X86Avx512BwKind {
    Binary,
    Move,
    Load,
    Store,
}

#[derive(Clone, Copy, Debug)]
pub struct X86Avx512BwCore {
    pub name: &'static str,
    pub kind: X86Avx512BwKind,
    pub vector: VectorType,
    pub mask: Type,
    pub opcode: EvexMnemonic,
    pub params: &'static [Type],
    pub returns: &'static [Type],
}
impl Intrinsic {
    pub fn x86_avx512_bw_core(self) -> Option<X86Avx512BwCore> {
        use X86Avx512BwKind::*;
        macro_rules! descriptor {
            ($kind:ident, $name:expr, $lane:ident, $width:literal, $opcode:ident) => {
                masked_descriptor!(
                    X86Avx512BwCore, $kind; $name, $lane, $width, $opcode;
                    vector = (VECTOR_SHAPE, V, M);
                    match $kind {
                        Binary => &[V, M, V, V],
                        Move => &[V, M, V],
                        Load | Store => &[Type::Ptr, V, M],
                    } => if matches!($kind, Store) { &[] } else { &[V] },
                    mask: M,
                )
            };
        }
        forms!(self, descriptor, bw;
            I8 {
                Binary, Vpaddb, "addb" =>
                    [128: X86Avx512BwAddb128, 256: X86Avx512BwAddb256, 512: X86Avx512BwAddb512];
                Binary, Vpsubb, "subb" =>
                    [128: X86Avx512BwSubb128, 256: X86Avx512BwSubb256, 512: X86Avx512BwSubb512];
                Binary, Vpaddsb, "addsb" =>
                    [128: X86Avx512BwAddsb128, 256: X86Avx512BwAddsb256, 512: X86Avx512BwAddsb512];
                Binary, Vpsubsb, "subsb" =>
                    [128: X86Avx512BwSubsb128, 256: X86Avx512BwSubsb256, 512: X86Avx512BwSubsb512];
                Binary, Vpaddusb, "addusb" =>
                    [128: X86Avx512BwAddusb128, 256: X86Avx512BwAddusb256, 512: X86Avx512BwAddusb512];
                Binary, Vpsubusb, "subusb" =>
                    [128: X86Avx512BwSubusb128, 256: X86Avx512BwSubusb256, 512: X86Avx512BwSubusb512];
                Binary, Vpminsb, "minsb" =>
                    [128: X86Avx512BwMinsb128, 256: X86Avx512BwMinsb256, 512: X86Avx512BwMinsb512];
                Binary, Vpminub, "minub" =>
                    [128: X86Avx512BwMinub128, 256: X86Avx512BwMinub256, 512: X86Avx512BwMinub512];
                Binary, Vpmaxsb, "maxsb" =>
                    [128: X86Avx512BwMaxsb128, 256: X86Avx512BwMaxsb256, 512: X86Avx512BwMaxsb512];
                Binary, Vpmaxub, "maxub" =>
                    [128: X86Avx512BwMaxub128, 256: X86Avx512BwMaxub256, 512: X86Avx512BwMaxub512];
                Move, Vmovdqu8, "moveb" =>
                    [128: X86Avx512BwMoveb128, 256: X86Avx512BwMoveb256, 512: X86Avx512BwMoveb512];
                Load, Vmovdqu8, "loadb" =>
                    [128: X86Avx512BwLoadb128, 256: X86Avx512BwLoadb256, 512: X86Avx512BwLoadb512];
                Store, Vmovdqu8, "storeb" =>
                    [128: X86Avx512BwStoreb128, 256: X86Avx512BwStoreb256, 512: X86Avx512BwStoreb512];
            }
            I16 {
                Binary, Vpaddw, "addw" =>
                    [128: X86Avx512BwAddw128, 256: X86Avx512BwAddw256, 512: X86Avx512BwAddw512];
                Binary, Vpsubw, "subw" =>
                    [128: X86Avx512BwSubw128, 256: X86Avx512BwSubw256, 512: X86Avx512BwSubw512];
                Binary, Vpaddsw, "addsw" =>
                    [128: X86Avx512BwAddsw128, 256: X86Avx512BwAddsw256, 512: X86Avx512BwAddsw512];
                Binary, Vpsubsw, "subsw" =>
                    [128: X86Avx512BwSubsw128, 256: X86Avx512BwSubsw256, 512: X86Avx512BwSubsw512];
                Binary, Vpaddusw, "addusw" =>
                    [128: X86Avx512BwAddusw128, 256: X86Avx512BwAddusw256, 512: X86Avx512BwAddusw512];
                Binary, Vpsubusw, "subusw" =>
                    [128: X86Avx512BwSubusw128, 256: X86Avx512BwSubusw256, 512: X86Avx512BwSubusw512];
                Binary, Vpminsw, "minsw" =>
                    [128: X86Avx512BwMinsw128, 256: X86Avx512BwMinsw256, 512: X86Avx512BwMinsw512];
                Binary, Vpminuw, "minuw" =>
                    [128: X86Avx512BwMinuw128, 256: X86Avx512BwMinuw256, 512: X86Avx512BwMinuw512];
                Binary, Vpmaxsw, "maxsw" =>
                    [128: X86Avx512BwMaxsw128, 256: X86Avx512BwMaxsw256, 512: X86Avx512BwMaxsw512];
                Binary, Vpmaxuw, "maxuw" =>
                    [128: X86Avx512BwMaxuw128, 256: X86Avx512BwMaxuw256, 512: X86Avx512BwMaxuw512];
                Move, Vmovdqu16, "movew" =>
                    [128: X86Avx512BwMovew128, 256: X86Avx512BwMovew256, 512: X86Avx512BwMovew512];
                Load, Vmovdqu16, "loadw" =>
                    [128: X86Avx512BwLoadw128, 256: X86Avx512BwLoadw256, 512: X86Avx512BwLoadw512];
                Store, Vmovdqu16, "storew" =>
                    [128: X86Avx512BwStorew128, 256: X86Avx512BwStorew256, 512: X86Avx512BwStorew512];
            }
        )
    }
}
