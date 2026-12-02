//! Packed AVX512F floating operations. Narrow forms use AVX512VL and have
//! no separate rounding/SAE operand.
use super::{Intrinsic, IntrinsicInfo, Type, VectorType};
use keel_asm_ir::x86::EvexMnemonic;

enum Kind {
    Getexp,
    Immediate,
    Scale,
    Approximate,
    Fixup,
}

pub(super) struct Form {
    info: IntrinsicInfo,
    pub opcode: EvexMnemonic,
    pub vector: VectorType,
    pub immediate: Option<usize>,
    pub control: Option<usize>,
}

impl Form {
    pub(super) fn info(&self) -> IntrinsicInfo {
        IntrinsicInfo { ..self.info }
    }
}

macro_rules! form {
    ($name:expr, $opcode:ident, $kind:ident, $float:ident, $integer:ident, $mask:ident, $wide:literal) => {
        const {
            use Kind::*;
            const V: Type = Type::Vector(VectorType::$float);
            const I: Type = Type::Vector(VectorType::$integer);
            const M: Type = Type::$mask;
            const C: Type = Type::I32;
            let (params, immediate, control): (&'static [Type], _, _) = match (Kind::$kind, $wide) {
                (Approximate, _) | (Getexp, false) => (&[V, M, V], None, None),
                (Getexp, true) => (&[V, M, V, C], None, Some(3)),
                (Immediate, false) => (&[V, M, V, C], Some(3), None),
                (Immediate, true) => (&[V, M, V, C, C], Some(3), Some(4)),
                (Scale, false) => (&[V, M, V, V], None, None),
                (Scale, true) => (&[V, M, V, V, C], None, Some(4)),
                // The narrow form takes its inactive merge and first arithmetic
                // input separately. The full-width form shares those operands.
                (Fixup, false) => (&[V, M, V, V, I, C], Some(5), None),
                (Fixup, true) => (&[V, M, V, I, C, C], Some(4), Some(5)),
            };
            &Form {
                info: IntrinsicInfo {
                    name: $name,
                    params,
                    returns: &[V],
                    pure: false,
                },
                opcode: EvexMnemonic::$opcode,
                vector: VectorType::$float,
                immediate,
                control,
            }
        }
    };
}

pub(super) fn packed(id: Intrinsic) -> Option<&'static Form> {
    macro_rules! packed_forms {
        ($(
            ($f128:ident, $i128:ident) => ($f256:ident, $i256:ident) =>
            ($f512:ident, $i512:ident, $m512:ident) {
                $($kind:ident, $opcode:ident, $stem:literal => [$id128:ident, $id256:ident, $id512:ident];)+
            }
        )+) => {
            Some(match id {
                $($(
                    Intrinsic::$id128 => form!(concat!("x86_avx512vl_", $stem, "128"), $opcode, $kind, $f128, $i128, I8, false),
                    Intrinsic::$id256 => form!(concat!("x86_avx512vl_", $stem, "256"), $opcode, $kind, $f256, $i256, I8, false),
                    Intrinsic::$id512 => form!(concat!("x86_avx512_", $stem), $opcode, $kind, $f512, $i512, $m512, true),
                )+)+
                _ => return None,
            })
        };
    }
    packed_forms! {
        (F32x4, I32x4) => (F32x8, I32x8) => (F32x16, I32x16, I16) {
            Getexp, Vgetexpps, "getexpps" =>
                [X86Avx512VlGetexpps128, X86Avx512VlGetexpps256, X86Avx512Getexpps];
            Immediate, Vgetmantps, "getmantps" =>
                [X86Avx512VlGetmantps128, X86Avx512VlGetmantps256, X86Avx512Getmantps];
            Scale, Vscalefps, "scalefps" =>
                [X86Avx512VlScalefps128, X86Avx512VlScalefps256, X86Avx512Scalefps];
            Approximate, Vrcp14ps, "rcp14ps" =>
                [X86Avx512VlRcp14ps128, X86Avx512VlRcp14ps256, X86Avx512Rcp14ps];
            Approximate, Vrsqrt14ps, "rsqrt14ps" =>
                [X86Avx512VlRsqrt14ps128, X86Avx512VlRsqrt14ps256, X86Avx512Rsqrt14ps];
            Immediate, Vrndscaleps, "roundscaleps" =>
                [X86Avx512VlRoundscaleps128, X86Avx512VlRoundscaleps256, X86Avx512Roundscaleps];
            Fixup, Vfixupimmps, "fixupimmps" =>
                [X86Avx512VlFixupimmps128, X86Avx512VlFixupimmps256, X86Avx512Fixupimmps];
        }
        (F64x2, I64x2) => (F64x4, I64x4) => (F64x8, I64x8, I8) {
            Getexp, Vgetexppd, "getexppd" =>
                [X86Avx512VlGetexppd128, X86Avx512VlGetexppd256, X86Avx512Getexppd];
            Immediate, Vgetmantpd, "getmantpd" =>
                [X86Avx512VlGetmantpd128, X86Avx512VlGetmantpd256, X86Avx512Getmantpd];
            Scale, Vscalefpd, "scalefpd" =>
                [X86Avx512VlScalefpd128, X86Avx512VlScalefpd256, X86Avx512Scalefpd];
            Approximate, Vrcp14pd, "rcp14pd" =>
                [X86Avx512VlRcp14pd128, X86Avx512VlRcp14pd256, X86Avx512Rcp14pd];
            Approximate, Vrsqrt14pd, "rsqrt14pd" =>
                [X86Avx512VlRsqrt14pd128, X86Avx512VlRsqrt14pd256, X86Avx512Rsqrt14pd];
            Immediate, Vrndscalepd, "roundscalepd" =>
                [X86Avx512VlRoundscalepd128, X86Avx512VlRoundscalepd256, X86Avx512Roundscalepd];
            Fixup, Vfixupimmpd, "fixupimmpd" =>
                [X86Avx512VlFixupimmpd128, X86Avx512VlFixupimmpd256, X86Avx512Fixupimmpd];
        }
    }
}

impl Intrinsic {
    /// Opcode, shape and immediate index for packed AVX512F plus AVX512VL specials.
    pub fn x86_avx512_vl_special(self) -> Option<(EvexMnemonic, VectorType, Option<usize>)> {
        let form = packed(self)?;
        (form.vector.bytes() < 64).then_some((form.opcode, form.vector, form.immediate))
    }
}
