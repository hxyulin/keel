//! Stable Keel v3 identities and matching API. Encoding forms are generated
//! from the shared pinned ISA catalogue by tools/x86-isa/generate.py.
use super::{ExtensionOpcode, Features, Opcode, Operand, RegisterClass};
include!("isa/v3_opcodes.rs");
impl V3Opcode {
    pub fn required_features(self) -> Features {
        super::isa::opcode_features(Opcode::V3(self))
    }
    pub fn with_rex_w(self) -> Option<Self> {
        Some(match self {
            Self::Vpcmpestri => Self::Vpcmpestri64,
            Self::Vpcmpestrm => Self::Vpcmpestrm64,
            Self::Vpcmpistri => Self::Vpcmpistri64,
            _ => return None,
        })
    }
}
pub fn requirement(isa: &str) -> Features {
    super::isa::feature_policy(isa)
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum V3Operand {
    X,
    Y,
    D,
    Q,
    M(u16),
    I,
}
impl V3Operand {
    pub fn matches(self, o: &Operand) -> bool {
        use V3Operand::*;
        match (self, o) {
            (X, Operand::Register(r)) => r.class == RegisterClass::Xmm,
            (Y, Operand::Register(r)) => r.class == RegisterClass::Ymm,
            (D, Operand::Register(r)) => r.class == RegisterClass::Gpr && r.width == 32,
            (Q, Operand::Register(r)) => r.class == RegisterClass::Gpr && r.width == 64,
            (M(w), Operand::Memory(m)) => m.width == 0 || m.width == w,
            (I, Operand::Immediate(_)) => true,
            _ => false,
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub struct V3Form {
    pub opcode: Opcode,
    pub isa: &'static str,
    pub map: u8,
    pub pp: u8,
    pub byte: u8,
    pub l: bool,
    pub w: bool,
    pub operands: &'static [V3Operand],
    pub field: i8,
    pub digit: u8,
    pub source: i8,
    pub rm: i8,
    pub imm: i8,
    pub imm_reg: bool,
    pub vsib: u16,
}
impl V3Form {
    #[inline]
    pub fn matches(&self, i: &super::Instruction) -> bool {
        self.opcode == i.opcode && self.matches_slice(&i.operands, false)
    }

    fn matches_slice(&self, operands: &[Operand], repeat_first: bool) -> bool {
        let expected_len = operands.len() + usize::from(repeat_first);
        if self.operands.len() != expected_len {
            return false;
        }
        let matched = if repeat_first {
            let Some(first) = operands.first() else {
                return false;
            };
            self.operands
                .iter()
                .zip(std::iter::once(first).chain(operands))
                .all(|(s, o)| s.matches(o))
        } else {
            self.operands
                .iter()
                .zip(operands)
                .all(|(s, o)| s.matches(o))
        };
        matched
            && (self.vsib == 0
                || operands.iter().any(|o| matches!(o, Operand::Memory(m) if m.index.is_some_and(|r|r.width==self.vsib && matches!(r.class,RegisterClass::Xmm | RegisterClass::Ymm)))))
    }
}
fn form_with_repeat(
    opcode: Opcode,
    operands: &[Operand],
    repeat_first: bool,
) -> Option<&'static V3Form> {
    super::isa::v3_forms(opcode)
        .iter()
        .filter(|f| f.matches_slice(operands, repeat_first))
        .min_by_key(|f| (u8::from(f.w), f.map))
}
pub(super) fn form(opcode: Opcode, operands: &[Operand]) -> Option<&'static V3Form> {
    form_with_repeat(opcode, operands, false)
}
/// The AVX form of a legacy SSE instruction, and whether it names the
/// destination again as its first source.
pub fn vex_form(opcode: Opcode, operands: &[Operand]) -> Option<(Opcode, bool)> {
    let vex = super::isa::vex_alias(opcode)?;
    let class = |o: &Operand, class| matches!(o, Operand::Register(r) if r.class == class);
    if !operands.iter().any(|o| class(o, RegisterClass::Xmm))
        || operands.iter().any(|o| class(o, RegisterClass::Mmx))
    {
        return None;
    }
    let repeat = match vex {
        Opcode::Evex(_) => return None,
        Opcode::V3(_) if form(vex, operands).is_some() => false,
        Opcode::V3(_) => {
            form_with_repeat(vex, operands, true)?;
            true
        }
        Opcode::Vmovaps
        | Opcode::Vmovups
        | Opcode::Vmovapd
        | Opcode::Vmovupd
        | Opcode::Vucomiss
        | Opcode::Vucomisd
        | Opcode::Extension(ExtensionOpcode::Vaesimc | ExtensionOpcode::Vaeskeygenassist) => false,
        // A register move merges into the first source; a load or store does not.
        Opcode::Vmovss | Opcode::Vmovsd => operands.iter().all(|o| class(o, RegisterClass::Xmm)),
        _ => true,
    };
    Some((vex, repeat))
}
pub use super::isa::V3_FORMS;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::x86::{FixedOpcode, V2Opcode, X87Opcode, isa};

    #[test]
    fn v3_opcode_index_and_vsib_match_table() {
        let mut seen = std::collections::HashSet::new();
        for form in V3_FORMS {
            if seen.insert(form.opcode) {
                let indexed = isa::v3_forms(form.opcode);
                let expected: Vec<_> = V3_FORMS
                    .iter()
                    .filter(|f| f.opcode == form.opcode)
                    .collect();
                assert_eq!(indexed.len(), expected.len(), "{:?}", form.opcode);
                for (a, b) in indexed.iter().zip(expected) {
                    assert!(std::ptr::eq(a, b));
                }
                assert_eq!(
                    isa::v3_has_vsib(form.opcode),
                    indexed.iter().any(|f| f.vsib != 0),
                    "{:?}",
                    form.opcode
                );
            }
        }
        assert!(isa::v3_forms(Opcode::Mov).is_empty());
        assert!(!isa::v3_has_vsib(Opcode::Mov));
        assert!(!isa::v3_has_vsib(Opcode::Vaddps));
    }

    #[test]
    fn vex_alias_matches_string_parse_for_all_opcodes() {
        let opcodes = V2Opcode::ALL
            .iter()
            .copied()
            .map(Opcode::V2)
            .chain(V3Opcode::ALL.iter().copied().map(Opcode::V3))
            .chain(ExtensionOpcode::ALL.iter().copied().map(Opcode::Extension))
            .chain(FixedOpcode::ALL.iter().copied().map(Opcode::Fixed))
            .chain(X87Opcode::ALL.iter().copied().map(Opcode::X87))
            .chain((0..16).flat_map(|c| [Opcode::Jcc(c), Opcode::Setcc(c), Opcode::Cmovcc(c)]))
            .chain([
                Opcode::Mov,
                Opcode::Add,
                Opcode::Addss,
                Opcode::Addsd,
                Opcode::Addps,
                Opcode::Addpd,
                Opcode::Movaps,
                Opcode::Movups,
                Opcode::Movapd,
                Opcode::Movupd,
                Opcode::Movss,
                Opcode::Movsd,
                Opcode::Ucomiss,
                Opcode::Ucomisd,
                Opcode::Pclmulqdq,
                Opcode::Comiss,
                Opcode::Comisd,
                Opcode::Pxor,
                Opcode::Movd,
                Opcode::Movq,
                Opcode::Vaddps,
                Opcode::Vmovaps,
            ]);
        for opcode in opcodes {
            let expected = if isa::opcode_features(opcode).avx {
                None
            } else {
                Opcode::parse(&format!("v{opcode}")).filter(|v| !matches!(v, Opcode::Evex(_)))
            };
            assert_eq!(isa::vex_alias(opcode), expected, "{opcode}");
        }
    }
}
