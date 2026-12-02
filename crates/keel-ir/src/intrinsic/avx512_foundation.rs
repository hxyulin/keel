//! Masked AVX512F transfers with shared IR signatures and encoded operand sizes.
use super::{Intrinsic, IntrinsicInfo, Type, VectorType};
use Type::{F32, F64, I8, I16, I32, I64, Ptr, Vector};
use VectorType::*;
use keel_asm_ir::x86::EvexMnemonic;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Memory {
    Load(u16),
    Store(u16),
}

pub(super) struct Form {
    pub info: IntrinsicInfo,
    pub opcode: EvexMnemonic,
    pub memory: Option<Memory>,
    pub control: Option<(usize, i64)>,
}

impl Form {
    pub fn memory_bytes(self) -> Option<u16> {
        self.memory.map(|memory| match memory {
            Memory::Load(bytes) | Memory::Store(bytes) => bytes,
        })
    }
}

macro_rules! form {
    ($name:expr, $op:ident, $params:expr => $returns:expr, $memory:expr, $control:expr) => {{
        let memory: Option<Memory> = $memory;
        Form {
            info: IntrinsicInfo {
                name: $name,
                params: &$params,
                returns: &$returns,
                pure: memory.is_none(),
            },
            opcode: EvexMnemonic::$op,
            memory,
            control: $control,
        }
    }};
}

pub(super) fn integer_convert(id: Intrinsic) -> Option<Form> {
    macro_rules! conversions {
        ($(
            $wide:ident, $narrow:ident, $mask:ident, $bytes:literal {
                widen { $($wstem:literal, $wop:ident: $wreg:ident, $load:ident;)* }
                narrow { $($nstem:literal, $nop:ident: $nreg:ident, $store:ident;)* }
            }
        )+) => {
            Some(match id {
                $(
                    $(
                        Intrinsic::$wreg => form!(concat!("x86_avx512_mask", $wstem), $wop,
                            [Vector($wide), $mask, Vector($narrow)] => [Vector($wide)], None, None),
                        Intrinsic::$load => form!(concat!("x86_avx512_maskload", $wstem), $wop,
                            [Ptr, Vector($wide), $mask] => [Vector($wide)], Some(Memory::Load($bytes)), None),
                    )*
                    $(
                        Intrinsic::$nreg => form!(concat!("x86_avx512_mask", $nstem), $nop,
                            [Vector($narrow), $mask, Vector($wide)] => [Vector($narrow)], None, None),
                        Intrinsic::$store => form!(concat!("x86_avx512_maskstore", $nstem), $nop,
                            [Ptr, Vector($wide), $mask] => [], Some(Memory::Store($bytes)), None),
                    )*
                )+
                _ => return None,
            })
        };
    }
    // Narrow register containers round up to 128 bits. Memory keeps its
    // encoded size, including the 8-byte forms.
    conversions! {
        I32x16, I8x16, I16, 16 {
            widen {
                "pmovsxbd", Vpmovsxbd: X86Avx512MaskPmovsxbd, X86Avx512MaskLoadPmovsxbd;
                "pmovzxbd", Vpmovzxbd: X86Avx512MaskPmovzxbd, X86Avx512MaskLoadPmovzxbd;
            }
            narrow {
                "pmovdb", Vpmovdb: X86Avx512MaskPmovdb, X86Avx512MaskStorePmovdb;
                "pmovsdb", Vpmovsdb: X86Avx512MaskPmovsdb, X86Avx512MaskStorePmovsdb;
                "pmovusdb", Vpmovusdb: X86Avx512MaskPmovusdb, X86Avx512MaskStorePmovusdb;
            }
        }
        I32x16, I16x16, I16, 32 {
            widen {
                "pmovsxwd", Vpmovsxwd: X86Avx512MaskPmovsxwd, X86Avx512MaskLoadPmovsxwd;
                "pmovzxwd", Vpmovzxwd: X86Avx512MaskPmovzxwd, X86Avx512MaskLoadPmovzxwd;
            }
            narrow {
                "pmovdw", Vpmovdw: X86Avx512MaskPmovdw, X86Avx512MaskStorePmovdw;
                "pmovsdw", Vpmovsdw: X86Avx512MaskPmovsdw, X86Avx512MaskStorePmovsdw;
                "pmovusdw", Vpmovusdw: X86Avx512MaskPmovusdw, X86Avx512MaskStorePmovusdw;
            }
        }
        I64x8, I8x16, I8, 8 {
            widen {
                "pmovsxbq", Vpmovsxbq: X86Avx512MaskPmovsxbq, X86Avx512MaskLoadPmovsxbq;
                "pmovzxbq", Vpmovzxbq: X86Avx512MaskPmovzxbq, X86Avx512MaskLoadPmovzxbq;
            }
            narrow {
                "pmovqb", Vpmovqb: X86Avx512MaskPmovqb, X86Avx512MaskStorePmovqb;
                "pmovsqb", Vpmovsqb: X86Avx512MaskPmovsqb, X86Avx512MaskStorePmovsqb;
                "pmovusqb", Vpmovusqb: X86Avx512MaskPmovusqb, X86Avx512MaskStorePmovusqb;
            }
        }
        I64x8, I16x8, I8, 16 {
            widen {
                "pmovsxwq", Vpmovsxwq: X86Avx512MaskPmovsxwq, X86Avx512MaskLoadPmovsxwq;
                "pmovzxwq", Vpmovzxwq: X86Avx512MaskPmovzxwq, X86Avx512MaskLoadPmovzxwq;
            }
            narrow {
                "pmovqw", Vpmovqw: X86Avx512MaskPmovqw, X86Avx512MaskStorePmovqw;
                "pmovsqw", Vpmovsqw: X86Avx512MaskPmovsqw, X86Avx512MaskStorePmovsqw;
                "pmovusqw", Vpmovusqw: X86Avx512MaskPmovusqw, X86Avx512MaskStorePmovusqw;
            }
        }
        I64x8, I32x8, I8, 32 {
            widen {
                "pmovsxdq", Vpmovsxdq: X86Avx512MaskPmovsxdq, X86Avx512MaskLoadPmovsxdq;
                "pmovzxdq", Vpmovzxdq: X86Avx512MaskPmovzxdq, X86Avx512MaskLoadPmovzxdq;
            }
            narrow {
                "pmovqd", Vpmovqd: X86Avx512MaskPmovqd, X86Avx512MaskStorePmovqd;
                "pmovsqd", Vpmovsqd: X86Avx512MaskPmovsqd, X86Avx512MaskStorePmovsqd;
                "pmovusqd", Vpmovusqd: X86Avx512MaskPmovusqd, X86Avx512MaskStorePmovusqd;
            }
        }
    }
}

pub(super) fn lane(id: Intrinsic) -> Option<Form> {
    macro_rules! transfers {
        (
            shifts { $($sop:ident, $vt:ident, $smask:ident: $imm:ident, $iname:literal, $reg:ident, $rname:literal;)+ }
            scalars { $($sname:literal, $bop:ident, $bwide:ident, $bmask:ident, $scalar:ident, $capacity:literal: $broadcast:ident, $load:ident;)+ }
            blocks { $(
                $stem:literal, $wide:ident, $part:ident, $mask:ident, $bytes:literal, $limit:literal {
                    $bc_op:ident: $bc_reg:ident, $bc_load:ident;
                    $ext_op:ident: $ext_reg:ident, $ext_store:ident;
                    $ins_op:ident: $ins_reg:ident, $ins_load:ident;
                }
            )+ }
        ) => {
            Some(match id {
                $(
                    Intrinsic::$imm => form!(concat!("x86_avx512_mask", $iname), $sop,
                        [Vector($vt), $smask, Vector($vt), I32] => [Vector($vt)], None, Some((3, 255))),
                    Intrinsic::$reg => form!(concat!("x86_avx512_mask", $rname), $sop,
                        [Vector($vt), $smask, Vector($vt), Vector(I64x2)] => [Vector($vt)], None, None),
                )+
                $(
                    Intrinsic::$broadcast => form!(concat!("x86_avx512_mask", $sname), $bop,
                        [Vector($bwide), $bmask, $scalar] => [Vector($bwide)], None, None),
                    Intrinsic::$load => form!(concat!("x86_avx512_maskload", $sname), $bop,
                        [Ptr, Vector($bwide), $bmask] => [Vector($bwide)], Some(Memory::Load($capacity)), None),
                )+
                $(
                    Intrinsic::$bc_reg => form!(concat!("x86_avx512_maskbroadcast", $stem), $bc_op,
                        [Vector($wide), $mask, Vector($part)] => [Vector($wide)], None, None),
                    Intrinsic::$bc_load => form!(concat!("x86_avx512_maskloadbroadcast", $stem), $bc_op,
                        [Ptr, Vector($wide), $mask] => [Vector($wide)], Some(Memory::Load($bytes)), None),
                    Intrinsic::$ext_reg => form!(concat!("x86_avx512_maskextract", $stem), $ext_op,
                        [Vector($part), I8, Vector($wide), I32] => [Vector($part)], None, Some((3, $limit))),
                    Intrinsic::$ext_store => form!(concat!("x86_avx512_maskstoreextract", $stem), $ext_op,
                        [Ptr, Vector($wide), I8, I32] => [], Some(Memory::Store($bytes)), Some((3, $limit))),
                    Intrinsic::$ins_reg => form!(concat!("x86_avx512_maskinsert", $stem), $ins_op,
                        [Vector($wide), $mask, Vector($wide), Vector($part), I32] => [Vector($wide)], None, Some((4, $limit))),
                    Intrinsic::$ins_load => form!(concat!("x86_avx512_maskloadinsert", $stem), $ins_op,
                        [Ptr, Vector($wide), $mask, Vector($wide), I32] => [Vector($wide)], Some(Memory::Load($bytes)), Some((4, $limit))),
                )+
                _ => return None,
            })
        };
    }
    transfers! {
        shifts {
            Vpslld, I32x16, I16: X86Avx512MaskSllid, "sllid", X86Avx512MaskSlld, "slld";
            Vpsllq, I64x8, I8: X86Avx512MaskSlliq, "slliq", X86Avx512MaskSllq, "sllq";
            Vpsrld, I32x16, I16: X86Avx512MaskSrlid, "srlid", X86Avx512MaskSrld, "srld";
            Vpsrlq, I64x8, I8: X86Avx512MaskSrliq, "srliq", X86Avx512MaskSrlq, "srlq";
            Vpsrad, I32x16, I16: X86Avx512MaskSraid, "sraid", X86Avx512MaskSrad, "srad";
            Vpsraq, I64x8, I8: X86Avx512MaskSraiq, "sraiq", X86Avx512MaskSraq, "sraq";
        }
        scalars {
            "pbroadcastd", Vpbroadcastd, I32x16, I16, I32, 4: X86Avx512MaskPbroadcastd, X86Avx512MaskLoadPbroadcastd;
            "pbroadcastq", Vpbroadcastq, I64x8, I8, I64, 8: X86Avx512MaskPbroadcastq, X86Avx512MaskLoadPbroadcastq;
            "broadcastss", Vbroadcastss, F32x16, I16, F32, 4: X86Avx512MaskBroadcastss, X86Avx512MaskLoadBroadcastss;
            "broadcastsd", Vbroadcastsd, F64x8, I8, F64, 8: X86Avx512MaskBroadcastsd, X86Avx512MaskLoadBroadcastsd;
        }
        blocks {
            "i32x4", I32x16, I32x4, I16, 16, 3 {
                Vbroadcasti32x4: X86Avx512MaskBroadcasti32x4, X86Avx512MaskLoadBroadcasti32x4;
                Vextracti32x4: X86Avx512MaskExtracti32x4, X86Avx512MaskStoreExtracti32x4;
                Vinserti32x4: X86Avx512MaskInserti32x4, X86Avx512MaskLoadInserti32x4;
            }
            "i64x4", I64x8, I64x4, I8, 32, 1 {
                Vbroadcasti64x4: X86Avx512MaskBroadcasti64x4, X86Avx512MaskLoadBroadcasti64x4;
                Vextracti64x4: X86Avx512MaskExtracti64x4, X86Avx512MaskStoreExtracti64x4;
                Vinserti64x4: X86Avx512MaskInserti64x4, X86Avx512MaskLoadInserti64x4;
            }
            "f32x4", F32x16, F32x4, I16, 16, 3 {
                Vbroadcastf32x4: X86Avx512MaskBroadcastf32x4, X86Avx512MaskLoadBroadcastf32x4;
                Vextractf32x4: X86Avx512MaskExtractf32x4, X86Avx512MaskStoreExtractf32x4;
                Vinsertf32x4: X86Avx512MaskInsertf32x4, X86Avx512MaskLoadInsertf32x4;
            }
            "f64x4", F64x8, F64x4, I8, 32, 1 {
                Vbroadcastf64x4: X86Avx512MaskBroadcastf64x4, X86Avx512MaskLoadBroadcastf64x4;
                Vextractf64x4: X86Avx512MaskExtractf64x4, X86Avx512MaskStoreExtractf64x4;
                Vinsertf64x4: X86Avx512MaskInsertf64x4, X86Avx512MaskLoadInsertf64x4;
            }
        }
    }
}
