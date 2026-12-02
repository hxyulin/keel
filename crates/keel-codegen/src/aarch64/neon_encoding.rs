//! AArch64 encodings with ordinary, size-dependent and scalar-only forms identified explicitly.
use super::Opcode;
use keel_ir::NeonIntrinsic as N;

enum ScalarEncoding {
    Fixed(Opcode),
    Sized(Opcode),
    Float(Opcode, Opcode),
}

macro_rules! encodings {
    (
        shared {
            $($id:ident => $vector:ident, $kind:ident($($scalar:ident),+),)+
        }
        vector_only {
            $($vec_id:ident => $vec_only:ident,)+
        }
        scalar_only {
            $($scalar_id:ident => $scalar_kind:ident($($scalar_only:ident),+),)+
        }
    ) => {
        pub(super) fn vector(op: N) -> Opcode {
            match op {
                $(N::$id => Opcode::$vector,)+
                $(N::$vec_id => Opcode::$vec_only,)+
                _ => unreachable!("verified vector Advanced SIMD form: {op}"),
            }
        }

        pub(super) fn scalar(op: N, bytes: u32) -> (Opcode, bool) {
            let form = match op {
                $(N::$id => ScalarEncoding::$kind($(Opcode::$scalar),+),)+
                $(N::$scalar_id => ScalarEncoding::$scalar_kind($(Opcode::$scalar_only),+),)+
                _ => unreachable!("verified scalar Advanced SIMD form: {op}"),
            };
            match form {
                ScalarEncoding::Fixed(op) => (op, true),
                ScalarEncoding::Sized(op) => (op, false),
                ScalarEncoding::Float(single, double) => (if bytes == 4 { single } else { double }, true),
            }
        }
    };
}

encodings! {
    shared {
        Scvtf => SCVTF_asimdmisc_R, Sized(SCVTF_asisdmisc_R),
        Ucvtf => UCVTF_asimdmisc_R, Sized(UCVTF_asisdmisc_R),
        Fcvtas => FCVTAS_asimdmisc_R, Sized(FCVTAS_asisdmisc_R),
        Fcvtau => FCVTAU_asimdmisc_R, Sized(FCVTAU_asisdmisc_R),
        Fcvtms => FCVTMS_asimdmisc_R, Sized(FCVTMS_asisdmisc_R),
        Fcvtmu => FCVTMU_asimdmisc_R, Sized(FCVTMU_asisdmisc_R),
        Fcvtns => FCVTNS_asimdmisc_R, Sized(FCVTNS_asisdmisc_R),
        Fcvtnu => FCVTNU_asimdmisc_R, Sized(FCVTNU_asisdmisc_R),
        Fcvtps => FCVTPS_asimdmisc_R, Sized(FCVTPS_asisdmisc_R),
        Fcvtpu => FCVTPU_asimdmisc_R, Sized(FCVTPU_asisdmisc_R),
        Fcvtzs => FCVTZS_asimdmisc_R, Sized(FCVTZS_asisdmisc_R),
        Fcvtzu => FCVTZU_asimdmisc_R, Sized(FCVTZU_asisdmisc_R),
        Sqshrn => SQSHRN_asimdshf_N, Sized(SQSHRN_asisdshf_N),
        Uqshrn => UQSHRN_asimdshf_N, Sized(UQSHRN_asisdshf_N),
        Sqrshrn => SQRSHRN_asimdshf_N, Sized(SQRSHRN_asisdshf_N),
        Uqrshrn => UQRSHRN_asimdshf_N, Sized(UQRSHRN_asisdshf_N),
        Sqshrun => SQSHRUN_asimdshf_N, Sized(SQSHRUN_asisdshf_N),
        Sqrshrun => SQRSHRUN_asimdshf_N, Sized(SQRSHRUN_asisdshf_N),
        SshrImm => SSHR_asimdshf_R, Sized(SSHR_asisdshf_R),
        UshrImm => USHR_asimdshf_R, Sized(USHR_asisdshf_R),
        SrshrImm => SRSHR_asimdshf_R, Sized(SRSHR_asisdshf_R),
        UrshrImm => URSHR_asimdshf_R, Sized(URSHR_asisdshf_R),
        ShlImm => SHL_asimdshf_R, Sized(SHL_asisdshf_R),
        SqshlImm => SQSHL_asimdshf_R, Sized(SQSHL_asisdshf_R),
        UqshlImm => UQSHL_asimdshf_R, Sized(UQSHL_asisdshf_R),
        Sqshlu => SQSHLU_asimdshf_R, Sized(SQSHLU_asisdshf_R),
        Sli => SLI_asimdshf_R, Sized(SLI_asisdshf_R),
        Sri => SRI_asimdshf_R, Sized(SRI_asisdshf_R),
        Ssra => SSRA_asimdshf_R, Sized(SSRA_asisdshf_R),
        Usra => USRA_asimdshf_R, Sized(USRA_asisdshf_R),
        Srsra => SRSRA_asimdshf_R, Sized(SRSRA_asisdshf_R),
        Ursra => URSRA_asimdshf_R, Sized(URSRA_asisdshf_R),
        ScvtfFixed => SCVTF_asimdshf_C, Sized(SCVTF_asisdshf_C),
        UcvtfFixed => UCVTF_asimdshf_C, Sized(UCVTF_asisdshf_C),
        FcvtzsFixed => FCVTZS_asimdshf_C, Sized(FCVTZS_asisdshf_C),
        FcvtzuFixed => FCVTZU_asimdshf_C, Sized(FCVTZU_asisdshf_C),
        Sqdmull => SQDMULL_asimddiff_L, Sized(SQDMULL_asisddiff_only),
        Sqdmlal => SQDMLAL_asimddiff_L, Sized(SQDMLAL_asisddiff_only),
        Sqdmlsl => SQDMLSL_asimddiff_L, Sized(SQDMLSL_asisddiff_only),
        Sqxtn => SQXTN_asimdmisc_N, Sized(SQXTN_asisdmisc_N),
        Uqxtn => UQXTN_asimdmisc_N, Sized(UQXTN_asisdmisc_N),
        Sqxtun => SQXTUN_asimdmisc_N, Sized(SQXTUN_asisdmisc_N),
        Sshl => SSHL_asimdsame_only, Fixed(SSHL_asisdsame_only),
        Ushl => USHL_asimdsame_only, Fixed(USHL_asisdsame_only),
        Fabs => FABS_asimdmisc_R, Float(FABS_S_floatdp1, FABS_D_floatdp1),
        Fneg => FNEG_asimdmisc_R, Float(FNEG_S_floatdp1, FNEG_D_floatdp1),
        Fsqrt => FSQRT_asimdmisc_R, Float(FSQRT_S_floatdp1, FSQRT_D_floatdp1),
        Frintn => FRINTN_asimdmisc_R, Float(FRINTN_S_floatdp1, FRINTN_D_floatdp1),
        Frintp => FRINTP_asimdmisc_R, Float(FRINTP_S_floatdp1, FRINTP_D_floatdp1),
        Frintm => FRINTM_asimdmisc_R, Float(FRINTM_S_floatdp1, FRINTM_D_floatdp1),
        Frintz => FRINTZ_asimdmisc_R, Float(FRINTZ_S_floatdp1, FRINTZ_D_floatdp1),
        Fadd => FADD_asimdsame_only, Float(FADD_S_floatdp2, FADD_D_floatdp2),
        Fsub => FSUB_asimdsame_only, Float(FSUB_S_floatdp2, FSUB_D_floatdp2),
        Fmul => FMUL_asimdsame_only, Float(FMUL_S_floatdp2, FMUL_D_floatdp2),
        Fdiv => FDIV_asimdsame_only, Float(FDIV_S_floatdp2, FDIV_D_floatdp2),
        Fmin => FMIN_asimdsame_only, Float(FMIN_S_floatdp2, FMIN_D_floatdp2),
        Fmax => FMAX_asimdsame_only, Float(FMAX_S_floatdp2, FMAX_D_floatdp2),
        Faddp => FADDP_asimdsame_only, Sized(FADDP_asisdpair_only_SD),
        Fminp => FMINP_asimdsame_only, Sized(FMINP_asisdpair_only_SD),
        Fmaxp => FMAXP_asimdsame_only, Sized(FMAXP_asisdpair_only_SD),
        Fminnmp => FMINNMP_asimdsame_only, Sized(FMINNMP_asisdpair_only_SD),
        Fmaxnmp => FMAXNMP_asimdsame_only, Sized(FMAXNMP_asisdpair_only_SD),
        Fcmeq => FCMEQ_asimdsame_only, Sized(FCMEQ_asisdsame_only),
        Fcmge => FCMGE_asimdsame_only, Sized(FCMGE_asisdsame_only),
        Fcmgt => FCMGT_asimdsame_only, Sized(FCMGT_asisdsame_only),
        Facge => FACGE_asimdsame_only, Sized(FACGE_asisdsame_only),
        Facgt => FACGT_asimdsame_only, Sized(FACGT_asisdsame_only),
        Sqadd => SQADD_asimdsame_only, Sized(SQADD_asisdsame_only),
        Uqadd => UQADD_asimdsame_only, Sized(UQADD_asisdsame_only),
        Sqsub => SQSUB_asimdsame_only, Sized(SQSUB_asisdsame_only),
        Uqsub => UQSUB_asimdsame_only, Sized(UQSUB_asisdsame_only),
        Suqadd => SUQADD_asimdmisc_R, Sized(SUQADD_asisdmisc_R),
        Usqadd => USQADD_asimdmisc_R, Sized(USQADD_asisdmisc_R),
        Sqabs => SQABS_asimdmisc_R, Sized(SQABS_asisdmisc_R),
        Sqneg => SQNEG_asimdmisc_R, Sized(SQNEG_asisdmisc_R),
        Sqshl => SQSHL_asimdsame_only, Sized(SQSHL_asisdsame_only),
        Uqshl => UQSHL_asimdsame_only, Sized(UQSHL_asisdsame_only),
        Sqrshl => SQRSHL_asimdsame_only, Sized(SQRSHL_asisdsame_only),
        Uqrshl => UQRSHL_asimdsame_only, Sized(UQRSHL_asisdsame_only),
        Srshl => SRSHL_asimdsame_only, Fixed(SRSHL_asisdsame_only),
        Urshl => URSHL_asimdsame_only, Fixed(URSHL_asisdsame_only),
        Sqdmulh => SQDMULH_asimdsame_only, Sized(SQDMULH_asisdsame_only),
        Sqrdmulh => SQRDMULH_asimdsame_only, Sized(SQRDMULH_asisdsame_only),
        Fmla => FMLA_asimdsame_only, Fixed(FMLA_asisdelem_R_SD),
        Fmls => FMLS_asimdsame_only, Fixed(FMLS_asisdelem_R_SD),
        Fmulx => FMULX_asimdsame_only, Sized(FMULX_asisdsame_only),
        Fabd => FABD_asimdsame_only, Sized(FABD_asisdsame_only),
        Frecpe => FRECPE_asimdmisc_R, Sized(FRECPE_asisdmisc_R),
        Frsqrte => FRSQRTE_asimdmisc_R, Sized(FRSQRTE_asisdmisc_R),
        Frecps => FRECPS_asimdsame_only, Sized(FRECPS_asisdsame_only),
        Frsqrts => FRSQRTS_asimdsame_only, Sized(FRSQRTS_asisdsame_only),
        Frinta => FRINTA_asimdmisc_R, Float(FRINTA_S_floatdp1, FRINTA_D_floatdp1),
        Frintx => FRINTX_asimdmisc_R, Float(FRINTX_S_floatdp1, FRINTX_D_floatdp1),
        Fminnm => FMINNM_asimdsame_only, Float(FMINNM_S_floatdp2, FMINNM_D_floatdp2),
        Fmaxnm => FMAXNM_asimdsame_only, Float(FMAXNM_S_floatdp2, FMAXNM_D_floatdp2),
    }
    vector_only {
        Shrn => SHRN_asimdshf_N,
        Rshrn => RSHRN_asimdshf_N,
        Saddl => SADDL_asimddiff_L,
        Uaddl => UADDL_asimddiff_L,
        Ssubl => SSUBL_asimddiff_L,
        Usubl => USUBL_asimddiff_L,
        Smull => SMULL_asimddiff_L,
        Umull => UMULL_asimddiff_L,
        Sabdl => SABDL_asimddiff_L,
        Uabdl => UABDL_asimddiff_L,
        Smlal => SMLAL_asimddiff_L,
        Umlal => UMLAL_asimddiff_L,
        Smlsl => SMLSL_asimddiff_L,
        Umlsl => UMLSL_asimddiff_L,
        Sabal => SABAL_asimddiff_L,
        Uabal => UABAL_asimddiff_L,
        Pmull => PMULL_asimddiff_L,
        Saddw => SADDW_asimddiff_W,
        Uaddw => UADDW_asimddiff_W,
        Ssubw => SSUBW_asimddiff_W,
        Usubw => USUBW_asimddiff_W,
        Addhn => ADDHN_asimddiff_N,
        Raddhn => RADDHN_asimddiff_N,
        Subhn => SUBHN_asimddiff_N,
        Rsubhn => RSUBHN_asimddiff_N,
        Urecpe => URECPE_asimdmisc_R,
        Ursqrte => URSQRTE_asimdmisc_R,
        Frinti => FRINTI_asimdmisc_R,
        Pmul => PMUL_asimdsame_only,
    }
    scalar_only {
        Fcvtxn => Sized(FCVTXN_asisdmisc_N),
        Frecpx => Sized(FRECPX_asisdmisc_R),
    }
}
