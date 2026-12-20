//! Consume a single-use shift in the flags of a scalar select.
use super::*;
use crate::cover::Cover;
use crate::select::Selection;

#[derive(Clone, Copy)]
pub(super) enum Test {
    Mask {
        source: Value,
        mask: i64,
    },
    Compare {
        lhs: Value,
        rhs: Value,
        kind: &'static str,
        amount: u32,
        cc: IntCC,
    },
}

pub(super) fn select(f: &Function, selection: &mut Selection, uses: &[u8]) -> HashMap<Inst, Test> {
    let mut tests = HashMap::default();
    if f.attrs.optnone
        || f.debug_loc.is_some()
        || !f.debug_vars.is_empty()
        || f.first_inst_loc().is_some()
    {
        return tests;
    }
    for block in f.blocks() {
        let insts = f.block_insts(block);
        for (end, &root) in insts.iter().enumerate() {
            let InstData::Select {
                args: [cond, yes, _],
            } = *f.inst_data(root)
            else {
                continue;
            };
            if !matches!(f.value_type(yes), Type::I32 | Type::I64) || selection.covered(root) {
                continue;
            }
            // Fuse only into the comparison that is already being emitted at
            // this select. Its other flag readers keep the same predicate.
            let fused = selection.select_compares.get(&root).copied();
            let (shifted, compare) = if let Some(i) = fused {
                let InstData::Icmp {
                    cond: cc,
                    args: [a, b],
                } = *f.inst_data(i)
                else {
                    continue;
                };
                if selection.owner(i).is_some() || iconst(f, a).is_some() {
                    continue;
                }
                (f.resolve(b), Some((f.resolve(a), cc)))
            } else if selection.enabled(Cover::Aarch64MaskTest) && selection.is_free(root) {
                (f.resolve(cond), None)
            } else {
                continue;
            };
            let ty = f.value_type(shifted);
            if !matches!(ty, Type::I32 | Type::I64) || uses[shifted.index()] != 1 {
                continue;
            }
            let ValueDef::Result(shift, 0) = f.value_def(shifted) else {
                continue;
            };
            let InstData::Binary {
                op,
                args: [source, count],
            } = *f.inst_data(shift)
            else {
                continue;
            };
            let kind = match op {
                BinaryOp::Sshr => "asr",
                BinaryOp::Ushr => "lsr",
                BinaryOp::Shl => "lsl",
                _ => continue,
            };
            let Some(n) = iconst(f, count) else { continue };
            let bits = if ty == Type::I32 { 32 } else { 64 };
            let amount = n as u32 & (bits - 1);
            let source = f.resolve(source);
            // A literal or the fused comparison can separate the shift and
            // select. Do not extend a live range across a call or another use.
            let previous =
                insts[..end].iter().rev().copied().find(|&i| {
                    Some(i) != fused && !matches!(f.inst_data(i), InstData::Iconst { .. })
                });
            if amount == 0
                || previous != Some(shift)
                || !selection.is_free(shift)
                || iconst(f, source).is_some()
                || !selection.operands(f, shift).contains(&source)
            {
                continue;
            }
            // The shift count is encoded. Make its input live at the select
            // and preserve any folds already applied to the two arms.
            let mut operands = selection.operands(f, root);
            let Some(slot) = operands.iter_mut().find(|v| **v == shifted) else {
                continue;
            };
            *slot = source;
            let test = if let Some((lhs, cc)) = compare {
                Test::Compare {
                    lhs,
                    rhs: source,
                    kind,
                    amount,
                    cc,
                }
            } else {
                // Both right shifts are nonzero exactly when one of the
                // preserved high bits is set, including the sign bit.
                let mask = if op == BinaryOp::Shl {
                    ((1u64 << (bits - amount)) - 1) as i64
                } else {
                    -1i64 << amount
                };
                selection.claim(Cover::Aarch64MaskTest, root);
                Test::Mask { source, mask }
            };
            selection.cover(shift);
            selection.set_remaining_operands(root, operands);
            tests.insert(root, test);
        }
    }
    tests
}
