//! Masked AVX-512 foundation, VL, CD, and DQ forms.
use super::avx512_forms::{form_name, masked_shape};
use super::{Intrinsic, IntrinsicInfo, Type, VectorType};
use keel_asm_ir::x86::EvexMnemonic;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Core,
    // The masked multiply, divide, sqrt, min and max forms share a lowering path.
    FloatArithmetic,
    // Packed operations include the narrow forms of integer arithmetic and moves.
    Packed,
    Cd,
    DqBinary,
    DqBridge,
}

struct Form {
    group: Group,
    width: u16,
    vector: VectorType,
    opcode: EvexMnemonic,
    info: IntrinsicInfo,
}

impl Form {
    fn operation(&self) -> (EvexMnemonic, VectorType) {
        (self.opcode, self.vector)
    }

    fn vl(&self) -> bool {
        self.width != 512
    }
}

macro_rules! masked_name {
    (Cd, $stem:literal, $width:tt) => {
        concat!("x86_avx512cd_", $stem, stringify!($width))
    };
    (DqBinary, $stem:literal, $width:tt) => {
        concat!("x86_avx512dq_", $stem, stringify!($width))
    };
    (DqBridge, $stem:literal, $width:tt) => {
        masked_name!(DqBinary, $stem, $width)
    };
    ($group:ident, $stem:literal, $width:tt) => {
        form_name!($stem, $width)
    };
}

macro_rules! signature {
    (ToMask, $v:ident, $m:expr) => {
        (&[$v], &[$m])
    };
    (FromMask, $v:ident, $m:expr) => {
        (&[$m], &[$v])
    };
    (FromWordMask, $v:ident, $m:expr) => {
        (&[Type::I16], &[$v])
    };
    (MergeUnary, $v:ident, $m:expr) => {
        (&[$v, $m, $v], &[$v])
    };
    (MergeBinary, $v:ident, $m:expr) => {
        (&[$v, $m, $v, $v], &[$v])
    };
    (RoundedUnary, $v:ident, $m:expr) => {
        (&[$v, $m, $v, Type::I32], &[$v])
    };
    (RoundedBinary, $v:ident, $m:expr) => {
        (&[$v, $m, $v, $v, Type::I32], &[$v])
    };
    (Compare, $v:ident, $m:expr) => {
        (&[$v, $v, Type::I32], &[$m])
    };
    (MaskedCompare, $v:ident, $m:expr) => {
        (&[$v, $v, $m, Type::I32], &[$m])
    };
    (RoundedCompare, $v:ident, $m:expr) => {
        (&[$v, $v, $m, Type::I32, Type::I32], &[$m])
    };
    (Load, $v:ident, $m:expr) => {
        (&[Type::Ptr, $v, $m], &[$v])
    };
    (Store, $v:ident, $m:expr) => {
        (&[Type::Ptr, $v, $m], &[])
    };
    (Blend, $v:ident, $m:expr) => {
        (&[$m, $v, $v], &[$v])
    };
    (StreamLoad, $v:ident, $m:expr) => {
        (&[Type::Ptr], &[$v])
    };
    (StreamStore, $v:ident, $m:expr) => {
        (&[Type::Ptr, $v], &[])
    };
}

// A row shares the opcode and operand arrangement across the listed widths.
macro_rules! forms {
    ($id:expr; $($group:ident, $lane:ident {
        $($kind:ident, $opcode:ident, $stem:literal, $pure:literal =>
            [$($width:tt: $variant:ident),+];)+
    })+) => {
        Some(match $id {
            $($($(
                Intrinsic::$variant => {
                    const SHAPE: (VectorType, Type) = masked_shape($width, Type::$lane);
                    const V: Type = Type::Vector(SHAPE.0);
                    const SIGNATURE: (&[Type], &[Type]) = signature!($kind, V, SHAPE.1);
                    &Form {
                        group: Group::$group,
                        width: $width,
                        vector: SHAPE.0,
                        opcode: EvexMnemonic::$opcode,
                        info: IntrinsicInfo {
                            name: masked_name!($group, $stem, $width),
                            params: SIGNATURE.0,
                            returns: SIGNATURE.1,
                            pure: $pure,
                        },
                    }
                },
            )+)+)+
            _ => return None,
        })
    };
}

fn form(id: Intrinsic) -> Option<&'static Form> {
    forms! { id;
        Core, I32 {
            Compare, Vpcmpd, "cmpd", true => [512: X86Avx512Cmpd];
            Compare, Vpcmpud, "cmpud", true => [512: X86Avx512Cmpud];
            MergeBinary, Vpaddd, "maskaddd", true => [
                128: X86Avx512VlMaskAddd128, 256: X86Avx512VlMaskAddd256, 512: X86Avx512MaskAddd
            ];
            MergeBinary, Vpsubd, "masksubd", true => [
                128: X86Avx512VlMaskSubd128, 256: X86Avx512VlMaskSubd256, 512: X86Avx512MaskSubd
            ];
            Load, Vmovdqu32, "maskloadd", false => [
                128: X86Avx512VlMaskLoadd128, 256: X86Avx512VlMaskLoadd256, 512: X86Avx512MaskLoadd
            ];
            Store, Vmovdqu32, "maskstored", false => [
                128: X86Avx512VlMaskStored128, 256: X86Avx512VlMaskStored256, 512: X86Avx512MaskStored
            ];
            MaskedCompare, Vpcmpd, "cmpd", true => [128: X86Avx512VlCmpd128, 256: X86Avx512VlCmpd256];
            MaskedCompare, Vpcmpud, "cmpud", true => [128: X86Avx512VlCmpud128, 256: X86Avx512VlCmpud256];
        }
        Core, I64 {
            Compare, Vpcmpq, "cmpq", true => [512: X86Avx512Cmpq];
            Compare, Vpcmpuq, "cmpuq", true => [512: X86Avx512Cmpuq];
            MergeBinary, Vpaddq, "maskaddq", true => [
                128: X86Avx512VlMaskAddq128, 256: X86Avx512VlMaskAddq256, 512: X86Avx512MaskAddq
            ];
            MergeBinary, Vpsubq, "masksubq", true => [
                128: X86Avx512VlMaskSubq128, 256: X86Avx512VlMaskSubq256, 512: X86Avx512MaskSubq
            ];
            Load, Vmovdqu64, "maskloadq", false => [
                128: X86Avx512VlMaskLoadq128, 256: X86Avx512VlMaskLoadq256, 512: X86Avx512MaskLoadq
            ];
            Store, Vmovdqu64, "maskstoreq", false => [
                128: X86Avx512VlMaskStoreq128, 256: X86Avx512VlMaskStoreq256, 512: X86Avx512MaskStoreq
            ];
            MaskedCompare, Vpcmpq, "cmpq", true => [128: X86Avx512VlCmpq128, 256: X86Avx512VlCmpq256];
            MaskedCompare, Vpcmpuq, "cmpuq", true => [128: X86Avx512VlCmpuq128, 256: X86Avx512VlCmpuq256];
        }
        Core, F32 {
            MergeBinary, Vaddps, "maskaddps", false => [
                128: X86Avx512VlMaskAddps128, 256: X86Avx512VlMaskAddps256, 512: X86Avx512MaskAddps
            ];
            MergeBinary, Vsubps, "masksubps", false => [
                128: X86Avx512VlMaskSubps128, 256: X86Avx512VlMaskSubps256, 512: X86Avx512MaskSubps
            ];
            Load, Vmovups, "maskloadps", false => [
                128: X86Avx512VlMaskLoadps128, 256: X86Avx512VlMaskLoadps256, 512: X86Avx512MaskLoadps
            ];
            Store, Vmovups, "maskstoreps", false => [
                128: X86Avx512VlMaskStoreps128, 256: X86Avx512VlMaskStoreps256, 512: X86Avx512MaskStoreps
            ];
            MaskedCompare, Vcmpps, "cmpps", false => [
                128: X86Avx512VlCmpps128, 256: X86Avx512VlCmpps256, 512: X86Avx512Cmpps
            ];
            RoundedCompare, Vcmpps, "cmproundps", false => [512: X86Avx512CmpRoundps];
        }
        Core, F64 {
            MergeBinary, Vaddpd, "maskaddpd", false => [
                128: X86Avx512VlMaskAddpd128, 256: X86Avx512VlMaskAddpd256, 512: X86Avx512MaskAddpd
            ];
            MergeBinary, Vsubpd, "masksubpd", false => [
                128: X86Avx512VlMaskSubpd128, 256: X86Avx512VlMaskSubpd256, 512: X86Avx512MaskSubpd
            ];
            Load, Vmovupd, "maskloadpd", false => [
                128: X86Avx512VlMaskLoadpd128, 256: X86Avx512VlMaskLoadpd256, 512: X86Avx512MaskLoadpd
            ];
            Store, Vmovupd, "maskstorepd", false => [
                128: X86Avx512VlMaskStorepd128, 256: X86Avx512VlMaskStorepd256, 512: X86Avx512MaskStorepd
            ];
            MaskedCompare, Vcmppd, "cmppd", false => [
                128: X86Avx512VlCmppd128, 256: X86Avx512VlCmppd256, 512: X86Avx512Cmppd
            ];
            RoundedCompare, Vcmppd, "cmproundpd", false => [512: X86Avx512CmpRoundpd];
        }
        FloatArithmetic, F32 {
            MergeBinary, Vmulps, "maskmulps", false => [
                128: X86Avx512VlMaskMulps128, 256: X86Avx512VlMaskMulps256, 512: X86Avx512MaskMulps
            ];
            MergeBinary, Vdivps, "maskdivps", false => [
                128: X86Avx512VlMaskDivps128, 256: X86Avx512VlMaskDivps256, 512: X86Avx512MaskDivps
            ];
            MergeUnary, Vsqrtps, "masksqrtps", false => [
                128: X86Avx512VlMaskSqrtps128, 256: X86Avx512VlMaskSqrtps256, 512: X86Avx512MaskSqrtps
            ];
            MergeBinary, Vminps, "maskminps", false => [128: X86Avx512VlMaskMinps128, 256: X86Avx512VlMaskMinps256];
            MergeBinary, Vmaxps, "maskmaxps", false => [128: X86Avx512VlMaskMaxps128, 256: X86Avx512VlMaskMaxps256];
        }
        FloatArithmetic, F64 {
            MergeBinary, Vmulpd, "maskmulpd", false => [
                128: X86Avx512VlMaskMulpd128, 256: X86Avx512VlMaskMulpd256, 512: X86Avx512MaskMulpd
            ];
            MergeBinary, Vdivpd, "maskdivpd", false => [
                128: X86Avx512VlMaskDivpd128, 256: X86Avx512VlMaskDivpd256, 512: X86Avx512MaskDivpd
            ];
            MergeUnary, Vsqrtpd, "masksqrtpd", false => [
                128: X86Avx512VlMaskSqrtpd128, 256: X86Avx512VlMaskSqrtpd256, 512: X86Avx512MaskSqrtpd
            ];
            MergeBinary, Vminpd, "maskminpd", false => [128: X86Avx512VlMaskMinpd128, 256: X86Avx512VlMaskMinpd256];
            MergeBinary, Vmaxpd, "maskmaxpd", false => [128: X86Avx512VlMaskMaxpd128, 256: X86Avx512VlMaskMaxpd256];
        }
        Packed, I32 {
            MergeBinary, Vpmulld, "maskmulld", true => [
                128: X86Avx512VlMaskMulld128, 256: X86Avx512VlMaskMulld256, 512: X86Avx512MaskMulld
            ];
            MergeBinary, Vpminsd, "maskminsd", true => [
                128: X86Avx512VlMaskMinsd128, 256: X86Avx512VlMaskMinsd256, 512: X86Avx512MaskMinsd
            ];
            MergeBinary, Vpminud, "maskminud", true => [
                128: X86Avx512VlMaskMinud128, 256: X86Avx512VlMaskMinud256, 512: X86Avx512MaskMinud
            ];
            MergeBinary, Vpmaxsd, "maskmaxsd", true => [
                128: X86Avx512VlMaskMaxsd128, 256: X86Avx512VlMaskMaxsd256, 512: X86Avx512MaskMaxsd
            ];
            MergeBinary, Vpmaxud, "maskmaxud", true => [
                128: X86Avx512VlMaskMaxud128, 256: X86Avx512VlMaskMaxud256, 512: X86Avx512MaskMaxud
            ];
            MergeBinary, Vpandd, "maskandd", true => [
                128: X86Avx512VlMaskAndd128, 256: X86Avx512VlMaskAndd256, 512: X86Avx512MaskAndd
            ];
            MergeBinary, Vpandnd, "maskandnd", true => [
                128: X86Avx512VlMaskAndnd128, 256: X86Avx512VlMaskAndnd256, 512: X86Avx512MaskAndnd
            ];
            MergeBinary, Vpord, "maskord", true => [
                128: X86Avx512VlMaskOrd128, 256: X86Avx512VlMaskOrd256, 512: X86Avx512MaskOrd
            ];
            MergeBinary, Vpxord, "maskxord", true => [
                128: X86Avx512VlMaskXord128, 256: X86Avx512VlMaskXord256, 512: X86Avx512MaskXord
            ];
            MergeUnary, Vmovdqu32, "maskmoved", true => [
                128: X86Avx512VlMaskMoved128, 256: X86Avx512VlMaskMoved256, 512: X86Avx512MaskMoved
            ];
            Blend, Vpblendmd, "blendd", true => [512: X86Avx512Blendd];
            Load, Vmovdqa32, "maskalignedloadd", false => [512: X86Avx512MaskAlignedLoadd];
            Store, Vmovdqa32, "maskalignedstored", false => [512: X86Avx512MaskAlignedStored];
        }
        Packed, I64 {
            MergeBinary, Vpminsq, "maskminsq", true => [
                128: X86Avx512VlMaskMinsq128, 256: X86Avx512VlMaskMinsq256, 512: X86Avx512MaskMinsq
            ];
            MergeBinary, Vpminuq, "maskminuq", true => [
                128: X86Avx512VlMaskMinuq128, 256: X86Avx512VlMaskMinuq256, 512: X86Avx512MaskMinuq
            ];
            MergeBinary, Vpmaxsq, "maskmaxsq", true => [
                128: X86Avx512VlMaskMaxsq128, 256: X86Avx512VlMaskMaxsq256, 512: X86Avx512MaskMaxsq
            ];
            MergeBinary, Vpmaxuq, "maskmaxuq", true => [
                128: X86Avx512VlMaskMaxuq128, 256: X86Avx512VlMaskMaxuq256, 512: X86Avx512MaskMaxuq
            ];
            MergeBinary, Vpandq, "maskandq", true => [
                128: X86Avx512VlMaskAndq128, 256: X86Avx512VlMaskAndq256, 512: X86Avx512MaskAndq
            ];
            MergeBinary, Vpandnq, "maskandnq", true => [
                128: X86Avx512VlMaskAndnq128, 256: X86Avx512VlMaskAndnq256, 512: X86Avx512MaskAndnq
            ];
            MergeBinary, Vporq, "maskorq", true => [
                128: X86Avx512VlMaskOrq128, 256: X86Avx512VlMaskOrq256, 512: X86Avx512MaskOrq
            ];
            MergeBinary, Vpxorq, "maskxorq", true => [
                128: X86Avx512VlMaskXorq128, 256: X86Avx512VlMaskXorq256, 512: X86Avx512MaskXorq
            ];
            MergeUnary, Vmovdqu64, "maskmoveq", true => [
                128: X86Avx512VlMaskMoveq128, 256: X86Avx512VlMaskMoveq256, 512: X86Avx512MaskMoveq
            ];
            Blend, Vpblendmq, "blendq", true => [512: X86Avx512Blendq];
            Load, Vmovdqa64, "maskalignedloadq", false => [512: X86Avx512MaskAlignedLoadq];
            Store, Vmovdqa64, "maskalignedstoreq", false => [512: X86Avx512MaskAlignedStoreq];
            StreamLoad, Vmovntdqa, "streamloaddq", false => [512: X86Avx512StreamLoaddq];
            StreamStore, Vmovntdq, "streamstoredq", false => [512: X86Avx512StreamStoredq];
        }
        Packed, F32 {
            MergeUnary, Vmovdqu32, "maskmoveps", true => [
                128: X86Avx512VlMaskMoveps128, 256: X86Avx512VlMaskMoveps256, 512: X86Avx512MaskMoveps
            ];
            RoundedBinary, Vaddps, "maskaddroundps", false => [512: X86Avx512MaskAddRoundps];
            RoundedBinary, Vsubps, "masksubroundps", false => [512: X86Avx512MaskSubRoundps];
            RoundedBinary, Vmulps, "maskmulroundps", false => [512: X86Avx512MaskMulRoundps];
            RoundedBinary, Vdivps, "maskdivroundps", false => [512: X86Avx512MaskDivRoundps];
            RoundedUnary, Vsqrtps, "masksqrtroundps", false => [512: X86Avx512MaskSqrtRoundps];
            RoundedBinary, Vminps, "maskminps", false => [512: X86Avx512MaskMinps];
            RoundedBinary, Vmaxps, "maskmaxps", false => [512: X86Avx512MaskMaxps];
            Blend, Vblendmps, "blendps", true => [512: X86Avx512Blendps];
            Load, Vmovaps, "maskalignedloadps", false => [512: X86Avx512MaskAlignedLoadps];
            Store, Vmovaps, "maskalignedstoreps", false => [512: X86Avx512MaskAlignedStoreps];
            StreamStore, Vmovntps, "streamstoreps", false => [512: X86Avx512StreamStoreps];
        }
        Packed, F64 {
            MergeUnary, Vmovdqu64, "maskmovepd", true => [
                128: X86Avx512VlMaskMovepd128, 256: X86Avx512VlMaskMovepd256, 512: X86Avx512MaskMovepd
            ];
            RoundedBinary, Vaddpd, "maskaddroundpd", false => [512: X86Avx512MaskAddRoundpd];
            RoundedBinary, Vsubpd, "masksubroundpd", false => [512: X86Avx512MaskSubRoundpd];
            RoundedBinary, Vmulpd, "maskmulroundpd", false => [512: X86Avx512MaskMulRoundpd];
            RoundedBinary, Vdivpd, "maskdivroundpd", false => [512: X86Avx512MaskDivRoundpd];
            RoundedUnary, Vsqrtpd, "masksqrtroundpd", false => [512: X86Avx512MaskSqrtRoundpd];
            RoundedBinary, Vminpd, "maskminpd", false => [512: X86Avx512MaskMinpd];
            RoundedBinary, Vmaxpd, "maskmaxpd", false => [512: X86Avx512MaskMaxpd];
            Blend, Vblendmpd, "blendpd", true => [512: X86Avx512Blendpd];
            Load, Vmovapd, "maskalignedloadpd", false => [512: X86Avx512MaskAlignedLoadpd];
            Store, Vmovapd, "maskalignedstorepd", false => [512: X86Avx512MaskAlignedStorepd];
            StreamStore, Vmovntpd, "streamstorepd", false => [512: X86Avx512StreamStorepd];
        }
        Cd, I32 {
            MergeUnary, Vpconflictd, "maskconflictd", true => [
                128: X86Avx512CdMaskConflictd128, 256: X86Avx512CdMaskConflictd256, 512: X86Avx512CdMaskConflictd512
            ];
            MergeUnary, Vplzcntd, "masklzcntd", true => [
                128: X86Avx512CdMaskLzcntd128, 256: X86Avx512CdMaskLzcntd256, 512: X86Avx512CdMaskLzcntd512
            ];
            FromWordMask, Vpbroadcastmw2d, "broadcastmw", true => [
                128: X86Avx512CdBroadcastmw128, 256: X86Avx512CdBroadcastmw256, 512: X86Avx512CdBroadcastmw512
            ];
        }
        Cd, I64 {
            MergeUnary, Vpconflictq, "maskconflictq", true => [
                128: X86Avx512CdMaskConflictq128, 256: X86Avx512CdMaskConflictq256, 512: X86Avx512CdMaskConflictq512
            ];
            MergeUnary, Vplzcntq, "masklzcntq", true => [
                128: X86Avx512CdMaskLzcntq128, 256: X86Avx512CdMaskLzcntq256, 512: X86Avx512CdMaskLzcntq512
            ];
            FromMask, Vpbroadcastmb2q, "broadcastmb", true => [
                128: X86Avx512CdBroadcastmb128, 256: X86Avx512CdBroadcastmb256, 512: X86Avx512CdBroadcastmb512
            ];
        }
        DqBinary, I64 {
            MergeBinary, Vpmullq, "mulloq", true => [
                128: X86Avx512DqMulloq128, 256: X86Avx512DqMulloq256, 512: X86Avx512DqMulloq512
            ];
        }
        DqBinary, F32 {
            MergeBinary, Vandps, "andps", true => [
                128: X86Avx512DqAndps128, 256: X86Avx512DqAndps256, 512: X86Avx512DqAndps512
            ];
            MergeBinary, Vandnps, "andnps", true => [
                128: X86Avx512DqAndnps128, 256: X86Avx512DqAndnps256, 512: X86Avx512DqAndnps512
            ];
            MergeBinary, Vorps, "orps", true => [
                128: X86Avx512DqOrps128, 256: X86Avx512DqOrps256, 512: X86Avx512DqOrps512
            ];
            MergeBinary, Vxorps, "xorps", true => [
                128: X86Avx512DqXorps128, 256: X86Avx512DqXorps256, 512: X86Avx512DqXorps512
            ];
        }
        DqBinary, F64 {
            MergeBinary, Vandpd, "andpd", true => [
                128: X86Avx512DqAndpd128, 256: X86Avx512DqAndpd256, 512: X86Avx512DqAndpd512
            ];
            MergeBinary, Vandnpd, "andnpd", true => [
                128: X86Avx512DqAndnpd128, 256: X86Avx512DqAndnpd256, 512: X86Avx512DqAndnpd512
            ];
            MergeBinary, Vorpd, "orpd", true => [
                128: X86Avx512DqOrpd128, 256: X86Avx512DqOrpd256, 512: X86Avx512DqOrpd512
            ];
            MergeBinary, Vxorpd, "xorpd", true => [
                128: X86Avx512DqXorpd128, 256: X86Avx512DqXorpd256, 512: X86Avx512DqXorpd512
            ];
        }
        DqBridge, I32 {
            ToMask, Vpmovd2m, "movd2m", true => [
                128: X86Avx512DqMovd2m128, 256: X86Avx512DqMovd2m256, 512: X86Avx512DqMovd2m512
            ];
            FromMask, Vpmovm2d, "movm2d", true => [
                128: X86Avx512DqMovm2d128, 256: X86Avx512DqMovm2d256, 512: X86Avx512DqMovm2d512
            ];
        }
        DqBridge, I64 {
            ToMask, Vpmovq2m, "movq2m", true => [
                128: X86Avx512DqMovq2m128, 256: X86Avx512DqMovq2m256, 512: X86Avx512DqMovq2m512
            ];
            FromMask, Vpmovm2q, "movm2q", true => [
                128: X86Avx512DqMovm2q128, 256: X86Avx512DqMovm2q256, 512: X86Avx512DqMovm2q512
            ];
        }
    }
}

pub(super) fn info(id: Intrinsic) -> IntrinsicInfo {
    IntrinsicInfo {
        ..form(id).expect("masked AVX-512 descriptor").info
    }
}

impl Intrinsic {
    pub fn is_x86_avx512_mask(self) -> bool {
        matches!(self, crate::x86_intrinsics!(avx512_mask))
    }

    pub fn is_x86_avx512_compare(self) -> bool {
        form(self).is_some_and(|f| {
            f.group == Group::Core
                && !f.vl()
                && matches!(
                    f.opcode,
                    EvexMnemonic::Vpcmpd
                        | EvexMnemonic::Vpcmpq
                        | EvexMnemonic::Vpcmpud
                        | EvexMnemonic::Vpcmpuq
                )
        })
    }

    /// Raw AVX512F floating operations with scalar lane masks.
    pub fn is_x86_avx512_float_mask(self) -> bool {
        form(self).is_some_and(|f| {
            matches!(f.group, Group::Core | Group::FloatArithmetic)
                && !f.vl()
                && f.vector.lane_type().is_float()
        })
    }

    /// The 128- and 256-bit masked core requires both AVX512F and AVX512VL.
    pub fn is_x86_avx512_vl_core(self) -> bool {
        form(self).is_some_and(|f| f.group == Group::Core && f.vl())
    }

    /// Shared masked opcode. Operand types determine the physical vector width.
    pub fn x86_avx512_mask_opcode(self) -> Option<EvexMnemonic> {
        form(self)
            .filter(|f| f.group != Group::DqBridge && (f.group != Group::Packed || f.vl()))
            .map(|f| f.opcode)
    }

    pub fn x86_avx512_packed_opcode(self) -> Option<EvexMnemonic> {
        form(self)
            .filter(|f| f.group == Group::Packed && !f.vl())
            .map(|f| f.opcode)
    }

    /// Raw VL floating operation with its explicit container shape.
    pub fn x86_avx512_vl_float_arithmetic(self) -> Option<(EvexMnemonic, VectorType)> {
        form(self)
            .filter(|f| f.group == Group::FloatArithmetic && f.vl())
            .map(Form::operation)
    }

    /// Explicit operation and container for pure VL integer arithmetic and moves.
    pub fn x86_avx512_vl_integer_move(self) -> Option<(EvexMnemonic, VectorType)> {
        form(self)
            .filter(|f| f.group == Group::Packed && f.vl())
            .map(Form::operation)
    }

    /// DQ sign-bit extraction and zero/all-one lane expansion.
    pub fn x86_avx512_dq_bridge(self) -> Option<(EvexMnemonic, VectorType)> {
        form(self)
            .filter(|f| f.group == Group::DqBridge)
            .map(Form::operation)
    }

    /// Conflict detection, packed leading-zero count and mask broadcasts, requiring AVX512CD.
    pub fn x86_avx512_cd(self) -> Option<(EvexMnemonic, VectorType)> {
        form(self)
            .filter(|f| f.group == Group::Cd)
            .map(Form::operation)
    }

    /// Pure DQ multiplication and floating-container bitwise operations.
    pub fn x86_avx512_dq_opcode(self) -> Option<(EvexMnemonic, VectorType)> {
        form(self)
            .filter(|f| f.group == Group::DqBinary)
            .map(Form::operation)
    }
}
