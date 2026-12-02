//! F+VL bit transport retains independent merge values and encoded widths.
use super::{Intrinsic, Type, VectorType};
use keel_asm_ir::x86::EvexMnemonic;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X86Avx512VlLaneKind {
    ScalarInt,
    ScalarFloat,
    BroadcastBlock,
    ExtractBlock,
    InsertBlock,
}
#[derive(Clone, Copy, Debug)]
pub struct X86Avx512VlLane {
    pub name: &'static str,
    pub opcode: EvexMnemonic,
    pub kind: X86Avx512VlLaneKind,
    pub input: Type,
    pub output: VectorType,
    pub params: &'static [Type],
    pub returns: &'static [Type],
    pub control: Option<usize>,
}
impl Intrinsic {
    pub fn x86_avx512_vl_lane(self) -> Option<X86Avx512VlLane> {
        macro_rules! transfers {
            ($( $id:ident: $name:literal, $opcode:ident, $kind:ident, $input:expr => $output:ident; )+) => {
                Some(match self {
                    $(Self::$id => {
                        use X86Avx512VlLaneKind::*;
                        const INPUT: Type = $input;
                        const OUTPUT: Type = Type::Vector(VectorType::$output);
                        let (params, control): (&'static [Type], _) = match $kind {
                            ScalarInt | ScalarFloat | BroadcastBlock => (&[OUTPUT, Type::I8, INPUT], None),
                            ExtractBlock => (&[OUTPUT, Type::I8, INPUT, Type::I32], Some(3)),
                            InsertBlock => (&[OUTPUT, Type::I8, OUTPUT, INPUT, Type::I32], Some(4)),
                        };
                        X86Avx512VlLane {
                            name: concat!("x86_avx512vl_", $name),
                            opcode: EvexMnemonic::$opcode,
                            kind: $kind,
                            input: INPUT,
                            output: VectorType::$output,
                            params,
                            returns: &[OUTPUT],
                            control,
                        }
                    },)+
                    _ => return None,
                })
            };
        }
        use Type::{F32, F64, I32, I64, Vector};
        use VectorType::{F32x4, F32x8, I32x4, I32x8};
        transfers! {
            X86Avx512VlBroadcastd128: "broadcastd128", Vpbroadcastd, ScalarInt, I32 => I32x4;
            X86Avx512VlBroadcastq128: "broadcastq128", Vpbroadcastq, ScalarInt, I64 => I64x2;
            X86Avx512VlBroadcastss128: "broadcastss128", Vbroadcastss, ScalarFloat, F32 => F32x4;
            X86Avx512VlBroadcastd256: "broadcastd256", Vpbroadcastd, ScalarInt, I32 => I32x8;
            X86Avx512VlBroadcastq256: "broadcastq256", Vpbroadcastq, ScalarInt, I64 => I64x4;
            X86Avx512VlBroadcastss256: "broadcastss256", Vbroadcastss, ScalarFloat, F32 => F32x8;
            X86Avx512VlBroadcastsd256: "broadcastsd256", Vbroadcastsd, ScalarFloat, F64 => F64x4;
            X86Avx512VlBroadcasti32x4256: "broadcasti32x4_256", Vbroadcasti32x4, BroadcastBlock, Vector(I32x4) => I32x8;
            X86Avx512VlExtracti32x4256: "extracti32x4_256", Vextracti32x4, ExtractBlock, Vector(I32x8) => I32x4;
            X86Avx512VlInserti32x4256: "inserti32x4_256", Vinserti32x4, InsertBlock, Vector(I32x4) => I32x8;
            X86Avx512VlBroadcastf32x4256: "broadcastf32x4_256", Vbroadcastf32x4, BroadcastBlock, Vector(F32x4) => F32x8;
            X86Avx512VlExtractf32x4256: "extractf32x4_256", Vextractf32x4, ExtractBlock, Vector(F32x8) => F32x4;
            X86Avx512VlInsertf32x4256: "insertf32x4_256", Vinsertf32x4, InsertBlock, Vector(F32x4) => F32x8;
        }
    }
}
