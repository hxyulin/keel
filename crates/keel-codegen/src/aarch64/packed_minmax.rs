//! Closed adjacent I32x4 integer compare/select covers, across selection tiers.
use super::*;
use crate::fold::{exact_int_splat, fresh_result};
use crate::kinds::FunctionFacts;
use keel_ir::{VectorBinaryOp, VectorType};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Smin,
    Smax,
    Umin,
    Umax,
}
impl Kind {
    pub(super) fn encoding(self) -> (Opcode, &'static str) {
        match self {
            Self::Smin => (Opcode::SMIN_asimdsame_only, "smin"),
            Self::Smax => (Opcode::SMAX_asimdsame_only, "smax"),
            Self::Umin => (Opcode::UMIN_asimdsame_only, "umin"),
            Self::Umax => (Opcode::UMAX_asimdsame_only, "umax"),
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub(super) struct MinMax {
    pub kind: Kind,
    pub args: [Value; 2],
}
const TY: Type = Type::Vector(VectorType::I32x4);

pub(super) fn select(
    facts: &FunctionFacts<'_>,
    plan: &mut crate::select::Selection,
) -> HashMap<Inst, MinMax> {
    let mut selected = HashMap::default();
    let f = facts.func;
    if facts.kinds.inline_asm || !facts.kinds.vector_icmp {
        return selected;
    }
    let uses = facts.raw_uses();
    for block in f.blocks() {
        for pair in f.block_insts(block).windows(2) {
            let (cmp, root) = (pair[0], pair[1]);
            let InstData::VectorIcmp { cond, args } = *f.inst_data(cmp) else {
                continue;
            };
            if pair.iter().any(|&i| !plan.is_free_with_raw_operands(f, i))
                || f.inst_loc(cmp) != f.inst_loc(root)
            {
                continue;
            }
            let (Some(mask), Some(_)) = (fresh_result(f, cmp, TY), fresh_result(f, root, TY))
            else {
                continue;
            };
            let [a, b] = args.map(|v| f.resolve(v));
            if [a, b].iter().any(|&v| f.value_type(v) != TY) {
                continue;
            }
            let kind = match *f.inst_data(root) {
                InstData::VectorSelect { args } => {
                    let (signed, less) = match cond {
                        IntCC::Slt | IntCC::Sle => (true, true),
                        IntCC::Sgt | IntCC::Sge => (true, false),
                        IntCC::Ult | IntCC::Ule => (false, true),
                        IntCC::Ugt | IntCC::Uge => (false, false),
                        _ => continue,
                    };
                    let [m, yes, no] = args.map(|v| f.resolve(v));
                    if m != mask {
                        continue;
                    }
                    let minimum = if [yes, no] == [a, b] {
                        less
                    } else if [yes, no] == [b, a] {
                        !less
                    } else {
                        continue;
                    };
                    // At equality either arm has identical bits, including <= and >=.
                    match (signed, minimum) {
                        (true, true) => Kind::Smin,
                        (true, false) => Kind::Smax,
                        (false, true) => Kind::Umin,
                        (false, false) => Kind::Umax,
                    }
                }
                InstData::VectorBinary {
                    op: VectorBinaryOp::And,
                    args,
                } => {
                    // Strict X > 0 / X < 0 only. Every lane is preserved,
                    // regardless of whether a later widening reads just the low half.
                    let kind = match cond {
                        IntCC::Sgt => Kind::Smax,
                        IntCC::Slt => Kind::Smin,
                        _ => continue,
                    };
                    if exact_int_splat(f, b, VectorType::I32x4) != Some(0) {
                        continue;
                    }
                    let args = args.map(|v| f.resolve(v));
                    if args != [mask, a] && args != [a, mask] {
                        continue;
                    }
                    kind
                }
                _ => continue,
            };
            if uses[mask.index()] != 1 {
                continue;
            }
            plan.claim(crate::cover::Cover::Aarch64PackedMinmax, root);
            plan.cover(cmp);
            // Preserve occurrences even when A and B resolve to the same leaf.
            plan.set_operands(root, vec![a, b]);
            selected.insert(root, MinMax { kind, args: [a, b] });
        }
    }
    selected
}

#[cfg(test)]
#[path = "../../tests/arm_minmax/matcher.rs"]
mod tests;
