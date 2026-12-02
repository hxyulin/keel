//! Scalar EVEX forms keep their XMM passthrough, even for scalar operands.
use super::{Intrinsic, IntrinsicInfo, Type, VectorType};
use keel_asm_ir::x86::EvexMnemonic;

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Rounding,
    Sae,
    Compare,
    Mantissa,
    Immediate,
    Fixup,
    Approximation,
}

impl Kind {
    /// Immediate operand and its inclusive maximum, followed by the control operand.
    pub(super) fn controls(self) -> (Option<(usize, i64)>, Option<usize>) {
        match self {
            Self::Rounding | Self::Sae => (None, Some(4)),
            Self::Compare => (Some((3, 31)), Some(4)),
            Self::Mantissa => (Some((4, 15)), Some(5)),
            Self::Immediate | Self::Fixup => (Some((4, 255)), Some(5)),
            Self::Approximation => (None, None),
        }
    }

    pub(super) fn embedded_rounding(self) -> bool {
        matches!(self, Self::Rounding)
    }

    pub(super) fn valid_control(self, index: usize, value: i64) -> bool {
        let (immediate, control) = self.controls();
        if let Some((operand, max)) = immediate
            && index == operand
        {
            return (0..=max).contains(&value);
        }
        control == Some(index)
            && (value == 4
                || if self.embedded_rounding() {
                    (8..=11).contains(&value)
                } else {
                    value == 8
                })
    }
}

pub(super) struct Form {
    pub kind: Kind,
    pub opcode: EvexMnemonic,
    pub info: IntrinsicInfo,
}

pub(super) fn form(id: Intrinsic) -> Option<Form> {
    macro_rules! descriptor {
        ($kind:ident, $name:expr, $vector:ident, $opcode:ident) => {{
            const V: Type = Type::Vector(VectorType::$vector);
            const I: Type = Type::Vector(VectorType::$vector.mask());
            const M: Type = Type::I8;
            const IMM: Type = Type::I32;
            use Kind::*;
            Form {
                kind: $kind,
                opcode: EvexMnemonic::$opcode,
                info: IntrinsicInfo {
                    name: $name,
                    params: match $kind {
                        Rounding | Sae => &[V, M, V, V, IMM],
                        Compare => &[V, V, M, IMM, IMM],
                        Mantissa | Immediate => &[V, M, V, V, IMM, IMM],
                        Fixup => &[V, M, V, I, IMM, IMM],
                        Approximation => &[V, M, V, V],
                    },
                    returns: if matches!($kind, Compare) { &[M] } else { &[V] },
                    pure: false,
                },
            }
        }};
    }

    macro_rules! forms {
        ($($kind:ident, $stem:literal => [$ss:ident: $ss_op:ident, $sd:ident: $sd_op:ident];)+) => {
            Some(match id {
                $(
                    Intrinsic::$ss => descriptor!($kind, concat!("x86_avx512_", $stem, "ss"), F32x4, $ss_op),
                    Intrinsic::$sd => descriptor!($kind, concat!("x86_avx512_", $stem, "sd"), F64x2, $sd_op),
                )+
                _ => return None,
            })
        };
    }

    forms!(
        Rounding, "add" => [X86Avx512Addss: Vaddss, X86Avx512Addsd: Vaddsd];
        Rounding, "sub" => [X86Avx512Subss: Vsubss, X86Avx512Subsd: Vsubsd];
        Rounding, "mul" => [X86Avx512Mulss: Vmulss, X86Avx512Mulsd: Vmulsd];
        Rounding, "div" => [X86Avx512Divss: Vdivss, X86Avx512Divsd: Vdivsd];
        Rounding, "sqrt" => [X86Avx512Sqrtss: Vsqrtss, X86Avx512Sqrtsd: Vsqrtsd];
        Sae, "min" => [X86Avx512Minss: Vminss, X86Avx512Minsd: Vminsd];
        Sae, "max" => [X86Avx512Maxss: Vmaxss, X86Avx512Maxsd: Vmaxsd];
        Compare, "cmp" => [X86Avx512Cmpss: Vcmpss, X86Avx512Cmpsd: Vcmpsd];
        Sae, "getexp" => [X86Avx512Getexpss: Vgetexpss, X86Avx512Getexpsd: Vgetexpsd];
        Mantissa, "getmant" => [X86Avx512Getmantss: Vgetmantss, X86Avx512Getmantsd: Vgetmantsd];
        Rounding, "scalef" => [X86Avx512Scalefss: Vscalefss, X86Avx512Scalefsd: Vscalefsd];
        Approximation, "rcp14" => [X86Avx512Rcp14ss: Vrcp14ss, X86Avx512Rcp14sd: Vrcp14sd];
        Approximation, "rsqrt14" => [X86Avx512Rsqrt14ss: Vrsqrt14ss, X86Avx512Rsqrt14sd: Vrsqrt14sd];
        Immediate, "roundscale" => [X86Avx512Roundscaless: Vrndscaless, X86Avx512Roundscalesd: Vrndscalesd];
        Fixup, "fixupimm" => [X86Avx512Fixupimmss: Vfixupimmss, X86Avx512Fixupimmsd: Vfixupimmsd];
    )
}
