//! Exact SSE and AVX floating-point operations and bitwise vector forms.
use super::{Intrinsic, IntrinsicInfo};
use crate::Type::{F32, F64, I32, I64, Vector};
use crate::VectorType::{F32x4, F32x8, F64x2, F64x4, I8x16, I8x32, I32x4, I32x8, I64x2, I64x4};
use keel_asm_ir::x86::{Opcode, op};

// Build signature and opcode lookups from each row of the same table.
macro_rules! forms {
    (
        lookups { $($group:ident => $method:ident,)+ }
        signatures {
            $($params:expr => $returns:expr, pure = $pure:literal {
                $($kind:ident $id:ident => ($name:literal, $opcode:expr),)+
            })+
        }
    ) => {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Group { $($group,)+ SseTest }

        struct Form {
            group: Group,
            opcode: Opcode,
            info: IntrinsicInfo,
        }

        fn form(id: Intrinsic) -> Option<&'static Form> {
            Some(match id {
                $($(Intrinsic::$id => &Form {
                    group: Group::$kind,
                    opcode: $opcode,
                    info: IntrinsicInfo {
                        name: $name,
                        params: &$params,
                        returns: &$returns,
                        pure: $pure,
                    },
                },)+)+
                _ => return None,
            })
        }

        impl Intrinsic {
            $(pub fn $method(self) -> Option<Opcode> {
                let form = form(self)?;
                (form.group == Group::$group).then_some(form.opcode)
            })+
        }
    };
}

pub(super) fn info(id: Intrinsic) -> IntrinsicInfo {
    IntrinsicInfo {
        ..form(id).expect("SSE or AVX floating-point descriptor").info
    }
}

forms! {
    lookups {
        AvxConvert => x86_raw_fp_opcode,
        AvxCompare => x86_fp_compare_opcode,
        AvxBits => x86_pure_bits_opcode,
        AvxMisc => x86_fp_misc_opcode,
        SseConvert => x86_legacy_raw_fp_opcode,
        SseMisc => x86_legacy_fp_misc_opcode,
        SseCompare => x86_legacy_fp_compare_opcode,
        SseSignMask => x86_legacy_sign_mask_opcode,
        Sse3And41 => x86_legacy_fp_v2_opcode,
        AvxHorizontalDot => x86_fp_horizontal_dot_opcode,
    }
    signatures {
        [Vector(I32x4)] => [Vector(F64x2)], pure = false {
            AvxConvert X86AvxVcvtdq2pd128 => ("x86_avx_vcvtdq2pd128", op::VCVTDQ2PD),
            SseConvert X86Ssecvtdq2pd128 => ("x86_sse_cvtdq2pd128", Opcode::Cvtdq2pd),
        }
        [Vector(I32x4)] => [Vector(F64x4)], pure = false {
            AvxConvert X86AvxVcvtdq2pd256 => ("x86_avx_vcvtdq2pd256", op::VCVTDQ2PD),
        }
        [Vector(I32x4)] => [Vector(F32x4)], pure = false {
            AvxConvert X86AvxVcvtdq2ps128 => ("x86_avx_vcvtdq2ps128", op::VCVTDQ2PS),
            SseConvert X86Ssecvtdq2ps128 => ("x86_sse_cvtdq2ps128", Opcode::Cvtdq2ps),
        }
        [Vector(I32x8)] => [Vector(F32x8)], pure = false {
            AvxConvert X86AvxVcvtdq2ps256 => ("x86_avx_vcvtdq2ps256", op::VCVTDQ2PS),
        }
        [Vector(F64x2)] => [Vector(I32x4)], pure = false {
            AvxConvert X86AvxVcvtpd2dq128 => ("x86_avx_vcvtpd2dq128", op::VCVTPD2DQ),
            AvxConvert X86AvxVcvttpd2dq128 => ("x86_avx_vcvttpd2dq128", op::VCVTTPD2DQ),
            SseConvert X86Ssecvtpd2dq128 => ("x86_sse_cvtpd2dq128", Opcode::Cvtpd2dq),
            SseConvert X86Ssecvttpd2dq128 => ("x86_sse_cvttpd2dq128", Opcode::Cvttpd2dq),
        }
        [Vector(F64x4)] => [Vector(I32x4)], pure = false {
            AvxConvert X86AvxVcvtpd2dq256 => ("x86_avx_vcvtpd2dq256", op::VCVTPD2DQ),
            AvxConvert X86AvxVcvttpd2dq256 => ("x86_avx_vcvttpd2dq256", op::VCVTTPD2DQ),
        }
        [Vector(F64x2)] => [Vector(F32x4)], pure = false {
            AvxConvert X86AvxVcvtpd2ps128 => ("x86_avx_vcvtpd2ps128", op::VCVTPD2PS),
            SseConvert X86Ssecvtpd2ps128 => ("x86_sse_cvtpd2ps128", Opcode::Cvtpd2ps),
        }
        [Vector(F64x4)] => [Vector(F32x4)], pure = false {
            AvxConvert X86AvxVcvtpd2ps256 => ("x86_avx_vcvtpd2ps256", op::VCVTPD2PS),
        }
        [Vector(F32x4)] => [Vector(I32x4)], pure = false {
            AvxConvert X86AvxVcvtps2dq128 => ("x86_avx_vcvtps2dq128", op::VCVTPS2DQ),
            AvxConvert X86AvxVcvttps2dq128 => ("x86_avx_vcvttps2dq128", op::VCVTTPS2DQ),
            SseConvert X86Ssecvtps2dq128 => ("x86_sse_cvtps2dq128", Opcode::Cvtps2dq),
            SseConvert X86Ssecvttps2dq128 => ("x86_sse_cvttps2dq128", Opcode::Cvttps2dq),
        }
        [Vector(F32x8)] => [Vector(I32x8)], pure = false {
            AvxConvert X86AvxVcvtps2dq256 => ("x86_avx_vcvtps2dq256", op::VCVTPS2DQ),
            AvxConvert X86AvxVcvttps2dq256 => ("x86_avx_vcvttps2dq256", op::VCVTTPS2DQ),
        }
        [Vector(F32x4)] => [Vector(F64x2)], pure = false {
            AvxConvert X86AvxVcvtps2pd128 => ("x86_avx_vcvtps2pd128", op::VCVTPS2PD),
            SseConvert X86Ssecvtps2pd128 => ("x86_sse_cvtps2pd128", Opcode::Cvtps2pd),
        }
        [Vector(F32x4)] => [Vector(F64x4)], pure = false {
            AvxConvert X86AvxVcvtps2pd256 => ("x86_avx_vcvtps2pd256", op::VCVTPS2PD),
        }
        [F32] => [I32], pure = false {
            AvxConvert X86AvxVcvtss2si32 => ("x86_avx_vcvtss2si32", op::VCVTSS2SI),
            AvxConvert X86AvxVcvttss2si32 => ("x86_avx_vcvttss2si32", op::VCVTTSS2SI),
            SseConvert X86Ssecvtss2si32 => ("x86_sse_cvtss2si32", Opcode::Cvtss2si),
            SseConvert X86Ssecvttss2si32 => ("x86_sse_cvttss2si32", Opcode::Cvttss2si),
        }
        [F32] => [I64], pure = false {
            AvxConvert X86AvxVcvtss2si64 => ("x86_avx_vcvtss2si64", op::VCVTSS2SI),
            AvxConvert X86AvxVcvttss2si64 => ("x86_avx_vcvttss2si64", op::VCVTTSS2SI),
            SseConvert X86Ssecvtss2si64 => ("x86_sse_cvtss2si64", Opcode::Cvtss2si),
            SseConvert X86Ssecvttss2si64 => ("x86_sse_cvttss2si64", Opcode::Cvttss2si),
        }
        [F64] => [I32], pure = false {
            AvxConvert X86AvxVcvtsd2si32 => ("x86_avx_vcvtsd2si32", op::VCVTSD2SI),
            AvxConvert X86AvxVcvttsd2si32 => ("x86_avx_vcvttsd2si32", op::VCVTTSD2SI),
            SseConvert X86Ssecvtsd2si32 => ("x86_sse_cvtsd2si32", Opcode::Cvtsd2si),
            SseConvert X86Ssecvttsd2si32 => ("x86_sse_cvttsd2si32", Opcode::Cvttsd2si),
        }
        [F64] => [I64], pure = false {
            AvxConvert X86AvxVcvtsd2si64 => ("x86_avx_vcvtsd2si64", op::VCVTSD2SI),
            AvxConvert X86AvxVcvttsd2si64 => ("x86_avx_vcvttsd2si64", op::VCVTTSD2SI),
            SseConvert X86Ssecvtsd2si64 => ("x86_sse_cvtsd2si64", Opcode::Cvtsd2si),
            SseConvert X86Ssecvttsd2si64 => ("x86_sse_cvttsd2si64", Opcode::Cvttsd2si),
        }
        [I32] => [F32], pure = false {
            AvxConvert X86AvxVcvtsi2ss32 => ("x86_avx_vcvtsi2ss32", op::VCVTSI2SS),
            SseConvert X86Ssecvtsi2ss32 => ("x86_sse_cvtsi2ss32", Opcode::Cvtsi2ss),
        }
        [I64] => [F32], pure = false {
            AvxConvert X86AvxVcvtsi2ss64 => ("x86_avx_vcvtsi2ss64", op::VCVTSI2SS),
            SseConvert X86Ssecvtsi2ss64 => ("x86_sse_cvtsi2ss64", Opcode::Cvtsi2ss),
        }
        [I32] => [F64], pure = false {
            AvxConvert X86AvxVcvtsi2sd32 => ("x86_avx_vcvtsi2sd32", op::VCVTSI2SD),
            SseConvert X86Ssecvtsi2sd32 => ("x86_sse_cvtsi2sd32", Opcode::Cvtsi2sd),
        }
        [I64] => [F64], pure = false {
            AvxConvert X86AvxVcvtsi2sd64 => ("x86_avx_vcvtsi2sd64", op::VCVTSI2SD),
            SseConvert X86Ssecvtsi2sd64 => ("x86_sse_cvtsi2sd64", Opcode::Cvtsi2sd),
        }
        [F64] => [F32], pure = false {
            AvxConvert X86AvxVcvtsd2ss => ("x86_avx_vcvtsd2ss", op::VCVTSD2SS),
            SseConvert X86Ssecvtsd2ss => ("x86_sse_cvtsd2ss", Opcode::Cvtsd2ss),
        }
        [F32] => [F64], pure = false {
            AvxConvert X86AvxVcvtss2sd => ("x86_avx_vcvtss2sd", op::VCVTSS2SD),
            SseConvert X86Ssecvtss2sd => ("x86_sse_cvtss2sd", Opcode::Cvtss2sd),
        }
        [Vector(F32x4), Vector(F32x4), I32] => [Vector(I32x4)], pure = false {
            AvxCompare X86AvxVcmpps128 => ("x86_avx_vcmpps128", op::VCMPPS),
            SseCompare X86SseCmpps128 => ("x86_sse_cmpps128", Opcode::Cmpps),
        }
        [Vector(F32x8), Vector(F32x8), I32] => [Vector(I32x8)], pure = false {
            AvxCompare X86AvxVcmpps256 => ("x86_avx_vcmpps256", op::VCMPPS),
        }
        [Vector(F64x2), Vector(F64x2), I32] => [Vector(I64x2)], pure = false {
            AvxCompare X86AvxVcmppd128 => ("x86_avx_vcmppd128", op::VCMPPD),
            SseCompare X86SseCmppd128 => ("x86_sse_cmppd128", Opcode::Cmppd),
        }
        [Vector(F64x4), Vector(F64x4), I32] => [Vector(I64x4)], pure = false {
            AvxCompare X86AvxVcmppd256 => ("x86_avx_vcmppd256", op::VCMPPD),
        }
        [F32, F32, I32] => [I32], pure = false {
            AvxCompare X86AvxVcmpss => ("x86_avx_vcmpss", op::VCMPSS),
            SseCompare X86SseCmpss => ("x86_sse_cmpss", Opcode::Cmpss),
        }
        [F64, F64, I32] => [I64], pure = false {
            AvxCompare X86AvxVcmpsd => ("x86_avx_vcmpsd", op::VCMPSD),
            SseCompare X86SseCmpsd => ("x86_sse_cmpsd", Opcode::Cmpsd),
        }
        [Vector(F32x4), Vector(I32x4)] => [Vector(F32x4)], pure = true {
            AvxBits X86AvxVpermilps128 => ("x86_avx_vpermilps128", op::VPERMILPS),
        }
        [Vector(F32x8), Vector(I32x8)] => [Vector(F32x8)], pure = true {
            AvxBits X86AvxVpermilps256 => ("x86_avx_vpermilps256", op::VPERMILPS),
            AvxBits X86Avx2Vpermps256 => ("x86_avx2_vpermps256", op::VPERMPS),
        }
        [Vector(F64x2), Vector(I64x2)] => [Vector(F64x2)], pure = true {
            AvxBits X86AvxVpermilpd128 => ("x86_avx_vpermilpd128", op::VPERMILPD),
        }
        [Vector(F64x4), Vector(I64x4)] => [Vector(F64x4)], pure = true {
            AvxBits X86AvxVpermilpd256 => ("x86_avx_vpermilpd256", op::VPERMILPD),
        }
        [Vector(I32x8), Vector(I32x8)] => [Vector(I32x8)], pure = true {
            AvxBits X86Avx2Vpermd256 => ("x86_avx2_vpermd256", op::VPERMD),
        }
        [Vector(F32x4)] => [I32], pure = true {
            AvxBits X86AvxVmovmskps128 => ("x86_avx_vmovmskps128", op::VMOVMSKPS),
            SseSignMask X86SseMovmskps128 => ("x86_sse_movmskps128", Opcode::Movmskps),
        }
        [Vector(F32x8)] => [I32], pure = true {
            AvxBits X86AvxVmovmskps256 => ("x86_avx_vmovmskps256", op::VMOVMSKPS),
        }
        [Vector(F64x2)] => [I32], pure = true {
            AvxBits X86AvxVmovmskpd128 => ("x86_avx_vmovmskpd128", op::VMOVMSKPD),
            SseSignMask X86SseMovmskpd128 => ("x86_sse_movmskpd128", Opcode::Movmskpd),
        }
        [Vector(F64x4)] => [I32], pure = true {
            AvxBits X86AvxVmovmskpd256 => ("x86_avx_vmovmskpd256", op::VMOVMSKPD),
        }
        [Vector(I8x16)] => [I32], pure = true {
            AvxBits X86AvxVpmovmskb128 => ("x86_avx_vpmovmskb128", op::VPMOVMSKB),
            SseSignMask X86SsePmovmskb128 => ("x86_sse_pmovmskb128", Opcode::Pmovmskb),
        }
        [Vector(I8x32)] => [I32], pure = true {
            AvxBits X86Avx2Vpmovmskb256 => ("x86_avx2_vpmovmskb256", op::VPMOVMSKB),
        }
        [Vector(F32x4), Vector(F32x4)] => [I32], pure = true {
            AvxBits X86AvxVtestps128 => ("x86_avx_vtestps128", op::VTESTPS),
        }
        [Vector(F32x8), Vector(F32x8)] => [I32], pure = true {
            AvxBits X86AvxVtestps256 => ("x86_avx_vtestps256", op::VTESTPS),
        }
        [Vector(F64x2), Vector(F64x2)] => [I32], pure = true {
            AvxBits X86AvxVtestpd128 => ("x86_avx_vtestpd128", op::VTESTPD),
        }
        [Vector(F64x4), Vector(F64x4)] => [I32], pure = true {
            AvxBits X86AvxVtestpd256 => ("x86_avx_vtestpd256", op::VTESTPD),
        }
        [Vector(I8x16), Vector(I8x16)] => [I32], pure = true {
            AvxBits X86AvxVptest128 => ("x86_avx_vptest128", op::VPTEST),
            SseTest X86Sse41Ptest128 => ("x86_sse41_ptest128", op::PTEST),
        }
        [Vector(I8x32), Vector(I8x32)] => [I32], pure = true {
            AvxBits X86AvxVptest256 => ("x86_avx_vptest256", op::VPTEST),
        }
        [Vector(F32x4), Vector(F32x4)] => [Vector(F32x4)], pure = false {
            AvxMisc X86AvxVaddps128 => ("x86_avx_vaddps128", Opcode::Vaddps),
            AvxMisc X86AvxVsubps128 => ("x86_avx_vsubps128", Opcode::Vsubps),
            AvxMisc X86AvxVmulps128 => ("x86_avx_vmulps128", Opcode::Vmulps),
            AvxMisc X86AvxVdivps128 => ("x86_avx_vdivps128", Opcode::Vdivps),
            AvxMisc X86AvxVminps128 => ("x86_avx_vminps128", op::VMINPS),
            AvxMisc X86AvxVmaxps128 => ("x86_avx_vmaxps128", op::VMAXPS),
            SseMisc X86SseAddps128 => ("x86_sse_addps128", Opcode::Addps),
            SseMisc X86SseSubps128 => ("x86_sse_subps128", Opcode::Subps),
            SseMisc X86SseMulps128 => ("x86_sse_mulps128", Opcode::Mulps),
            SseMisc X86SseDivps128 => ("x86_sse_divps128", Opcode::Divps),
            SseMisc X86SseMinps128 => ("x86_sse_minps128", Opcode::Minps),
            SseMisc X86SseMaxps128 => ("x86_sse_maxps128", Opcode::Maxps),
            Sse3And41 X86Sse3Haddps => ("x86_sse3_haddps", op::HADDPS),
            Sse3And41 X86Sse3Hsubps => ("x86_sse3_hsubps", op::HSUBPS),
            Sse3And41 X86Sse3Addsubps => ("x86_sse3_addsubps", op::ADDSUBPS),
            AvxHorizontalDot X86AvxVhaddps128 => ("x86_avx_vhaddps128", op::VHADDPS),
            AvxHorizontalDot X86AvxVhsubps128 => ("x86_avx_vhsubps128", op::VHSUBPS),
            AvxHorizontalDot X86AvxVaddsubps128 => ("x86_avx_vaddsubps128", op::VADDSUBPS),
        }
        [Vector(F64x2), Vector(F64x2)] => [Vector(F64x2)], pure = false {
            AvxMisc X86AvxVaddpd128 => ("x86_avx_vaddpd128", Opcode::Vaddpd),
            AvxMisc X86AvxVsubpd128 => ("x86_avx_vsubpd128", Opcode::Vsubpd),
            AvxMisc X86AvxVmulpd128 => ("x86_avx_vmulpd128", Opcode::Vmulpd),
            AvxMisc X86AvxVdivpd128 => ("x86_avx_vdivpd128", Opcode::Vdivpd),
            AvxMisc X86AvxVminpd128 => ("x86_avx_vminpd128", op::VMINPD),
            AvxMisc X86AvxVmaxpd128 => ("x86_avx_vmaxpd128", op::VMAXPD),
            SseMisc X86SseAddpd128 => ("x86_sse_addpd128", Opcode::Addpd),
            SseMisc X86SseSubpd128 => ("x86_sse_subpd128", Opcode::Subpd),
            SseMisc X86SseMulpd128 => ("x86_sse_mulpd128", Opcode::Mulpd),
            SseMisc X86SseDivpd128 => ("x86_sse_divpd128", Opcode::Divpd),
            SseMisc X86SseMinpd128 => ("x86_sse_minpd128", Opcode::Minpd),
            SseMisc X86SseMaxpd128 => ("x86_sse_maxpd128", Opcode::Maxpd),
            Sse3And41 X86Sse3Haddpd => ("x86_sse3_haddpd", op::HADDPD),
            Sse3And41 X86Sse3Hsubpd => ("x86_sse3_hsubpd", op::HSUBPD),
            Sse3And41 X86Sse3Addsubpd => ("x86_sse3_addsubpd", op::ADDSUBPD),
            AvxHorizontalDot X86AvxVhaddpd128 => ("x86_avx_vhaddpd128", op::VHADDPD),
            AvxHorizontalDot X86AvxVhsubpd128 => ("x86_avx_vhsubpd128", op::VHSUBPD),
            AvxHorizontalDot X86AvxVaddsubpd128 => ("x86_avx_vaddsubpd128", op::VADDSUBPD),
        }
        [F32, F32] => [F32], pure = false {
            AvxMisc X86AvxVaddss => ("x86_avx_vaddss", Opcode::Vaddss),
            AvxMisc X86AvxVsubss => ("x86_avx_vsubss", Opcode::Vsubss),
            AvxMisc X86AvxVmulss => ("x86_avx_vmulss", Opcode::Vmulss),
            AvxMisc X86AvxVdivss => ("x86_avx_vdivss", Opcode::Vdivss),
            AvxMisc X86AvxVminss => ("x86_avx_vminss", Opcode::Vminss),
            AvxMisc X86AvxVmaxss => ("x86_avx_vmaxss", Opcode::Vmaxss),
            SseMisc X86SseAddss => ("x86_sse_addss", Opcode::Addss),
            SseMisc X86SseSubss => ("x86_sse_subss", Opcode::Subss),
            SseMisc X86SseMulss => ("x86_sse_mulss", Opcode::Mulss),
            SseMisc X86SseDivss => ("x86_sse_divss", Opcode::Divss),
            SseMisc X86SseMinss => ("x86_sse_minss", Opcode::Minss),
            SseMisc X86SseMaxss => ("x86_sse_maxss", Opcode::Maxss),
        }
        [F64, F64] => [F64], pure = false {
            AvxMisc X86AvxVaddsd => ("x86_avx_vaddsd", Opcode::Vaddsd),
            AvxMisc X86AvxVsubsd => ("x86_avx_vsubsd", Opcode::Vsubsd),
            AvxMisc X86AvxVmulsd => ("x86_avx_vmulsd", Opcode::Vmulsd),
            AvxMisc X86AvxVdivsd => ("x86_avx_vdivsd", Opcode::Vdivsd),
            AvxMisc X86AvxVminsd => ("x86_avx_vminsd", Opcode::Vminsd),
            AvxMisc X86AvxVmaxsd => ("x86_avx_vmaxsd", Opcode::Vmaxsd),
            SseMisc X86SseAddsd => ("x86_sse_addsd", Opcode::Addsd),
            SseMisc X86SseSubsd => ("x86_sse_subsd", Opcode::Subsd),
            SseMisc X86SseMulsd => ("x86_sse_mulsd", Opcode::Mulsd),
            SseMisc X86SseDivsd => ("x86_sse_divsd", Opcode::Divsd),
            SseMisc X86SseMinsd => ("x86_sse_minsd", Opcode::Minsd),
            SseMisc X86SseMaxsd => ("x86_sse_maxsd", Opcode::Maxsd),
        }
        [Vector(F32x8), Vector(F32x8)] => [Vector(F32x8)], pure = false {
            AvxMisc X86AvxVaddps256 => ("x86_avx_vaddps256", Opcode::Vaddps),
            AvxMisc X86AvxVsubps256 => ("x86_avx_vsubps256", Opcode::Vsubps),
            AvxMisc X86AvxVmulps256 => ("x86_avx_vmulps256", Opcode::Vmulps),
            AvxMisc X86AvxVdivps256 => ("x86_avx_vdivps256", Opcode::Vdivps),
            AvxMisc X86AvxVminps256 => ("x86_avx_vminps256", op::VMINPS),
            AvxMisc X86AvxVmaxps256 => ("x86_avx_vmaxps256", op::VMAXPS),
            AvxHorizontalDot X86AvxVhaddps256 => ("x86_avx_vhaddps256", op::VHADDPS),
            AvxHorizontalDot X86AvxVhsubps256 => ("x86_avx_vhsubps256", op::VHSUBPS),
            AvxHorizontalDot X86AvxVaddsubps256 => ("x86_avx_vaddsubps256", op::VADDSUBPS),
        }
        [Vector(F64x4), Vector(F64x4)] => [Vector(F64x4)], pure = false {
            AvxMisc X86AvxVaddpd256 => ("x86_avx_vaddpd256", Opcode::Vaddpd),
            AvxMisc X86AvxVsubpd256 => ("x86_avx_vsubpd256", Opcode::Vsubpd),
            AvxMisc X86AvxVmulpd256 => ("x86_avx_vmulpd256", Opcode::Vmulpd),
            AvxMisc X86AvxVdivpd256 => ("x86_avx_vdivpd256", Opcode::Vdivpd),
            AvxMisc X86AvxVminpd256 => ("x86_avx_vminpd256", op::VMINPD),
            AvxMisc X86AvxVmaxpd256 => ("x86_avx_vmaxpd256", op::VMAXPD),
            AvxHorizontalDot X86AvxVhaddpd256 => ("x86_avx_vhaddpd256", op::VHADDPD),
            AvxHorizontalDot X86AvxVhsubpd256 => ("x86_avx_vhsubpd256", op::VHSUBPD),
            AvxHorizontalDot X86AvxVaddsubpd256 => ("x86_avx_vaddsubpd256", op::VADDSUBPD),
        }
        [Vector(F32x4)] => [Vector(F32x4)], pure = false {
            AvxMisc X86AvxVsqrtps128 => ("x86_avx_vsqrtps128", op::VSQRTPS),
            AvxMisc X86AvxVrcpps128 => ("x86_avx_vrcpps128", op::VRCPPS),
            AvxMisc X86AvxVrsqrtps128 => ("x86_avx_vrsqrtps128", op::VRSQRTPS),
            SseMisc X86SseSqrtps128 => ("x86_sse_sqrtps128", Opcode::Sqrtps),
            SseMisc X86SseRcpps128 => ("x86_sse_rcpps128", Opcode::Rcpps),
            SseMisc X86SseRsqrtps128 => ("x86_sse_rsqrtps128", Opcode::Rsqrtps),
        }
        [Vector(F64x2)] => [Vector(F64x2)], pure = false {
            AvxMisc X86AvxVsqrtpd128 => ("x86_avx_vsqrtpd128", op::VSQRTPD),
            SseMisc X86SseSqrtpd128 => ("x86_sse_sqrtpd128", Opcode::Sqrtpd),
        }
        [F32] => [F32], pure = false {
            AvxMisc X86AvxVsqrtss => ("x86_avx_vsqrtss", Opcode::Vsqrtss),
            AvxMisc X86AvxVrcpss => ("x86_avx_vrcpss", op::VRCPSS),
            AvxMisc X86AvxVrsqrtss => ("x86_avx_vrsqrtss", op::VRSQRTSS),
            SseMisc X86SseSqrtss => ("x86_sse_sqrtss", Opcode::Sqrtss),
            SseMisc X86SseRcpss => ("x86_sse_rcpss", Opcode::Rcpss),
            SseMisc X86SseRsqrtss => ("x86_sse_rsqrtss", Opcode::Rsqrtss),
        }
        [F64] => [F64], pure = false {
            AvxMisc X86AvxVsqrtsd => ("x86_avx_vsqrtsd", Opcode::Vsqrtsd),
            SseMisc X86SseSqrtsd => ("x86_sse_sqrtsd", Opcode::Sqrtsd),
        }
        [Vector(F32x8)] => [Vector(F32x8)], pure = false {
            AvxMisc X86AvxVsqrtps256 => ("x86_avx_vsqrtps256", op::VSQRTPS),
            AvxMisc X86AvxVrcpps256 => ("x86_avx_vrcpps256", op::VRCPPS),
            AvxMisc X86AvxVrsqrtps256 => ("x86_avx_vrsqrtps256", op::VRSQRTPS),
        }
        [Vector(F64x4)] => [Vector(F64x4)], pure = false {
            AvxMisc X86AvxVsqrtpd256 => ("x86_avx_vsqrtpd256", op::VSQRTPD),
        }
        [Vector(F32x4), I32] => [Vector(F32x4)], pure = false {
            AvxMisc X86AvxVroundps128 => ("x86_avx_vroundps128", op::VROUNDPS),
            Sse3And41 X86Sse41Roundps128 => ("x86_sse41_roundps128", op::ROUNDPS),
        }
        [Vector(F32x8), I32] => [Vector(F32x8)], pure = false {
            AvxMisc X86AvxVroundps256 => ("x86_avx_vroundps256", op::VROUNDPS),
        }
        [Vector(F64x2), I32] => [Vector(F64x2)], pure = false {
            AvxMisc X86AvxVroundpd128 => ("x86_avx_vroundpd128", op::VROUNDPD),
            Sse3And41 X86Sse41Roundpd128 => ("x86_sse41_roundpd128", op::ROUNDPD),
        }
        [Vector(F64x4), I32] => [Vector(F64x4)], pure = false {
            AvxMisc X86AvxVroundpd256 => ("x86_avx_vroundpd256", op::VROUNDPD),
        }
        [F32, I32] => [F32], pure = false {
            AvxMisc X86AvxVroundss => ("x86_avx_vroundss", Opcode::Vroundss),
            Sse3And41 X86Sse41Roundss => ("x86_sse41_roundss", Opcode::Roundss),
        }
        [F64, I32] => [F64], pure = false {
            AvxMisc X86AvxVroundsd => ("x86_avx_vroundsd", Opcode::Vroundsd),
            Sse3And41 X86Sse41Roundsd => ("x86_sse41_roundsd", Opcode::Roundsd),
        }
        [F32, F32] => [I32], pure = false {
            AvxMisc X86AvxVcomiss => ("x86_avx_vcomiss", op::VCOMISS),
            AvxMisc X86AvxVucomiss => ("x86_avx_vucomiss", Opcode::Vucomiss),
            SseMisc X86SseComiss => ("x86_sse_comiss", Opcode::Comiss),
            SseMisc X86SseUcomiss => ("x86_sse_ucomiss", Opcode::Ucomiss),
        }
        [F64, F64] => [I32], pure = false {
            AvxMisc X86AvxVcomisd => ("x86_avx_vcomisd", op::VCOMISD),
            AvxMisc X86AvxVucomisd => ("x86_avx_vucomisd", Opcode::Vucomisd),
            SseMisc X86SseComisd => ("x86_sse_comisd", Opcode::Comisd),
            SseMisc X86SseUcomisd => ("x86_sse_ucomisd", Opcode::Ucomisd),
        }
        [Vector(F32x4), Vector(F32x4), I32] => [Vector(F32x4)], pure = false {
            Sse3And41 X86Sse41Dpps => ("x86_sse41_dpps", op::DPPS),
            AvxHorizontalDot X86AvxVdpps128 => ("x86_avx_vdpps128", op::VDPPS),
        }
        [Vector(F64x2), Vector(F64x2), I32] => [Vector(F64x2)], pure = false {
            Sse3And41 X86Sse41Dppd => ("x86_sse41_dppd", op::DPPD),
            AvxHorizontalDot X86AvxVdppd128 => ("x86_avx_vdppd128", op::VDPPD),
        }
        [Vector(F32x8), Vector(F32x8), I32] => [Vector(F32x8)], pure = false {
            AvxHorizontalDot X86AvxVdpps256 => ("x86_avx_vdpps256", op::VDPPS),
        }
    }
}
