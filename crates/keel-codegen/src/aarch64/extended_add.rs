//! Fold an exact extension, a scale and a negation into a pointer addition.
//! Only pure, single-use definitions in one block are consumed. Loads remain
//! at their original positions and the root publishes both allocated leaves.
use super::*;

#[derive(Clone, Copy, Debug)]
pub(super) struct ExtendedAdd {
    pub base: Value,
    pub index: Value,
    /// `sxtw`, `uxtw`, or `lsl` for a 64-bit index.
    pub extend: &'static str,
    pub shift: u8,
    pub subtract: bool,
}

fn producer(f: &Function, v: Value) -> Option<Inst> {
    let v = f.resolve(v);
    let ValueDef::Result(i, 0) = f.value_def(v) else {
        return None;
    };
    (f.inst_results(i) == [v] && !f.is_removed(i)).then_some(i)
}

/// `uses` are [`crate::fold::use_counts`] of `f`, which must have no inline
/// assembly.
pub(super) fn select(
    f: &Function,
    plan: &mut crate::select::Selection,
    uses: &[u8],
    size: bool,
) -> HashMap<Inst, ExtendedAdd> {
    let mut out = HashMap::default();
    for (block, root) in f.layout_insts() {
        let InstData::Binary {
            op: BinaryOp::Ptradd,
            args,
        } = *f.inst_data(root)
        else {
            continue;
        };
        let [base, offset] = args.map(|v| f.resolve(v));
        let Some(&result) = f.inst_results(root).first() else {
            continue;
        };
        if f.resolve(result) != result || producer(f, result) != Some(root) {
            continue;
        }
        // Negation and scale commute modulo 2^64.
        let (mut index, mut shift, mut subtract) = (offset, 0, false);
        let mut nodes = vec![root];
        while nodes.len() < 4
            && let Some(node) = producer(f, index)
            && uses[index.index()] == 1
        {
            match *f.inst_data(node) {
                InstData::Binary {
                    op: BinaryOp::Shl,
                    args,
                } if shift == 0
                    && let Some(k @ 0..=63) = crate::fold::iconst(f, args[1]) =>
                {
                    shift = k as u8;
                    index = f.resolve(args[0]);
                }
                InstData::Unary {
                    op: UnaryOp::Ineg,
                    arg,
                } if !subtract => {
                    subtract = true;
                    index = f.resolve(arg);
                }
                _ => break,
            }
            nodes.push(node);
        }
        let mut extend = "lsl";
        if shift <= 4
            && let Some(node) = producer(f, index)
            && uses[index.index()] == 1
            && let InstData::Convert {
                op: op @ (ConvertOp::Sext | ConvertOp::Uext),
                ty: Type::I64,
                arg,
            } = *f.inst_data(node)
        {
            let arg = f.resolve(arg);
            let ty = f.value_type(arg);
            // LDRB and LDRH clear the upper bits of Wd, even if the result
            // subsequently spills. The non-cover paths keep the ordinary
            // extension for narrower values with potentially dirty high bits.
            let clean_load = size
                && op == ConvertOp::Uext
                && matches!(ty, Type::I8 | Type::I16)
                && producer(f, arg).is_some_and(|load| {
                    plan.is_free(load)
                        && matches!(f.inst_data(load), InstData::Load { ty: loaded, .. } if *loaded == ty)
                });
            if ty == Type::I32 || clean_load {
                extend = if op == ConvertOp::Sext {
                    "sxtw"
                } else {
                    "uxtw"
                };
                index = arg;
                nodes.push(node);
            }
        }
        let &[_, .., first] = &nodes[..] else {
            continue;
        };
        if nodes.iter().any(|&i| {
            let mut raw = Vec::new();
            f.inst_data(i).for_each_operand(|v| raw.push(f.resolve(v)));
            let actual = plan.operands(f, i);
            // Baseline immediate folding may already remove the proven shift
            // literal from allocation; no other operand override is admitted.
            let shift = matches!(
                f.inst_data(i),
                InstData::Binary {
                    op: BinaryOp::Shl,
                    ..
                }
            );
            let operands_ok = actual == raw || (shift && actual == raw[..1]);
            f.inst_block(i) != block
                || f.inst_loc(i) != f.inst_loc(root)
                || !plan.is_free(i)
                || !operands_ok
        }) {
            continue;
        }
        // Do not cross source-level barriers or change an already selected
        // memory address. The intervening operations themselves stay put.
        let insts = f.block_insts(block);
        let Some(start) = insts.iter().position(|&i| i == first) else {
            continue;
        };
        let Some(end) = insts.iter().position(|&i| i == root) else {
            continue;
        };
        if start >= end
            || insts[start..=end].iter().any(|&i| {
                f.inst_loc(i) != f.inst_loc(root)
                    || !matches!(
                        f.inst_data(i),
                        InstData::Convert { .. }
                            | InstData::Iconst { .. }
                            | InstData::Unary { .. }
                            | InstData::Binary { .. }
                    )
            })
        {
            continue;
        }
        plan.claim(crate::cover::Cover::Aarch64ExtendedAdd, root);
        for &node in &nodes[1..] {
            plan.cover(node);
        }
        plan.set_operands(root, vec![base, index]);
        out.insert(
            root,
            ExtendedAdd {
                base,
                index,
                extend,
                shift,
                subtract,
            },
        );
    }
    out
}
