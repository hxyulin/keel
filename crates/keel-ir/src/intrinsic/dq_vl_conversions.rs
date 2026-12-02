//! DQ and VL floating conversions share their encoded shapes and IR signatures.
use super::{Intrinsic, IntrinsicInfo};
use crate::{Type, VectorType};
use keel_asm_ir::x86::EvexMnemonic;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    Dq,
    Vl,
}

type Encoding = (EvexMnemonic, u16, VectorType, VectorType);

struct Conversion {
    encoding: Encoding,
    family: Family,
    info: IntrinsicInfo,
}

macro_rules! conversion {
    ($family:ident, $opcode:ident, $name:expr, $input:ident, $output:ident $(, $control:ident)?) => {{
        const INPUT: VectorType = VectorType::$input;
        const OUTPUT: VectorType = VectorType::$output;
        let bytes = INPUT.bytes().max(OUTPUT.bytes());
        Conversion {
            encoding: (EvexMnemonic::$opcode, (bytes * 8) as u16, INPUT, OUTPUT),
            family: Family::$family,
            info: IntrinsicInfo {
                name: $name,
                params: &[Type::Vector(OUTPUT), Type::I8, Type::Vector(INPUT), $(Type::$control,)?],
                returns: &[Type::Vector(OUTPUT)],
                pure: false,
            },
        }
    }};
}

macro_rules! forms {
    (
        dq {
            $(
                ($di128:ident, $do128:ident) => ($di256:ident, $do256:ident) => ($di512:ident, $do512:ident) {
                    $($dqop:ident, $dqstem:literal => ($dq128:ident, $dq256:ident, $dq512:ident $(,)?),)+
                }
            )+
        }
        vl {
            $(
                ($vi128:ident, $vo128:ident) => ($vi256:ident, $vo256:ident) {
                    $($vlop:ident, $vlstem:literal => ($vl128:ident, $vl256:ident) $(; $control:ident)?,)+
                }
            )+
        }
    ) => {
        fn lookup(id: Intrinsic) -> Option<Conversion> {
            Some(match id {
                $($(
                    Intrinsic::$dq128 => conversion!(Dq, $dqop, concat!("x86_avx512dq_", $dqstem, "128"), $di128, $do128),
                    Intrinsic::$dq256 => conversion!(Dq, $dqop, concat!("x86_avx512dq_", $dqstem, "256"), $di256, $do256),
                    Intrinsic::$dq512 => conversion!(Dq, $dqop, concat!("x86_avx512dq_", $dqstem, "512"), $di512, $do512, I32),
                )+)+
                $($(
                    Intrinsic::$vl128 => conversion!(Vl, $vlop, concat!("x86_avx512vl_", $vlstem, "128"), $vi128, $vo128 $(, $control)?),
                    Intrinsic::$vl256 => conversion!(Vl, $vlop, concat!("x86_avx512vl_", $vlstem, "256"), $vi256, $vo256 $(, $control)?),
                )+)+
                _ => return None,
            })
        }
    };
}

pub(super) fn dq(id: Intrinsic) -> Option<Encoding> {
    let conversion = lookup(id)?;
    (conversion.family == Family::Dq).then_some(conversion.encoding)
}

pub(super) fn vl(id: Intrinsic) -> Option<Encoding> {
    let conversion = lookup(id)?;
    (conversion.family == Family::Vl).then_some(conversion.encoding)
}

pub(super) fn info(id: Intrinsic) -> IntrinsicInfo {
    lookup(id).expect("packed conversion intrinsic").info
}

forms! {
    dq {
        (I64x2, F64x2) => (I64x4, F64x4) => (I64x8, F64x8) {
            Vcvtqq2pd, "vcvtqq2pd" => (
                X86Avx512DqVcvtqq2pd128,
                X86Avx512DqVcvtqq2pd256,
                X86Avx512DqVcvtqq2pd512,
            ),
            Vcvtuqq2pd, "vcvtuqq2pd" => (
                X86Avx512DqVcvtuqq2pd128,
                X86Avx512DqVcvtuqq2pd256,
                X86Avx512DqVcvtuqq2pd512,
            ),
        }
        (I64x2, F32x4) => (I64x4, F32x4) => (I64x8, F32x8) {
            Vcvtqq2ps, "vcvtqq2ps" => (
                X86Avx512DqVcvtqq2ps128,
                X86Avx512DqVcvtqq2ps256,
                X86Avx512DqVcvtqq2ps512,
            ),
            Vcvtuqq2ps, "vcvtuqq2ps" => (
                X86Avx512DqVcvtuqq2ps128,
                X86Avx512DqVcvtuqq2ps256,
                X86Avx512DqVcvtuqq2ps512,
            ),
        }
        (F64x2, I64x2) => (F64x4, I64x4) => (F64x8, I64x8) {
            Vcvtpd2qq, "vcvtpd2qq" => (
                X86Avx512DqVcvtpd2qq128,
                X86Avx512DqVcvtpd2qq256,
                X86Avx512DqVcvtpd2qq512,
            ),
            Vcvtpd2uqq, "vcvtpd2uqq" => (
                X86Avx512DqVcvtpd2uqq128,
                X86Avx512DqVcvtpd2uqq256,
                X86Avx512DqVcvtpd2uqq512,
            ),
            Vcvttpd2qq, "vcvttpd2qq" => (
                X86Avx512DqVcvttpd2qq128,
                X86Avx512DqVcvttpd2qq256,
                X86Avx512DqVcvttpd2qq512,
            ),
            Vcvttpd2uqq, "vcvttpd2uqq" => (
                X86Avx512DqVcvttpd2uqq128,
                X86Avx512DqVcvttpd2uqq256,
                X86Avx512DqVcvttpd2uqq512,
            ),
        }
        (F32x4, I64x2) => (F32x4, I64x4) => (F32x8, I64x8) {
            Vcvtps2qq, "vcvtps2qq" => (
                X86Avx512DqVcvtps2qq128,
                X86Avx512DqVcvtps2qq256,
                X86Avx512DqVcvtps2qq512,
            ),
            Vcvtps2uqq, "vcvtps2uqq" => (
                X86Avx512DqVcvtps2uqq128,
                X86Avx512DqVcvtps2uqq256,
                X86Avx512DqVcvtps2uqq512,
            ),
            Vcvttps2qq, "vcvttps2qq" => (
                X86Avx512DqVcvttps2qq128,
                X86Avx512DqVcvttps2qq256,
                X86Avx512DqVcvttps2qq512,
            ),
            Vcvttps2uqq, "vcvttps2uqq" => (
                X86Avx512DqVcvttps2uqq128,
                X86Avx512DqVcvttps2uqq256,
                X86Avx512DqVcvttps2uqq512,
            ),
        }
    }
    vl {
        (I32x4, F32x4) => (I32x8, F32x8) {
            Vcvtdq2ps, "vcvtdq2ps" => (X86Avx512VlVcvtdq2ps128, X86Avx512VlVcvtdq2ps256),
            Vcvtudq2ps, "vcvtudq2ps" => (X86Avx512VlVcvtudq2ps128, X86Avx512VlVcvtudq2ps256),
        }
        (I32x4, F64x2) => (I32x4, F64x4) {
            Vcvtdq2pd, "vcvtdq2pd" => (X86Avx512VlVcvtdq2pd128, X86Avx512VlVcvtdq2pd256),
            Vcvtudq2pd, "vcvtudq2pd" => (X86Avx512VlVcvtudq2pd128, X86Avx512VlVcvtudq2pd256),
        }
        (F32x4, I32x4) => (F32x8, I32x8) {
            Vcvtps2dq, "vcvtps2dq" => (X86Avx512VlVcvtps2dq128, X86Avx512VlVcvtps2dq256),
            Vcvtps2udq, "vcvtps2udq" => (X86Avx512VlVcvtps2udq128, X86Avx512VlVcvtps2udq256),
            Vcvttps2dq, "vcvttps2dq" => (X86Avx512VlVcvttps2dq128, X86Avx512VlVcvttps2dq256),
            Vcvttps2udq, "vcvttps2udq" => (X86Avx512VlVcvttps2udq128, X86Avx512VlVcvttps2udq256),
        }
        (F64x2, I32x4) => (F64x4, I32x4) {
            Vcvtpd2dq, "vcvtpd2dq" => (X86Avx512VlVcvtpd2dq128, X86Avx512VlVcvtpd2dq256),
            Vcvtpd2udq, "vcvtpd2udq" => (X86Avx512VlVcvtpd2udq128, X86Avx512VlVcvtpd2udq256),
            Vcvttpd2dq, "vcvttpd2dq" => (X86Avx512VlVcvttpd2dq128, X86Avx512VlVcvttpd2dq256),
            Vcvttpd2udq, "vcvttpd2udq" => (X86Avx512VlVcvttpd2udq128, X86Avx512VlVcvttpd2udq256),
        }
        (F32x4, F64x2) => (F32x4, F64x4) {
            Vcvtps2pd, "vcvtps2pd" => (X86Avx512VlVcvtps2pd128, X86Avx512VlVcvtps2pd256),
        }
        (F64x2, F32x4) => (F64x4, F32x4) {
            Vcvtpd2ps, "vcvtpd2ps" => (X86Avx512VlVcvtpd2ps128, X86Avx512VlVcvtpd2ps256),
        }
        (I16x8, F32x4) => (I16x8, F32x8) {
            Vcvtph2ps, "vcvtph2ps" => (X86Avx512VlVcvtph2ps128, X86Avx512VlVcvtph2ps256),
        }
        (F32x4, I16x8) => (F32x8, I16x8) {
            Vcvtps2ph, "vcvtps2ph" => (X86Avx512VlVcvtps2ph128, X86Avx512VlVcvtps2ph256); I32,
        }
    }
}
