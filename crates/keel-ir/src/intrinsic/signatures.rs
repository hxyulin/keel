//! Call signatures for intrinsics. Forms with the same signature share a declaration.
use super::{
    Intrinsic, IntrinsicInfo, X86Avx512BwConvertKind, X86Avx512BwKind, X86Avx512VlPackKind,
};
use crate::Type;
use crate::Type::{F80, I8, I16, I32, I64, I128, Ptr, Vector};
use crate::VectorType::{
    BF16x4, BF16x8, BF16x16, BF16x32, F16x8, F16x16, F16x32, F32x4, F32x8, F32x16, F64x2, F64x4,
    F64x8, I8x16, I8x32, I8x64, I16x8, I16x16, I16x32, I32x4, I32x8, I32x16, I64x2, I64x4, I64x8,
};

macro_rules! signatures {
    (
        $intrinsic:ident;
        descriptors { $($pattern:pat => $info:expr,)+ }
        forms {
            $($family:ident => $method:ident($missing:literal), |$form:pat_param| $form_pure:expr;)+
        }
        $($params:expr => $returns:expr, pure = $pure:literal {
            $($id:ident => $name:literal,)+
        })+
    ) => {
        impl Intrinsic {
            pub fn info($intrinsic) -> IntrinsicInfo {
                let (name, params, returns, pure): (_, &'static [Type], &'static [Type], _) =
                    match $intrinsic {
                        $($pattern => $info,)+
                        $(crate::x86_intrinsics!($family) => {
                            let descriptor = $intrinsic.$method().expect($missing);
                            let $form = &descriptor;
                            (descriptor.name, descriptor.params, descriptor.returns, $form_pure)
                        },)+
                        $($(Self::$id => ($name, &$params, &$returns, $pure),)+)+
                    };
                IntrinsicInfo { name, params, returns, pure }
            }
        }
    };
}

signatures! {
    self;
    descriptors {
        crate::x86_intrinsics!(packed_pair)
        | crate::x86_intrinsics!(packed_shift)
        | crate::x86_intrinsics!(packed_search)
        | crate::x86_intrinsics!(sign_blend) => return super::x86_packed::info(self),
        crate::x86_intrinsics!(raw_fp_convert)
        | crate::x86_intrinsics!(fp_compare)
        | crate::x86_intrinsics!(pure_bits)
        | crate::x86_intrinsics!(fp_misc)
        | crate::x86_intrinsics!(legacy_raw_fp_convert)
        | crate::x86_intrinsics!(legacy_fp_misc) => return super::x86_float::info(self),
        crate::x86_intrinsics!(avx512_mask)
        | crate::x86_intrinsics!(avx512_packed)
        | crate::x86_intrinsics!(avx512_dq_bridge) => return super::avx512_masked::info(self),
        crate::x86_intrinsics!(avx512_scalar) => {
            return super::avx512_scalar::form(self).expect("scalar EVEX descriptor").info;
        },
        crate::x86_intrinsics!(avx512_dq_lane) => return super::avx512_dq_lane::dq_lane(self).expect("DQ lane descriptor").1,
        crate::x86_intrinsics!(avx512_lane) => return super::avx512_foundation::lane(self).expect("AVX512F descriptor").info,
        crate::x86_intrinsics!(avx512_integer_convert) => return super::avx512_foundation::integer_convert(self).expect("AVX512F descriptor").info,
        crate::x86_intrinsics!(avx512_dq_convert) | crate::x86_intrinsics!(avx512_vl_convert) => {
            return super::dq_vl_conversions::info(self);
        },
        x86_system_intrinsics!(all) => return self.generated_system_info().unwrap(),
        x86_query_intrinsics!(all) => return self.generated_query_info().unwrap(),
        crate::x86_intrinsics!(avx512_special) => {
            return super::avx512_special::packed(self).expect("packed special descriptor").info();
        },
        crate::x86_intrinsics!(avx512_fma) | crate::x86_intrinsics!(avx512_scalar_fma) => {
            return self.avx512_fma_info();
        },
        crate::x86_intrinsics!(raw_fma) => {
            return self.raw_fma_info().expect("raw FMA descriptor");
        },
    }

    forms {
        avx512_vl_lane => x86_avx512_vl_lane("VL lane descriptor"), |_| true;
        avx512_vl_widen => x86_avx512_vl_widen("VL widen descriptor"), |_| true;
        avx512_vl_integer => x86_avx512_vl_integer("VL integer descriptor"), |_| true;
        avx512_bw_core => x86_avx512_bw_core("BW core descriptor"), |d| {
            !matches!(d.kind, X86Avx512BwKind::Load | X86Avx512BwKind::Store)
        };
        avx512_bw_mask => x86_avx512_bw_mask("BW mask descriptor"), |_| true;
        avx512_vl_shift => x86_avx512_vl_shift("VL shift descriptor"), |_| true;
        avx512_bw_permute => x86_avx512_bw_permute("BW permutation descriptor"), |_| true;
        avx512_bw_shift => x86_avx512_bw_shift("BW shift descriptor"), |_| true;
        avx512_bw_mul => x86_avx512_bw_mul("BW multiply descriptor"), |_| true;
        avx512_bw_pack => x86_avx512_bw_pack("BW pack/unpack descriptor"), |_| true;
        avx512_vl_narrow => x86_avx512_vl_narrow("VL narrowing descriptor"), |d| !d.store;
        avx512_bw_convert => x86_avx512_bw_convert("BW conversion descriptor"), |d| {
            !matches!(d.kind, X86Avx512BwConvertKind::WidenLoad | X86Avx512BwConvertKind::NarrowStore)
        };
        avx512_pack => x86_avx512_pack("packed transfer descriptor"), |d| {
            matches!(d.kind, X86Avx512VlPackKind::Compress | X86Avx512VlPackKind::Expand)
        };
        avx512_permute => avx512_permute_form("packed permutation descriptor"), |_| true;
        avx512_bw_misc => x86_avx512_bw_misc("BW miscellaneous descriptor"), |_| true;
        avx512_bw_mask_alu => x86_avx512_bw_mask_alu("BW mask descriptor"), |_| true;
        avx512_indexed => x86_avx512_indexed("VSIB descriptor"), |_| false;
    }

    // Portable intrinsics
    [] => [], pure = false {
        Debugtrap => "debugtrap",
    }
    [] => [Ptr], pure = false {
        FrameAddress => "frame_address",
        StackSave => "stack_save",
    }
    [Ptr] => [], pure = false {
        LifetimeEnd => "lifetime_end",
        LifetimeStart => "lifetime_start",
        StackRestore => "stack_restore",
        VaStart => "va_start",
    }
    [Ptr, Ptr, I64] => [I32], pure = false {
        Memcmp => "memcmp",
    }
    [Ptr, Ptr, I64] => [], pure = false {
        Memcpy => "memcpy",
        Memmove => "memmove",
    }
    [Ptr, I8, I64] => [], pure = false {
        Memset => "memset",
    }
    [I64] => [Ptr], pure = false {
        StackAlloc => "stack_alloc",
    }

    // AArch64
    [Vector(I32x4); 3] => [Vector(I32x4)], pure = true {
        Aarch64Sha256h => "aarch64_sha256h",
        Aarch64Sha256h2 => "aarch64_sha256h2",
        Aarch64Sha256su1 => "aarch64_sha256su1",
    }
    [Vector(I32x4); 2] => [Vector(I32x4)], pure = true {
        Aarch64Sha256su0 => "aarch64_sha256su0",
    }

    // AVX-512
    [Vector(F64x2), I8, Vector(F64x2), Vector(F64x2), I32] => [Vector(F64x2)], pure = false {
        X86Avx512DqRangepd128 => "x86_avx512dq_rangepd128",
    }
    [Vector(F32x4), I8, Vector(F32x4), Vector(F32x4), I32] => [Vector(F32x4)], pure = false {
        X86Avx512DqRangeps128 => "x86_avx512dq_rangeps128",
    }
    [Vector(I32x16), I16, Vector(I32x16)] => [Vector(I32x16)], pure = true {
        X86Avx512MaskAbsd => "x86_avx512_maskabsd",
    }
    [Vector(I64x8), I8, Vector(I64x8)] => [Vector(I64x8)], pure = true {
        X86Avx512MaskAbsq => "x86_avx512_maskabsq",
    }
    [Vector(F64x2), I8, Vector(F64x2), Vector(F64x2)] => [Vector(F64x2)], pure = true {
        X86Avx512MaskMovesd => "x86_avx512_maskmovesd",
    }
    [Vector(F32x4), I8, Vector(F32x4), Vector(F32x4)] => [Vector(F32x4)], pure = true {
        X86Avx512MaskMovess => "x86_avx512_maskmovess",
    }
    [Vector(F64x2), I8, I32] => [I8], pure = false {
        X86Avx512DqFpclasspd128 => "x86_avx512dq_fpclasspd128",
        X86Avx512DqFpclasssd => "x86_avx512dq_fpclasssd",
    }
    [Vector(F64x4), I8, I32] => [I8], pure = false {
        X86Avx512DqFpclasspd256 => "x86_avx512dq_fpclasspd256",
    }
    [Vector(F64x8), I8, I32] => [I8], pure = false {
        X86Avx512DqFpclasspd512 => "x86_avx512dq_fpclasspd512",
    }
    [Vector(F32x4), I8, I32] => [I8], pure = false {
        X86Avx512DqFpclassps128 => "x86_avx512dq_fpclassps128",
        X86Avx512DqFpclassss => "x86_avx512dq_fpclassss",
    }
    [Vector(F32x8), I8, I32] => [I8], pure = false {
        X86Avx512DqFpclassps256 => "x86_avx512dq_fpclassps256",
    }
    [Vector(F32x16), I16, I32] => [I16], pure = false {
        X86Avx512DqFpclassps512 => "x86_avx512dq_fpclassps512",
    }
    [I8, I8] => [I8], pure = true {
        X86Avx512DqKaddb => "x86_avx512dq_kaddb",
        X86Avx512DqKandb => "x86_avx512dq_kandb",
        X86Avx512DqKandnb => "x86_avx512dq_kandnb",
        X86Avx512DqKorb => "x86_avx512dq_korb",
        X86Avx512DqKortestb => "x86_avx512dq_kortestb",
        X86Avx512DqKtestb => "x86_avx512dq_ktestb",
        X86Avx512DqKxnorb => "x86_avx512dq_kxnorb",
        X86Avx512DqKxorb => "x86_avx512dq_kxorb",
    }
    [I16, I16] => [I16], pure = true {
        X86Avx512DqKaddw => "x86_avx512dq_kaddw",
        X86Avx512Kandnw => "x86_avx512_kandnw",
        X86Avx512Kandw => "x86_avx512_kandw",
        X86Avx512Korw => "x86_avx512_korw",
        X86Avx512Kunpckbw => "x86_avx512_kunpckbw",
        X86Avx512Kxnorw => "x86_avx512_kxnorw",
        X86Avx512Kxorw => "x86_avx512_kxorw",
    }
    [I8] => [I8], pure = true {
        X86Avx512DqKnotb => "x86_avx512dq_knotb",
    }
    [I8, I32] => [I8], pure = true {
        X86Avx512DqKshiftlb => "x86_avx512dq_kshiftlb",
        X86Avx512DqKshiftrb => "x86_avx512dq_kshiftrb",
    }
    [Vector(I64x8), I8, Vector(I64x8), Vector(I64x8)] => [Vector(I64x8)], pure = true {
        X86Avx512MaskRolvq => "x86_avx512_maskrolvq",
        X86Avx512MaskRorvq => "x86_avx512_maskrorvq",
        X86Avx512MaskSllvq => "x86_avx512_masksllvq",
        X86Avx512MaskSravq => "x86_avx512_masksravq",
        X86Avx512MaskSrlvq => "x86_avx512_masksrlvq",
    }
    [Vector(F64x4), I8, Vector(F64x4), Vector(F64x4), I32] => [Vector(F64x4)], pure = false {
        X86Avx512DqRangepd256 => "x86_avx512dq_rangepd256",
    }
    [Vector(F64x8), I8, Vector(F64x8), Vector(F64x8), I32, I32] => [Vector(F64x8)], pure = false {
        X86Avx512DqRangepd512 => "x86_avx512dq_rangepd512",
    }
    [Vector(F32x8), I8, Vector(F32x8), Vector(F32x8), I32] => [Vector(F32x8)], pure = false {
        X86Avx512DqRangeps256 => "x86_avx512dq_rangeps256",
    }
    [Vector(F32x16), I16, Vector(F32x16), Vector(F32x16), I32, I32] => [Vector(F32x16)], pure = false {
        X86Avx512DqRangeps512 => "x86_avx512dq_rangeps512",
    }
    [Vector(F64x2), I8, Vector(F64x2), Vector(F64x2), I32, I32] => [Vector(F64x2)], pure = false {
        X86Avx512DqRangesd => "x86_avx512dq_rangesd",
        X86Avx512DqReducesd => "x86_avx512dq_reducesd",
    }
    [Vector(F32x4), I8, Vector(F32x4), Vector(F32x4), I32, I32] => [Vector(F32x4)], pure = false {
        X86Avx512DqRangess => "x86_avx512dq_rangess",
        X86Avx512DqReducess => "x86_avx512dq_reducess",
    }
    [Vector(F64x2), I8, Vector(F64x2), I32] => [Vector(F64x2)], pure = false {
        X86Avx512DqReducepd128 => "x86_avx512dq_reducepd128",
    }
    [Vector(F64x4), I8, Vector(F64x4), I32] => [Vector(F64x4)], pure = false {
        X86Avx512DqReducepd256 => "x86_avx512dq_reducepd256",
    }
    [Vector(F64x8), I8, Vector(F64x8), I32, I32] => [Vector(F64x8)], pure = false {
        X86Avx512DqReducepd512 => "x86_avx512dq_reducepd512",
    }
    [Vector(F32x4), I8, Vector(F32x4), I32] => [Vector(F32x4)], pure = false {
        X86Avx512DqReduceps128 => "x86_avx512dq_reduceps128",
    }
    [Vector(F32x8), I8, Vector(F32x8), I32] => [Vector(F32x8)], pure = false {
        X86Avx512DqReduceps256 => "x86_avx512dq_reduceps256",
    }
    [Vector(F32x16), I16, Vector(F32x16), I32, I32] => [Vector(F32x16)], pure = false {
        X86Avx512DqReduceps512 => "x86_avx512dq_reduceps512",
    }
    [I16] => [I16], pure = true {
        X86Avx512Knotw => "x86_avx512_knotw",
    }
    [I16, I16] => [I8], pure = true {
        X86Avx512Kortestw => "x86_avx512_kortestw",
        X86Avx512Ktestw => "x86_avx512_ktestw",
    }
    [I16, I32] => [I16], pure = true {
        X86Avx512Kshiftlw => "x86_avx512_kshiftlw",
        X86Avx512Kshiftrw => "x86_avx512_kshiftrw",
    }
    [Vector(I32x16), I16, Vector(I32x16), Vector(I32x16)] => [Vector(I32x16)], pure = true {
        X86Avx512MaskRolvd => "x86_avx512_maskrolvd",
        X86Avx512MaskRorvd => "x86_avx512_maskrorvd",
        X86Avx512MaskSllvd => "x86_avx512_masksllvd",
        X86Avx512MaskSravd => "x86_avx512_masksravd",
        X86Avx512MaskSrlvd => "x86_avx512_masksrlvd",
    }
    [Ptr, Vector(F64x2), I8] => [Vector(F64x2)], pure = false {
        X86Avx512MaskLoadsd => "x86_avx512_maskloadsd",
    }
    [Ptr, Vector(F32x4), I8] => [Vector(F32x4)], pure = false {
        X86Avx512MaskLoadss => "x86_avx512_maskloadss",
    }
    [Vector(I64x8), I8, Vector(I32x16), Vector(I32x16)] => [Vector(I64x8)], pure = true {
        X86Avx512MaskMuldq => "x86_avx512_maskmuldq",
        X86Avx512MaskMuludq => "x86_avx512_maskmuludq",
    }
    [Vector(I32x16), I16, Vector(I32x16), I32] => [Vector(I32x16)], pure = true {
        X86Avx512MaskRold => "x86_avx512_maskrold",
        X86Avx512MaskRord => "x86_avx512_maskrord",
    }
    [Vector(I64x8), I8, Vector(I64x8), I32] => [Vector(I64x8)], pure = true {
        X86Avx512MaskRolq => "x86_avx512_maskrolq",
        X86Avx512MaskRorq => "x86_avx512_maskrorq",
    }
    [Ptr, Vector(F64x2), I8] => [], pure = false {
        X86Avx512MaskStoresd => "x86_avx512_maskstoresd",
    }
    [Ptr, Vector(F32x4), I8] => [], pure = false {
        X86Avx512MaskStoress => "x86_avx512_maskstoress",
    }
    [Vector(I32x16), I16, Vector(I32x16), Vector(I32x16), Vector(I32x16), I32] => [Vector(I32x16)], pure = true {
        X86Avx512MaskTernlogd => "x86_avx512_maskternlogd",
    }
    [Vector(I64x8), I8, Vector(I64x8), Vector(I64x8), Vector(I64x8), I32] => [Vector(I64x8)], pure = true {
        X86Avx512MaskTernlogq => "x86_avx512_maskternlogq",
    }
    [Vector(I32x16), Vector(I32x16), I16] => [I16], pure = true {
        X86Avx512Testd => "x86_avx512_testd",
        X86Avx512Testnd => "x86_avx512_testnd",
    }
    [Vector(I64x8), Vector(I64x8), I8] => [I8], pure = true {
        X86Avx512Testnq => "x86_avx512_testnq",
        X86Avx512Testq => "x86_avx512_testq",
    }
    [Vector(F64x2), Vector(F64x2), I32] => [I8], pure = false {
        X86Avx512Vcomisd => "x86_avx512_vcomisd",
        X86Avx512Vucomisd => "x86_avx512_vucomisd",
    }
    [Vector(F32x4), Vector(F32x4), I32] => [I8], pure = false {
        X86Avx512Vcomiss => "x86_avx512_vcomiss",
        X86Avx512Vucomiss => "x86_avx512_vucomiss",
    }
    [Vector(F64x8), I8, Vector(I32x8), I32] => [Vector(F64x8)], pure = false {
        X86Avx512Vcvtdq2pd => "x86_avx512_vcvtdq2pd",
        X86Avx512Vcvtudq2pd => "x86_avx512_vcvtudq2pd",
    }
    [Vector(F32x16), I16, Vector(I32x16), I32] => [Vector(F32x16)], pure = false {
        X86Avx512Vcvtdq2ps => "x86_avx512_vcvtdq2ps",
        X86Avx512Vcvtudq2ps => "x86_avx512_vcvtudq2ps",
    }
    [Vector(I32x8), I8, Vector(F64x8), I32] => [Vector(I32x8)], pure = false {
        X86Avx512Vcvtpd2dq => "x86_avx512_vcvtpd2dq",
        X86Avx512Vcvtpd2udq => "x86_avx512_vcvtpd2udq",
        X86Avx512Vcvttpd2dq => "x86_avx512_vcvttpd2dq",
        X86Avx512Vcvttpd2udq => "x86_avx512_vcvttpd2udq",
    }
    [Vector(F32x8), I8, Vector(F64x8), I32] => [Vector(F32x8)], pure = false {
        X86Avx512Vcvtpd2ps => "x86_avx512_vcvtpd2ps",
    }
    [Vector(F32x16), I16, Vector(I16x16), I32] => [Vector(F32x16)], pure = false {
        X86Avx512Vcvtph2ps => "x86_avx512_vcvtph2ps",
    }
    [Vector(I32x16), I16, Vector(F32x16), I32] => [Vector(I32x16)], pure = false {
        X86Avx512Vcvtps2dq => "x86_avx512_vcvtps2dq",
        X86Avx512Vcvtps2udq => "x86_avx512_vcvtps2udq",
        X86Avx512Vcvttps2dq => "x86_avx512_vcvttps2dq",
        X86Avx512Vcvttps2udq => "x86_avx512_vcvttps2udq",
    }
    [Vector(F64x8), I8, Vector(F32x8), I32] => [Vector(F64x8)], pure = false {
        X86Avx512Vcvtps2pd => "x86_avx512_vcvtps2pd",
    }
    [Vector(I16x16), I16, Vector(F32x16), I32] => [Vector(I16x16)], pure = false {
        X86Avx512Vcvtps2ph => "x86_avx512_vcvtps2ph",
    }
    [Vector(F64x2), I32] => [I32], pure = false {
        X86Avx512Vcvtsd2si32 => "x86_avx512_vcvtsd2si32",
        X86Avx512Vcvtsd2usi32 => "x86_avx512_vcvtsd2usi32",
        X86Avx512Vcvttsd2si32 => "x86_avx512_vcvttsd2si32",
        X86Avx512Vcvttsd2usi32 => "x86_avx512_vcvttsd2usi32",
    }
    [Vector(F64x2), I32] => [I64], pure = false {
        X86Avx512Vcvtsd2si64 => "x86_avx512_vcvtsd2si64",
        X86Avx512Vcvtsd2usi64 => "x86_avx512_vcvtsd2usi64",
        X86Avx512Vcvttsd2si64 => "x86_avx512_vcvttsd2si64",
        X86Avx512Vcvttsd2usi64 => "x86_avx512_vcvttsd2usi64",
    }
    [Vector(F32x4), I8, Vector(F32x4), Vector(F64x2), I32] => [Vector(F32x4)], pure = false {
        X86Avx512Vcvtsd2ss => "x86_avx512_vcvtsd2ss",
    }
    [Vector(F64x2), I32, I32] => [Vector(F64x2)], pure = false {
        X86Avx512Vcvtsi2sd32 => "x86_avx512_vcvtsi2sd32",
        X86Avx512Vcvtusi2sd32 => "x86_avx512_vcvtusi2sd32",
    }
    [Vector(F64x2), I64, I32] => [Vector(F64x2)], pure = false {
        X86Avx512Vcvtsi2sd64 => "x86_avx512_vcvtsi2sd64",
        X86Avx512Vcvtusi2sd64 => "x86_avx512_vcvtusi2sd64",
    }
    [Vector(F32x4), I32, I32] => [Vector(F32x4)], pure = false {
        X86Avx512Vcvtsi2ss32 => "x86_avx512_vcvtsi2ss32",
        X86Avx512Vcvtusi2ss32 => "x86_avx512_vcvtusi2ss32",
    }
    [Vector(F32x4), I64, I32] => [Vector(F32x4)], pure = false {
        X86Avx512Vcvtsi2ss64 => "x86_avx512_vcvtsi2ss64",
        X86Avx512Vcvtusi2ss64 => "x86_avx512_vcvtusi2ss64",
    }
    [Vector(F64x2), I8, Vector(F64x2), Vector(F32x4), I32] => [Vector(F64x2)], pure = false {
        X86Avx512Vcvtss2sd => "x86_avx512_vcvtss2sd",
    }
    [Vector(F32x4), I32] => [I32], pure = false {
        X86Avx512Vcvtss2si32 => "x86_avx512_vcvtss2si32",
        X86Avx512Vcvtss2usi32 => "x86_avx512_vcvtss2usi32",
        X86Avx512Vcvttss2si32 => "x86_avx512_vcvttss2si32",
        X86Avx512Vcvttss2usi32 => "x86_avx512_vcvttss2usi32",
    }
    [Vector(F32x4), I32] => [I64], pure = false {
        X86Avx512Vcvtss2si64 => "x86_avx512_vcvtss2si64",
        X86Avx512Vcvtss2usi64 => "x86_avx512_vcvtss2usi64",
        X86Avx512Vcvttss2si64 => "x86_avx512_vcvttss2si64",
        X86Avx512Vcvttss2usi64 => "x86_avx512_vcvttss2usi64",
    }

    // AVX and AVX2
    [Ptr, Vector(I32x4), Vector(F64x2), Vector(I64x2), I32] => [Vector(F64x2)], pure = false {
        X86Avx2Vgatherdpd128 => "x86_avx2_vgatherdpd128",
    }
    [Ptr, Vector(I32x4), Vector(F64x4), Vector(I64x4), I32] => [Vector(F64x4)], pure = false {
        X86Avx2Vgatherdpd256 => "x86_avx2_vgatherdpd256",
    }
    [Ptr, Vector(I32x4), Vector(F32x4), Vector(I32x4), I32] => [Vector(F32x4)], pure = false {
        X86Avx2Vgatherdps128 => "x86_avx2_vgatherdps128",
    }
    [Ptr, Vector(I32x8), Vector(F32x8), Vector(I32x8), I32] => [Vector(F32x8)], pure = false {
        X86Avx2Vgatherdps256 => "x86_avx2_vgatherdps256",
    }
    [Ptr, Vector(I64x2), Vector(F64x2), Vector(I64x2), I32] => [Vector(F64x2)], pure = false {
        X86Avx2Vgatherqpd128 => "x86_avx2_vgatherqpd128",
    }
    [Ptr, Vector(I64x4), Vector(F64x4), Vector(I64x4), I32] => [Vector(F64x4)], pure = false {
        X86Avx2Vgatherqpd256 => "x86_avx2_vgatherqpd256",
    }
    [Ptr, Vector(I64x2), Vector(F32x4), Vector(I32x4), I32] => [Vector(F32x4)], pure = false {
        X86Avx2Vgatherqps128 => "x86_avx2_vgatherqps128",
    }
    [Ptr, Vector(I64x4), Vector(F32x4), Vector(I32x4), I32] => [Vector(F32x4)], pure = false {
        X86Avx2Vgatherqps256 => "x86_avx2_vgatherqps256",
    }
    [Ptr] => [Vector(I64x4)], pure = false {
        X86Avx2Vmovntdqa256 => "x86_avx2_vmovntdqa256",
    }
    [Vector(I8x32), Vector(I8x32)] => [Vector(I8x32)], pure = true {
        X86Avx2Vpshufb256 => "x86_avx2_vpshufb256",
    }
    [Ptr, Vector(I32x4), Vector(I32x4), Vector(I32x4), I32] => [Vector(I32x4)], pure = false {
        X86Avx2Vpgatherdd128 => "x86_avx2_vpgatherdd128",
    }
    [Ptr, Vector(I32x8), Vector(I32x8), Vector(I32x8), I32] => [Vector(I32x8)], pure = false {
        X86Avx2Vpgatherdd256 => "x86_avx2_vpgatherdd256",
    }
    [Ptr, Vector(I32x4), Vector(I64x2), Vector(I64x2), I32] => [Vector(I64x2)], pure = false {
        X86Avx2Vpgatherdq128 => "x86_avx2_vpgatherdq128",
    }
    [Ptr, Vector(I32x4), Vector(I64x4), Vector(I64x4), I32] => [Vector(I64x4)], pure = false {
        X86Avx2Vpgatherdq256 => "x86_avx2_vpgatherdq256",
    }
    [Ptr, Vector(I64x2), Vector(I32x4), Vector(I32x4), I32] => [Vector(I32x4)], pure = false {
        X86Avx2Vpgatherqd128 => "x86_avx2_vpgatherqd128",
    }
    [Ptr, Vector(I64x4), Vector(I32x4), Vector(I32x4), I32] => [Vector(I32x4)], pure = false {
        X86Avx2Vpgatherqd256 => "x86_avx2_vpgatherqd256",
    }
    [Ptr, Vector(I64x2), Vector(I64x2), Vector(I64x2), I32] => [Vector(I64x2)], pure = false {
        X86Avx2Vpgatherqq128 => "x86_avx2_vpgatherqq128",
    }
    [Ptr, Vector(I64x4), Vector(I64x4), Vector(I64x4), I32] => [Vector(I64x4)], pure = false {
        X86Avx2Vpgatherqq256 => "x86_avx2_vpgatherqq256",
    }
    [Ptr, Vector(I32x4)] => [Vector(I32x4)], pure = false {
        X86Avx2VpmaskmovdLoad128 => "x86_avx2_vpmaskmovd_load128",
    }
    [Ptr, Vector(I32x8)] => [Vector(I32x8)], pure = false {
        X86Avx2VpmaskmovdLoad256 => "x86_avx2_vpmaskmovd_load256",
    }
    [Ptr, Vector(I32x4), Vector(I32x4)] => [], pure = false {
        X86Avx2VpmaskmovdStore128 => "x86_avx2_vpmaskmovd_store128",
    }
    [Ptr, Vector(I32x8), Vector(I32x8)] => [], pure = false {
        X86Avx2VpmaskmovdStore256 => "x86_avx2_vpmaskmovd_store256",
    }
    [Ptr, Vector(I64x2)] => [Vector(I64x2)], pure = false {
        X86Avx2VpmaskmovqLoad128 => "x86_avx2_vpmaskmovq_load128",
    }
    [Ptr, Vector(I64x4)] => [Vector(I64x4)], pure = false {
        X86Avx2VpmaskmovqLoad256 => "x86_avx2_vpmaskmovq_load256",
    }
    [Ptr, Vector(I64x2), Vector(I64x2)] => [], pure = false {
        X86Avx2VpmaskmovqStore128 => "x86_avx2_vpmaskmovq_store128",
    }
    [Ptr, Vector(I64x4), Vector(I64x4)] => [], pure = false {
        X86Avx2VpmaskmovqStore256 => "x86_avx2_vpmaskmovq_store256",
    }
    [Vector(I8x16), Vector(I8x16), I64, I64, I32] => [I32], pure = true {
        X86AvxPcmpestri64Flags => "x86_avx_vpcmpestri64_flags",
    }
    [Vector(I8x16), Vector(I8x16), I64, I64, I32] => [I64], pure = true {
        X86AvxPcmpestri64Index => "x86_avx_vpcmpestri64_index",
    }
    [Vector(I8x16), Vector(I8x16), I32, I32, I32] => [I32], pure = true {
        X86AvxPcmpestriFlags => "x86_avx_vpcmpestri_flags",
        X86AvxPcmpestriIndex => "x86_avx_vpcmpestri_index",
    }
    [Vector(I8x16), Vector(I8x16), I64, I64, I32] => [Vector(I8x16)], pure = true {
        X86AvxPcmpestrm64Mask => "x86_avx_vpcmpestrm64_mask",
    }
    [Vector(I8x16), Vector(I8x16), I32, I32, I32] => [Vector(I8x16)], pure = true {
        X86AvxPcmpestrmMask => "x86_avx_vpcmpestrm_mask",
    }
    [Vector(I8x16), Vector(I8x16), I32] => [I64], pure = true {
        X86AvxPcmpistri64Index => "x86_avx_vpcmpistri64_index",
    }
    [Vector(I8x16), Vector(I8x16), I32] => [I32], pure = true {
        X86AvxPcmpistriFlags => "x86_avx_vpcmpistri_flags",
        X86AvxPcmpistriIndex => "x86_avx_vpcmpistri_index",
    }
    [Vector(I8x16), Vector(I8x16), I32] => [Vector(I8x16)], pure = true {
        X86AvxPcmpistrmMask => "x86_avx_vpcmpistrm_mask",
    }
    [Ptr, Vector(I8x16), Vector(I8x16)] => [], pure = false {
        X86AvxVmaskmovdqu => "x86_avx_vmaskmovdqu",
    }
    [Ptr, Vector(I64x2)] => [Vector(F64x2)], pure = false {
        X86AvxVmaskmovpdLoad128 => "x86_avx_vmaskmovpd_load128",
    }
    [Ptr, Vector(I64x4)] => [Vector(F64x4)], pure = false {
        X86AvxVmaskmovpdLoad256 => "x86_avx_vmaskmovpd_load256",
    }
    [Ptr, Vector(F64x2), Vector(I64x2)] => [], pure = false {
        X86AvxVmaskmovpdStore128 => "x86_avx_vmaskmovpd_store128",
    }
    [Ptr, Vector(F64x4), Vector(I64x4)] => [], pure = false {
        X86AvxVmaskmovpdStore256 => "x86_avx_vmaskmovpd_store256",
    }
    [Ptr, Vector(I32x4)] => [Vector(F32x4)], pure = false {
        X86AvxVmaskmovpsLoad128 => "x86_avx_vmaskmovps_load128",
    }
    [Ptr, Vector(I32x8)] => [Vector(F32x8)], pure = false {
        X86AvxVmaskmovpsLoad256 => "x86_avx_vmaskmovps_load256",
    }
    [Ptr, Vector(F32x4), Vector(I32x4)] => [], pure = false {
        X86AvxVmaskmovpsStore128 => "x86_avx_vmaskmovps_store128",
    }
    [Ptr, Vector(F32x8), Vector(I32x8)] => [], pure = false {
        X86AvxVmaskmovpsStore256 => "x86_avx_vmaskmovps_store256",
    }
    [Ptr, Vector(I64x2)] => [], pure = false {
        X86AvxVmovntdq128 => "x86_avx_vmovntdq128",
    }
    [Ptr, Vector(I64x4)] => [], pure = false {
        X86AvxVmovntdq256 => "x86_avx_vmovntdq256",
    }
    [Ptr, Vector(F64x2)] => [], pure = false {
        X86AvxVmovntpd128 => "x86_avx_vmovntpd128",
    }
    [Ptr, Vector(F64x4)] => [], pure = false {
        X86AvxVmovntpd256 => "x86_avx_vmovntpd256",
    }
    [Ptr, Vector(F32x4)] => [], pure = false {
        X86AvxVmovntps128 => "x86_avx_vmovntps128",
    }
    [Ptr, Vector(F32x8)] => [], pure = false {
        X86AvxVmovntps256 => "x86_avx_vmovntps256",
    }
    [Vector(I8x16), Vector(I8x16)] => [Vector(I8x16)], pure = true {
        X86AvxVpshufb128 => "x86_avx_vpshufb128",
    }
    [] => [], pure = false {
        X86AvxVzeroall => "x86_avx_vzeroall",
    }

    // SSE
    [Ptr] => [Vector(I64x2)], pure = false {
        X86Sse41Movntdqa128 => "x86_sse41_movntdqa128",
    }
    [I32, I8] => [I32], pure = true {
        X86Sse42Crc32b => "x86_sse42_crc32b",
    }
    [I32, I32] => [I32], pure = true {
        X86Sse42Crc32d => "x86_sse42_crc32d",
    }
    [I32, I64] => [I32], pure = true {
        X86Sse42Crc32q => "x86_sse42_crc32q",
    }
    [I32, I16] => [I32], pure = true {
        X86Sse42Crc32w => "x86_sse42_crc32w",
    }
    [Vector(I8x16), Vector(I8x16), I64, I64, I32] => [I32], pure = true {
        X86Sse42Pcmpestri64Flags => "x86_sse42_pcmpestri64_flags",
    }
    [Vector(I8x16), Vector(I8x16), I64, I64, I32] => [I64], pure = true {
        X86Sse42Pcmpestri64Index => "x86_sse42_pcmpestri64_index",
    }
    [Vector(I8x16), Vector(I8x16), I32, I32, I32] => [I32], pure = true {
        X86Sse42PcmpestriFlags => "x86_sse42_pcmpestri_flags",
        X86Sse42PcmpestriIndex => "x86_sse42_pcmpestri_index",
    }
    [Vector(I8x16), Vector(I8x16), I64, I64, I32] => [Vector(I8x16)], pure = true {
        X86Sse42Pcmpestrm64Mask => "x86_sse42_pcmpestrm64_mask",
    }
    [Vector(I8x16), Vector(I8x16), I32, I32, I32] => [Vector(I8x16)], pure = true {
        X86Sse42PcmpestrmMask => "x86_sse42_pcmpestrm_mask",
    }
    [Vector(I8x16), Vector(I8x16), I32] => [I64], pure = true {
        X86Sse42Pcmpistri64Index => "x86_sse42_pcmpistri64_index",
    }
    [Vector(I8x16), Vector(I8x16), I32] => [I32], pure = true {
        X86Sse42PcmpistriFlags => "x86_sse42_pcmpistri_flags",
        X86Sse42PcmpistriIndex => "x86_sse42_pcmpistri_index",
    }
    [Vector(I8x16), Vector(I8x16), I32] => [Vector(I8x16)], pure = true {
        X86Sse42PcmpistrmMask => "x86_sse42_pcmpistrm_mask",
    }
    [Ptr, Vector(I8x16), Vector(I8x16)] => [], pure = false {
        X86SseMaskmovdqu => "x86_sse_maskmovdqu",
    }
    [Vector(F64x2)] => [I64], pure = false {
        X86SseMmxvalueCvtpd2pi => "x86_sse_mmxvalue_cvtpd2pi",
        X86SseMmxvalueCvttpd2pi => "x86_sse_mmxvalue_cvttpd2pi",
    }
    [I64] => [Vector(F64x2)], pure = false {
        X86SseMmxvalueCvtpi2pd => "x86_sse_mmxvalue_cvtpi2pd",
    }
    [Vector(F32x4), I64] => [Vector(F32x4)], pure = false {
        X86SseMmxvalueCvtpi2ps => "x86_sse_mmxvalue_cvtpi2ps",
    }
    [Vector(F32x4)] => [I64], pure = false {
        X86SseMmxvalueCvtps2pi => "x86_sse_mmxvalue_cvtps2pi",
        X86SseMmxvalueCvttps2pi => "x86_sse_mmxvalue_cvttps2pi",
    }
    [Ptr, Vector(I64x2)] => [], pure = false {
        X86SseMovntdq128 => "x86_sse_movntdq128",
    }
    [Ptr, Vector(F64x2)] => [], pure = false {
        X86SseMovntpd128 => "x86_sse_movntpd128",
    }
    [Ptr, Vector(F32x4)] => [], pure = false {
        X86SseMovntps128 => "x86_sse_movntps128",
    }
    [] => [I32], pure = false {
        X86SseReadMxcsr => "x86_sse_read_mxcsr",
    }
    [I32] => [I32], pure = false {
        X86SseSwapMxcsr => "x86_sse_swap_mxcsr",
    }

    // x87 and MMX
    [] => [], pure = false {
        X86MmxEmms => "x86_mmx_emms",
        X86X87ClexNowait => "x86_x87_clex_nowait",
        X86X87ClexWait => "x86_x87_clex_wait",
        X86X87Fdecstp => "x86_x87_fdecstp",
        X86X87Ffree0 => "x86_x87_ffree0",
        X86X87Ffree1 => "x86_x87_ffree1",
        X86X87Ffree2 => "x86_x87_ffree2",
        X86X87Ffree3 => "x86_x87_ffree3",
        X86X87Ffree4 => "x86_x87_ffree4",
        X86X87Ffree5 => "x86_x87_ffree5",
        X86X87Ffree6 => "x86_x87_ffree6",
        X86X87Ffree7 => "x86_x87_ffree7",
        X86X87Fincstp => "x86_x87_fincstp",
        X86X87Fnop => "x86_x87_fnop",
        X86X87InitNowait => "x86_x87_init_nowait",
        X86X87InitWait => "x86_x87_init_wait",
        X86X87Wait => "x86_x87_wait",
    }
    [I16] => [I16], pure = false {
        X86X87ExchangeCw => "x86_x87_exchange_cw",
    }
    [F80] => [F80, I32], pure = false {
        X86X87F2xm1 => "x86_x87_f2xm1",
        X86X87Fabs => "x86_x87_fabs",
        X86X87Fchs => "x86_x87_fchs",
        X86X87Fcos => "x86_x87_fcos",
        X86X87Frndint => "x86_x87_frndint",
        X86X87Fsin => "x86_x87_fsin",
        X86X87Fsqrt => "x86_x87_fsqrt",
    }
    [F80, F80] => [F80, I32], pure = false {
        X86X87Fadd => "x86_x87_fadd",
        X86X87FaddSt1 => "x86_x87_fadd_st1",
        X86X87Faddp => "x86_x87_faddp",
        X86X87Fdiv => "x86_x87_fdiv",
        X86X87FdivSt1 => "x86_x87_fdiv_st1",
        X86X87Fdivp => "x86_x87_fdivp",
        X86X87Fdivr => "x86_x87_fdivr",
        X86X87FdivrSt1 => "x86_x87_fdivr_st1",
        X86X87Fdivrp => "x86_x87_fdivrp",
        X86X87Fmul => "x86_x87_fmul",
        X86X87FmulSt1 => "x86_x87_fmul_st1",
        X86X87Fmulp => "x86_x87_fmulp",
        X86X87Fpatan => "x86_x87_fpatan",
        X86X87Fprem => "x86_x87_fprem",
        X86X87Fprem1 => "x86_x87_fprem1",
        X86X87Fscale => "x86_x87_fscale",
        X86X87Fsub => "x86_x87_fsub",
        X86X87FsubSt1 => "x86_x87_fsub_st1",
        X86X87Fsubp => "x86_x87_fsubp",
        X86X87Fsubr => "x86_x87_fsubr",
        X86X87FsubrSt1 => "x86_x87_fsubr_st1",
        X86X87Fsubrp => "x86_x87_fsubrp",
        X86X87Fyl2x => "x86_x87_fyl2x",
        X86X87Fyl2xp1 => "x86_x87_fyl2xp1",
    }
    [Ptr] => [F80, I32], pure = false {
        X86X87Fbld => "x86_x87_fbld",
    }
    [F80, Ptr] => [I32], pure = false {
        X86X87Fbstp => "x86_x87_fbstp",
    }
    [F80, F80] => [I32], pure = false {
        X86X87Fcom => "x86_x87_fcom",
        X86X87Fcomp => "x86_x87_fcomp",
        X86X87Fcompp => "x86_x87_fcompp",
        X86X87Fucom => "x86_x87_fucom",
        X86X87Fucomp => "x86_x87_fucomp",
        X86X87Fucompp => "x86_x87_fucompp",
    }
    [F80, F80] => [I32, I32], pure = false {
        X86X87Fcomi => "x86_x87_fcomi",
        X86X87Fcomip => "x86_x87_fcomip",
        X86X87Fucomi => "x86_x87_fucomi",
        X86X87Fucomip => "x86_x87_fucomip",
    }
    [F80, I16] => [F80, I32], pure = false {
        X86X87Fiadd16 => "x86_x87_fiadd16",
        X86X87Fidiv16 => "x86_x87_fidiv16",
        X86X87Fidivr16 => "x86_x87_fidivr16",
        X86X87Fimul16 => "x86_x87_fimul16",
        X86X87Fisub16 => "x86_x87_fisub16",
        X86X87Fisubr16 => "x86_x87_fisubr16",
    }
    [F80, I32] => [F80, I32], pure = false {
        X86X87Fiadd32 => "x86_x87_fiadd32",
        X86X87Fidiv32 => "x86_x87_fidiv32",
        X86X87Fidivr32 => "x86_x87_fidivr32",
        X86X87Fimul32 => "x86_x87_fimul32",
        X86X87Fisub32 => "x86_x87_fisub32",
        X86X87Fisubr32 => "x86_x87_fisubr32",
    }
    [I16] => [F80, I32], pure = false {
        X86X87Fild16 => "x86_x87_fild16",
    }
    [I32] => [F80, I32], pure = false {
        X86X87Fild32 => "x86_x87_fild32",
    }
    [I64] => [F80, I32], pure = false {
        X86X87Fild64 => "x86_x87_fild64",
    }
    [F80] => [I16, I32], pure = false {
        X86X87Fist16 => "x86_x87_fist16",
        X86X87Fistp16 => "x86_x87_fistp16",
        X86X87Fisttp16 => "x86_x87_fisttp16",
    }
    [F80] => [I32, I32], pure = false {
        X86X87Fist32 => "x86_x87_fist32",
        X86X87Fistp32 => "x86_x87_fistp32",
        X86X87Fisttp32 => "x86_x87_fisttp32",
    }
    [F80] => [I64, I32], pure = false {
        X86X87Fistp64 => "x86_x87_fistp64",
        X86X87Fisttp64 => "x86_x87_fisttp64",
    }
    [Ptr] => [], pure = false {
        X86X87Fldenv16 => "x86_x87_fldenv16",
        X86X87Fldenv32 => "x86_x87_fldenv32",
        X86X87Fnsave16 => "x86_x87_fnsave16",
        X86X87Fnsave32 => "x86_x87_fnsave32",
        X86X87Fnstenv16 => "x86_x87_fnstenv16",
        X86X87Fnstenv32 => "x86_x87_fnstenv32",
        X86X87Frstor16 => "x86_x87_frstor16",
        X86X87Frstor32 => "x86_x87_frstor32",
        X86X87Fsave16 => "x86_x87_fsave16",
        X86X87Fsave32 => "x86_x87_fsave32",
        X86X87Fstenv16 => "x86_x87_fstenv16",
        X86X87Fstenv32 => "x86_x87_fstenv32",
    }
    [] => [F80, I32], pure = false {
        X86X87Fldl2e => "x86_x87_fldl2e",
        X86X87Fldl2t => "x86_x87_fldl2t",
        X86X87Fldlg2 => "x86_x87_fldlg2",
        X86X87Fldln2 => "x86_x87_fldln2",
        X86X87Fldpi => "x86_x87_fldpi",
    }
    [F80] => [F80, F80, I32], pure = false {
        X86X87Fptan => "x86_x87_fptan",
        X86X87Fsincos => "x86_x87_fsincos",
        X86X87Fxtract => "x86_x87_fxtract",
    }
    [F80] => [I32], pure = false {
        X86X87Ftst => "x86_x87_ftst",
        X86X87Fxam => "x86_x87_fxam",
    }
    [] => [I16], pure = false {
        X86X87ReadCwNowait => "x86_x87_read_cw_nowait",
        X86X87ReadCwWait => "x86_x87_read_cw_wait",
        X86X87ReadSwNowait => "x86_x87_read_sw_nowait",
        X86X87ReadSwWait => "x86_x87_read_sw_wait",
    }
    [Ptr, I32] => [I32], pure = false {
        X86X87Region => "x86_x87_region",
    }

    // Other x86 intrinsics
    [Vector(I64x2), Vector(I64x2)] => [Vector(I64x2)], pure = true {
        X86Aesdec128 => "x86_aesdec128",
        X86Aesdeclast128 => "x86_aesdeclast128",
        X86Aesenc128 => "x86_aesenc128",
        X86Aesenclast128 => "x86_aesenclast128",
    }
    [Vector(I64x2)] => [Vector(I64x2)], pure = true {
        X86Aesimc128 => "x86_aesimc128",
    }
    [Vector(I64x2), I32] => [Vector(I64x2)], pure = true {
        X86Aeskeygenassist128 => "x86_aeskeygenassist128",
    }
    [I32, I32] => [I32], pure = true {
        X86Bmi1Bextr32 => "x86_bmi1_bextr32",
        X86Bmi2Pdep32 => "x86_bmi2_pdep32",
        X86Bmi2Pext32 => "x86_bmi2_pext32",
    }
    [I64, I64] => [I64], pure = true {
        X86Bmi1Bextr64 => "x86_bmi1_bextr64",
        X86Bmi2Pdep64 => "x86_bmi2_pdep64",
        X86Bmi2Pext64 => "x86_bmi2_pext64",
    }
    [Ptr] => [], pure = false {
        X86Clflush => "x86_clflush",
        X86Fxrstor64 => "x86_fxrstor64",
        X86Fxsave64 => "x86_fxsave64",
        X86Prefetchnta => "x86_prefetchnta",
        X86Prefetcht0 => "x86_prefetcht0",
        X86Prefetcht1 => "x86_prefetcht1",
        X86Prefetcht2 => "x86_prefetcht2",
    }
    [] => [I64], pure = false {
        X86CpuXcr0 => "x86_cpu_xcr0",
        X86Rdtsc => "x86_rdtsc",
        X86RflagsRead => "x86_rflags_read",
        X86Xgetbv0 => "x86_xgetbv0",
    }
    [I32, I32] => [I128], pure = false {
        X86Cpuid => "x86_cpuid",
    }
    [Ptr, I128, I128] => [I128], pure = false {
        X86Cx16Cmpxchg16b => "x86_cx16_cmpxchg16b",
    }
    [I16; 3] => [I16; 2], pure = false {
        X86DivS16 => "x86_div_s16",
        X86DivU16 => "x86_div_u16",
    }
    [I32; 3] => [I32; 2], pure = false {
        X86DivS32 => "x86_div_s32",
        X86DivU32 => "x86_div_u32",
    }
    [I64; 3] => [I64; 2], pure = false {
        X86DivS64 => "x86_div_s64",
        X86DivU64 => "x86_div_u64",
    }
    [I8; 3] => [I8; 2], pure = false {
        X86DivS8 => "x86_div_s8",
        X86DivU8 => "x86_div_u8",
    }
    [I64] => [Vector(F32x4)], pure = false {
        X86F16cPhToPs128 => "x86_f16c_ph_to_ps128",
    }
    [Vector(I16x8)] => [Vector(F32x8)], pure = false {
        X86F16cPhToPs256 => "x86_f16c_ph_to_ps256",
    }
    [Vector(F32x4), I32] => [I64], pure = false {
        X86F16cPsToPh128 => "x86_f16c_ps_to_ph128",
    }
    [Vector(F32x8), I32] => [Vector(I16x8)], pure = false {
        X86F16cPsToPh256 => "x86_f16c_ps_to_ph256",
    }
    [I16, Ptr] => [Ptr], pure = false {
        X86Ins16 => "x86_ins16",
        X86Ins32 => "x86_ins32",
        X86Ins8 => "x86_ins8",
        X86Outs16 => "x86_outs16",
        X86Outs32 => "x86_outs32",
        X86Outs8 => "x86_outs8",
    }
    [I64, I16, Ptr] => [Ptr, I64, I64], pure = false {
        X86Ins16OwnedTerminal => "x86_ins16_owned_terminal",
        X86Ins32OwnedTerminal => "x86_ins32_owned_terminal",
        X86Ins8OwnedTerminal => "x86_ins8_owned_terminal",
        X86Outs16OwnedTerminal => "x86_outs16_owned_terminal",
        X86Outs32OwnedTerminal => "x86_outs32_owned_terminal",
        X86Outs8OwnedTerminal => "x86_outs8_owned_terminal",
    }
    [] => [I8], pure = false {
        X86Lahf => "x86_lahf",
    }
    [] => [], pure = false {
        X86Lfence => "x86_lfence",
        X86Mfence => "x86_mfence",
        X86Pause => "x86_pause",
        X86Sfence => "x86_sfence",
    }
    [Ptr, I32] => [], pure = false {
        X86Movnti32 => "x86_movnti32",
    }
    [Ptr, I64] => [], pure = false {
        X86Movnti64 => "x86_movnti64",
        X86Xrstor64 => "x86_xrstor64",
        X86Xsave64 => "x86_xsave64",
    }
    [Vector(I64x2), Vector(I64x2), I32] => [Vector(I64x2)], pure = true {
        X86Pclmulqdq128 => "x86_pclmulqdq128",
    }
    [I32] => [I64], pure = false {
        X86Rdpmc => "x86_rdpmc",
    }
    [I16, Ptr, I64] => [Ptr, I64], pure = false {
        X86RepIns16 => "x86_rep_ins16",
        X86RepIns32 => "x86_rep_ins32",
        X86RepIns8 => "x86_rep_ins8",
        X86RepOuts16 => "x86_rep_outs16",
        X86RepOuts32 => "x86_rep_outs32",
        X86RepOuts8 => "x86_rep_outs8",
    }
    [I64, I16, Ptr, I64] => [Ptr, I64, I64, I64], pure = false {
        X86RepIns16OwnedTerminal => "x86_rep_ins16_owned_terminal",
        X86RepIns32OwnedTerminal => "x86_rep_ins32_owned_terminal",
        X86RepIns8OwnedTerminal => "x86_rep_ins8_owned_terminal",
        X86RepOuts16OwnedTerminal => "x86_rep_outs16_owned_terminal",
        X86RepOuts32OwnedTerminal => "x86_rep_outs32_owned_terminal",
        X86RepOuts8OwnedTerminal => "x86_rep_outs8_owned_terminal",
    }
    [I64] => [I64], pure = false {
        X86RflagsSwap => "x86_rflags_swap",
    }
    [I8] => [I8], pure = false {
        X86SahfExchange => "x86_sahf_exchange",
    }
    [Vector(I32x4); 2] => [Vector(I32x4)], pure = true {
        X86Sha256msg1 => "x86_sha256msg1",
        X86Sha256msg2 => "x86_sha256msg2",
    }
    [Vector(I32x4); 3] => [Vector(I32x4)], pure = true {
        X86Sha256rnds2 => "x86_sha256rnds2",
    }
    [Vector(I8x16), Vector(I8x16)] => [Vector(I8x16)], pure = true {
        X86Ssse3Pshufb128 => "x86_ssse3_pshufb128",
    }
    [Vector(I64x4), Vector(I64x4), I32] => [Vector(I64x4)], pure = true {
        X86Vpclmulqdq256 => "x86_vpclmulqdq256",
    }
    [Vector(I64x8), Vector(I64x8), I32] => [Vector(I64x8)], pure = true {
        X86Vpclmulqdq512 => "x86_vpclmulqdq512",
    }
    [Vector(I32x4), Vector(I8x16), Vector(I8x16)] => [Vector(I32x4)], pure = true {
        X86AvxVpdpbssd128 => "x86_avx_vpdpbssd_128",
        X86AvxVpdpbssds128 => "x86_avx_vpdpbssds_128",
        X86AvxVpdpbsud128 => "x86_avx_vpdpbsud_128",
        X86AvxVpdpbsuds128 => "x86_avx_vpdpbsuds_128",
        X86AvxVpdpbusd128 => "x86_avx_vpdpbusd_128",
        X86Avx512Vpdpbusd128 => "x86_avx512_vpdpbusd_128",
        X86AvxVpdpbusds128 => "x86_avx_vpdpbusds_128",
        X86Avx512Vpdpbusds128 => "x86_avx512_vpdpbusds_128",
        X86AvxVpdpbuud128 => "x86_avx_vpdpbuud_128",
        X86AvxVpdpbuuds128 => "x86_avx_vpdpbuuds_128",
    }
    [Vector(I32x8), Vector(I8x32), Vector(I8x32)] => [Vector(I32x8)], pure = true {
        X86AvxVpdpbssd256 => "x86_avx_vpdpbssd_256",
        X86AvxVpdpbssds256 => "x86_avx_vpdpbssds_256",
        X86AvxVpdpbsud256 => "x86_avx_vpdpbsud_256",
        X86AvxVpdpbsuds256 => "x86_avx_vpdpbsuds_256",
        X86AvxVpdpbusd256 => "x86_avx_vpdpbusd_256",
        X86Avx512Vpdpbusd256 => "x86_avx512_vpdpbusd_256",
        X86AvxVpdpbusds256 => "x86_avx_vpdpbusds_256",
        X86Avx512Vpdpbusds256 => "x86_avx512_vpdpbusds_256",
        X86AvxVpdpbuud256 => "x86_avx_vpdpbuud_256",
        X86AvxVpdpbuuds256 => "x86_avx_vpdpbuuds_256",
    }
    [Vector(I32x16), Vector(I8x64), Vector(I8x64)] => [Vector(I32x16)], pure = true {
        X86Avx512Vpdpbusd512 => "x86_avx512_vpdpbusd_512",
        X86Avx512Vpdpbusds512 => "x86_avx512_vpdpbusds_512",
    }
    [Vector(I32x4), Vector(I16x8), Vector(I16x8)] => [Vector(I32x4)], pure = true {
        X86AvxVpdpwssd128 => "x86_avx_vpdpwssd_128",
        X86Avx512Vpdpwssd128 => "x86_avx512_vpdpwssd_128",
        X86AvxVpdpwssds128 => "x86_avx_vpdpwssds_128",
        X86Avx512Vpdpwssds128 => "x86_avx512_vpdpwssds_128",
        X86AvxVpdpwsud128 => "x86_avx_vpdpwsud_128",
        X86AvxVpdpwsuds128 => "x86_avx_vpdpwsuds_128",
        X86AvxVpdpwusd128 => "x86_avx_vpdpwusd_128",
        X86AvxVpdpwusds128 => "x86_avx_vpdpwusds_128",
        X86AvxVpdpwuud128 => "x86_avx_vpdpwuud_128",
        X86AvxVpdpwuuds128 => "x86_avx_vpdpwuuds_128",
    }
    [Vector(I32x8), Vector(I16x16), Vector(I16x16)] => [Vector(I32x8)], pure = true {
        X86AvxVpdpwssd256 => "x86_avx_vpdpwssd_256",
        X86Avx512Vpdpwssd256 => "x86_avx512_vpdpwssd_256",
        X86AvxVpdpwssds256 => "x86_avx_vpdpwssds_256",
        X86Avx512Vpdpwssds256 => "x86_avx512_vpdpwssds_256",
        X86AvxVpdpwsud256 => "x86_avx_vpdpwsud_256",
        X86AvxVpdpwsuds256 => "x86_avx_vpdpwsuds_256",
        X86AvxVpdpwusd256 => "x86_avx_vpdpwusd_256",
        X86AvxVpdpwusds256 => "x86_avx_vpdpwusds_256",
        X86AvxVpdpwuud256 => "x86_avx_vpdpwuud_256",
        X86AvxVpdpwuuds256 => "x86_avx_vpdpwuuds_256",
    }
    [Vector(I32x16), Vector(I16x32), Vector(I16x32)] => [Vector(I32x16)], pure = true {
        X86Avx512Vpdpwssd512 => "x86_avx512_vpdpwssd_512",
        X86Avx512Vpdpwssds512 => "x86_avx512_vpdpwssds_512",
    }
    [Vector(F32x4), Vector(BF16x8), Vector(BF16x8)] => [Vector(F32x4)], pure = false {
        X86Avx512Vdpbf16ps128 => "x86_avx512_vdpbf16ps_128",
    }
    [Vector(F32x4)] => [Vector(BF16x4)], pure = false {
        X86Avx512Vcvtneps2bf16128 => "x86_avx512_vcvtneps2bf16_128",
    }
    [Vector(F16x8), Vector(F16x8)] => [Vector(F16x8)], pure = false {
        X86Avx512Vaddph128 => "x86_avx512_vaddph_128",
        X86Avx512Vsubph128 => "x86_avx512_vsubph_128",
        X86Avx512Vmulph128 => "x86_avx512_vmulph_128",
        X86Avx512Vdivph128 => "x86_avx512_vdivph_128",
        X86Avx512Vminph128 => "x86_avx512_vminph_128",
        X86Avx512Vmaxph128 => "x86_avx512_vmaxph_128",
    }
    [Vector(F32x8), Vector(BF16x16), Vector(BF16x16)] => [Vector(F32x8)], pure = false {
        X86Avx512Vdpbf16ps256 => "x86_avx512_vdpbf16ps_256",
    }
    [Vector(F32x8)] => [Vector(BF16x8)], pure = false {
        X86Avx512Vcvtneps2bf16256 => "x86_avx512_vcvtneps2bf16_256",
    }
    [Vector(F16x16), Vector(F16x16)] => [Vector(F16x16)], pure = false {
        X86Avx512Vaddph256 => "x86_avx512_vaddph_256",
        X86Avx512Vsubph256 => "x86_avx512_vsubph_256",
        X86Avx512Vmulph256 => "x86_avx512_vmulph_256",
        X86Avx512Vdivph256 => "x86_avx512_vdivph_256",
        X86Avx512Vminph256 => "x86_avx512_vminph_256",
        X86Avx512Vmaxph256 => "x86_avx512_vmaxph_256",
    }
    [Vector(F32x16), Vector(BF16x32), Vector(BF16x32)] => [Vector(F32x16)], pure = false {
        X86Avx512Vdpbf16ps512 => "x86_avx512_vdpbf16ps_512",
    }
    [Vector(F32x16)] => [Vector(BF16x16)], pure = false {
        X86Avx512Vcvtneps2bf16512 => "x86_avx512_vcvtneps2bf16_512",
    }
    [Vector(F16x32), Vector(F16x32)] => [Vector(F16x32)], pure = false {
        X86Avx512Vaddph512 => "x86_avx512_vaddph_512",
        X86Avx512Vsubph512 => "x86_avx512_vsubph_512",
        X86Avx512Vmulph512 => "x86_avx512_vmulph_512",
        X86Avx512Vdivph512 => "x86_avx512_vdivph_512",
        X86Avx512Vminph512 => "x86_avx512_vminph_512",
        X86Avx512Vmaxph512 => "x86_avx512_vmaxph_512",
    }
}
