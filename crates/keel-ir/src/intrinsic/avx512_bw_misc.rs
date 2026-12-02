//! BW absolute value, scalar broadcasts, blends and byte SAD operations.
use super::avx512_forms::{forms, masked_descriptor, masked_shape};
use super::{Intrinsic, Type, VectorType};
use keel_asm_ir::x86::EvexMnemonic;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X86Avx512BwMiscKind {
    Abs,
    Broadcast,
    Blend,
    Sad,
    Dbsad,
}
#[derive(Clone, Copy, Debug)]
pub struct X86Avx512BwMisc {
    pub name: &'static str,
    pub kind: X86Avx512BwMiscKind,
    pub result: VectorType,
    pub scalar: Type,
    pub opcode: EvexMnemonic,
    pub params: &'static [Type],
    pub returns: &'static [Type],
}
impl Intrinsic {
    pub fn x86_avx512_bw_misc(self) -> Option<X86Avx512BwMisc> {
        use X86Avx512BwMiscKind::*;
        macro_rules! descriptor {
            ($kind:ident, $name:expr, $lane:ident, $width:literal, $opcode:ident) => {
                masked_descriptor!(
                    X86Avx512BwMisc, $kind; $name, $lane, $width, $opcode;
                    result = (VECTOR_SHAPE, V, M);
                    {
                        const B: Type = Type::Vector(masked_shape($width, Type::I8).0);
                        match $kind {
                            Abs => &[V, M, V],
                            Broadcast => &[V, M, Type::$lane],
                            Blend => &[M, V, V],
                            Sad => &[B, B],
                            Dbsad => &[V, M, B, B, Type::I32],
                        }
                    } => &[V],
                    scalar: match $kind {
                        Sad | Dbsad => Type::I8,
                        _ => Type::$lane,
                    },
                )
            };
        }
        forms!(self, descriptor, bw;
            I8 {
                Abs, Vpabsb, "pabsb" =>
                    [128: X86Avx512BwPabsb128, 256: X86Avx512BwPabsb256, 512: X86Avx512BwPabsb512];
                Broadcast, Vpbroadcastb, "broadcastb" =>
                    [128: X86Avx512BwBroadcastb128, 256: X86Avx512BwBroadcastb256, 512: X86Avx512BwBroadcastb512];
                Blend, Vpblendmb, "blendb" =>
                    [128: X86Avx512BwBlendb128, 256: X86Avx512BwBlendb256, 512: X86Avx512BwBlendb512];
            }
            I16 {
                Abs, Vpabsw, "pabsw" =>
                    [128: X86Avx512BwPabsw128, 256: X86Avx512BwPabsw256, 512: X86Avx512BwPabsw512];
                Broadcast, Vpbroadcastw, "broadcastw" =>
                    [128: X86Avx512BwBroadcastw128, 256: X86Avx512BwBroadcastw256, 512: X86Avx512BwBroadcastw512];
                Blend, Vpblendmw, "blendw" =>
                    [128: X86Avx512BwBlendw128, 256: X86Avx512BwBlendw256, 512: X86Avx512BwBlendw512];
                Dbsad, Vdbpsadbw, "dbsad" =>
                    [128: X86Avx512BwDbsad128, 256: X86Avx512BwDbsad256, 512: X86Avx512BwDbsad512];
            }
            I64 {
                Sad, Vpsadbw, "psadbw" =>
                    [128: X86Avx512BwPsadbw128, 256: X86Avx512BwPsadbw256, 512: X86Avx512BwPsadbw512];
            }
        )
    }
}
