//! Pure AVX512DQ lane transfers. Encoded width controls VL legality.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X86Avx512DqLaneKind {
    Register,
    Memory,
    Extract,
    Insert,
}
#[derive(Clone, Copy, Debug)]
pub struct X86Avx512DqLane {
    pub opcode: EvexMnemonic,
    pub width: u16,
    pub kind: X86Avx512DqLaneKind,
    pub input: VectorType,
    pub output: VectorType,
    pub control: Option<(usize, i64)>,
}
impl Intrinsic {
    pub fn x86_avx512_dq_lane(self) -> Option<X86Avx512DqLane> {
        dq_lane(self).map(|(form, _)| form)
    }
}

pub(super) fn dq_lane(id: Intrinsic) -> Option<(X86Avx512DqLane, IntrinsicInfo)> {
    macro_rules! transfers {
        ($( $id:ident: $stem:literal, $opcode:ident, $width:literal, $kind:ident, $input:ident => $output:ident, $limit:literal; )+) => {
            Some(match id {
                $(Intrinsic::$id => {
                    use X86Avx512DqLaneKind::*;
                    const I: Type = Type::Vector(VectorType::$input);
                    const O: Type = Type::Vector(VectorType::$output);
                    const MASK: Type = match VectorType::$output {
                        VectorType::F32x16 | VectorType::I32x16 => Type::I16,
                        _ => Type::I8,
                    };
                    let (params, control): (&'static [Type], _) = match $kind {
                        Register | Memory => (&[O, MASK, I], None),
                        Extract => (&[O, MASK, I, Type::I32], Some((3, $limit))),
                        Insert => (&[O, MASK, O, I, Type::I32], Some((4, $limit))),
                    };
                    (
                        X86Avx512DqLane {
                            opcode: EvexMnemonic::$opcode,
                            width: $width,
                            kind: $kind,
                            input: VectorType::$input,
                            output: VectorType::$output,
                            control,
                        },
                        IntrinsicInfo {
                            name: concat!("x86_avx512dq_", $stem, "_", stringify!($width)),
                            params,
                            returns: &[O],
                            pure: true,
                        },
                    )
                },)+
                _ => return None,
            })
        };
    }
    transfers! {
        X86Avx512DqBroadcasti32x2128: "broadcasti32x2", Vbroadcasti32x2, 128, Register, I32x4 => I32x4, 0;
        X86Avx512DqBroadcastf32x2256: "broadcastf32x2", Vbroadcastf32x2, 256, Register, F32x4 => F32x8, 0;
        X86Avx512DqBroadcastf64x2256: "broadcastf64x2", Vbroadcastf64x2, 256, Memory, F64x2 => F64x4, 0;
        X86Avx512DqBroadcasti32x2256: "broadcasti32x2", Vbroadcasti32x2, 256, Register, I32x4 => I32x8, 0;
        X86Avx512DqBroadcasti64x2256: "broadcasti64x2", Vbroadcasti64x2, 256, Memory, I64x2 => I64x4, 0;
        X86Avx512DqExtractf64x2256: "extractf64x2", Vextractf64x2, 256, Extract, F64x4 => F64x2, 1;
        X86Avx512DqExtracti64x2256: "extracti64x2", Vextracti64x2, 256, Extract, I64x4 => I64x2, 1;
        X86Avx512DqInsertf64x2256: "insertf64x2", Vinsertf64x2, 256, Insert, F64x2 => F64x4, 1;
        X86Avx512DqInserti64x2256: "inserti64x2", Vinserti64x2, 256, Insert, I64x2 => I64x4, 1;
        X86Avx512DqBroadcastf32x2512: "broadcastf32x2", Vbroadcastf32x2, 512, Register, F32x4 => F32x16, 0;
        X86Avx512DqBroadcastf32x8512: "broadcastf32x8", Vbroadcastf32x8, 512, Memory, F32x8 => F32x16, 0;
        X86Avx512DqBroadcastf64x2512: "broadcastf64x2", Vbroadcastf64x2, 512, Memory, F64x2 => F64x8, 0;
        X86Avx512DqBroadcasti32x2512: "broadcasti32x2", Vbroadcasti32x2, 512, Register, I32x4 => I32x16, 0;
        X86Avx512DqBroadcasti32x8512: "broadcasti32x8", Vbroadcasti32x8, 512, Memory, I32x8 => I32x16, 0;
        X86Avx512DqBroadcasti64x2512: "broadcasti64x2", Vbroadcasti64x2, 512, Memory, I64x2 => I64x8, 0;
        X86Avx512DqExtractf32x8512: "extractf32x8", Vextractf32x8, 512, Extract, F32x16 => F32x8, 1;
        X86Avx512DqExtractf64x2512: "extractf64x2", Vextractf64x2, 512, Extract, F64x8 => F64x2, 3;
        X86Avx512DqExtracti32x8512: "extracti32x8", Vextracti32x8, 512, Extract, I32x16 => I32x8, 1;
        X86Avx512DqExtracti64x2512: "extracti64x2", Vextracti64x2, 512, Extract, I64x8 => I64x2, 3;
        X86Avx512DqInsertf32x8512: "insertf32x8", Vinsertf32x8, 512, Insert, F32x8 => F32x16, 1;
        X86Avx512DqInsertf64x2512: "insertf64x2", Vinsertf64x2, 512, Insert, F64x2 => F64x8, 3;
        X86Avx512DqInserti32x8512: "inserti32x8", Vinserti32x8, 512, Insert, I32x8 => I32x16, 1;
        X86Avx512DqInserti64x2512: "inserti64x2", Vinserti64x2, 512, Insert, I64x2 => I64x8, 3;
    }
}
