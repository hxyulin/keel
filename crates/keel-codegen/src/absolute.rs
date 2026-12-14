//! Adjacent wrapping absolute-value expressions on scalar and packed integers.
use crate::{cover::Cover, kinds::FunctionFacts, select::Selection};
use keel_ir::fxhash::FxHashMap as HashMap;
use keel_ir::{
    EntityRef, Function, Inst, InstData, IntCC, Type, UnaryOp, Value, ValueDef, VectorType,
};

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Scalar,
    Packed,
}

/// Match -x selected when x < 0, with the caller's proof of a literal zero.
pub(crate) fn input(
    func: &Function,
    [compare, negate, select]: [Inst; 3],
    kind: Kind,
    is_zero: impl FnOnce(Value) -> bool,
) -> Option<Value> {
    let (cond, [x, zero]) = match (kind, func.inst_data(compare)) {
        (Kind::Scalar, InstData::Icmp { cond, args })
        | (Kind::Packed, InstData::VectorIcmp { cond, args }) => (*cond, *args),
        _ => return None,
    };
    let (op, arg) = match (kind, func.inst_data(negate)) {
        (Kind::Scalar, InstData::Unary { op, arg })
        | (Kind::Packed, InstData::VectorUnary { op, arg }) => (*op, *arg),
        _ => return None,
    };
    let args = match (kind, func.inst_data(select)) {
        (Kind::Scalar, InstData::Select { args })
        | (Kind::Packed, InstData::VectorSelect { args }) => *args,
        _ => return None,
    };
    let x = func.resolve(x);
    (cond == IntCC::Slt
        && op == UnaryOp::Ineg
        && func.resolve(arg) == x
        && args.map(|v| func.resolve(v))
            == [func.first_result(compare), func.first_result(negate), x]
        && is_zero(zero))
    .then_some(x)
}

pub(super) fn select(
    facts: &FunctionFacts<'_>,
    plan: &mut Selection,
    kind: Kind,
) -> HashMap<Inst, Value> {
    let mut result = HashMap::default();
    let (func, present) = (facts.func, facts.kinds);
    let (candidate, cover) = match kind {
        Kind::Scalar => (present.select, Cover::Aarch64Abs),
        Kind::Packed => (present.vector_select, Cover::PackedAbs),
    };
    if present.inline_asm || !candidate {
        return result;
    }
    let uses: &[u8] = match kind {
        Kind::Scalar => &facts.machine_uses,
        Kind::Packed => facts.raw_uses(),
    };
    let is_zero = |v| match kind {
        Kind::Scalar => crate::fold::iconst(func, v) == Some(0),
        Kind::Packed => zero_splat(func, v),
    };
    for block in func.blocks() {
        for chain in func.block_insts(block).windows(3) {
            let [first, second, select] = <[Inst; 3]>::try_from(chain).unwrap();
            if !matches!(
                (kind, func.inst_data(select)),
                (Kind::Scalar, InstData::Select { .. })
                    | (Kind::Packed, InstData::VectorSelect { .. })
            ) {
                continue;
            }
            let line = |i| func.inst_loc(i).map(|l| (l.file, l.line));
            let first_line = line(first);
            if chain
                .iter()
                .any(|&i| !plan.is_free(i) || line(i) != first_line)
            {
                continue;
            }
            let Some(x) = input(func, [first, second, select], kind, is_zero)
                .or_else(|| input(func, [second, first, select], kind, is_zero))
            else {
                continue;
            };
            if !matches!(
                (kind, func.value_type(x)),
                (Kind::Scalar, Type::I32 | Type::I64)
                    | (Kind::Packed, Type::Vector(VectorType::I64x2))
            ) || uses[func.first_result(first).index()] != 1
                || uses[func.first_result(second).index()] != 1
            {
                continue;
            }
            plan.claim(cover, select);
            plan.cover(first);
            plan.cover(second);
            // The recipe reads `x` from its register, also where the select
            // it replaces would take a constant `x` from the zero register.
            plan.set_exact_operands(select, vec![x]);
            result.insert(select, x);
        }
    }
    result
}

fn zero_splat(func: &Function, value: Value) -> bool {
    let value = func.resolve(value);
    let ValueDef::Result(inst, _) = func.value_def(value) else {
        return false;
    };
    let InstData::VectorSplat {
        ty: Type::Vector(VectorType::I64x2),
        arg,
    } = *func.inst_data(inst)
    else {
        return false;
    };
    crate::fold::iconst(func, arg) == Some(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regalloc::{Constraint, OperandKind, ValuePart};
    fn select_packed(facts: &FunctionFacts<'_>, plan: &mut Selection) -> HashMap<Inst, Value> {
        select(facts, plan, Kind::Packed)
    }
    const SOURCE: &str = "func @abs(i64x2,i64x2) -> i64x2 {\nblock0(v0:i64x2,v6:i64x2):\n v1 = iconst.i64 0\n v2 = vsplat.i64x2 v1\n v3 = vicmp.slt v0,v2\n v4 = vineg v0\n v5 = vselect v3,v4,v0\n return v5\n}\n";
    #[test]
    fn exact_operands_and_rejection_boundaries() {
        let m = keel_ir::parse(SOURCE).unwrap();
        let f = &m.functions[0];
        let mut s = Selection::default();
        let matches = select_packed(&crate::kinds::FunctionFacts::new(f), &mut s);
        assert_eq!(matches.len(), 1);
        let (&root, &x) = matches.iter().next().unwrap();
        assert_eq!(s.operands(f, root), vec![x]);
        for (_, i) in f.layout_insts() {
            if matches!(
                f.inst_data(i),
                InstData::VectorIcmp { .. } | InstData::VectorUnary { .. }
            ) {
                assert!(s.covered(i));
                assert!(s.operands(f, i).is_empty());
            }
        }
        for source in [
            SOURCE.replace("iconst.i64 0", "iconst.i64 1"),
            SOURCE.replace(
                "return v5",
                "v7 = asm \"cset %w0, eq\", \"=r\"() -> i32\n return v5",
            ),
            SOURCE.replace("vselect v3,v4,v0", "vselect v3,v0,v4"),
            SOURCE.replace("vselect v3,v4,v0", "vselect v6,v4,v0"),
            SOURCE.replace("vicmp.slt", "vicmp.ult"),
            SOURCE.replace("vicmp.slt v0,v2", "vicmp.slt v2,v0"),
            SOURCE.replace("vineg v0", "vineg v6"),
            SOURCE.replace("return v5", "v7 = viadd v3,v5\n return v7"),
            SOURCE.replace("return v5", "v7 = viadd v4,v5\n return v7"),
            SOURCE.replace("v4 = vineg v0", "v7 = iconst.i64 7\n v4 = vineg v0"),
            SOURCE.replace("vsplat.i64x2 v1", "bitcast.i64x2 v6"),
            SOURCE
                .replace("i64x2", "i32x4")
                .replace("iconst.i64", "iconst.i32"),
        ] {
            let m = keel_ir::parse(&source).unwrap();
            keel_ir::verify_module(&m).unwrap();
            assert!(
                select_packed(
                    &crate::kinds::FunctionFacts::new(&m.functions[0]),
                    &mut Selection::default()
                )
                .is_empty(),
                "{source}"
            );
        }
    }
    #[test]
    fn constraints_and_debug_barriers_are_preserved() {
        let m = keel_ir::parse(SOURCE).unwrap();
        let f = &m.functions[0];
        let chain: Vec<_> = f
            .layout_insts()
            .map(|(_, i)| i)
            .filter(|&i| {
                matches!(
                    f.inst_data(i),
                    InstData::VectorIcmp { .. }
                        | InstData::VectorUnary { .. }
                        | InstData::VectorSelect { .. }
                )
            })
            .collect();
        for &at in &chain {
            let mut plan = Selection::default();
            plan.set_constraint(
                at,
                ValuePart::low(f.first_result(at)),
                OperandKind::Def,
                Constraint::Register,
            );
            assert!(select_packed(&crate::kinds::FunctionFacts::new(f), &mut plan).is_empty());
            assert!(!chain.iter().any(|&i| plan.covered(i)));
            let mut debug = f.clone();
            debug.set_inst_loc(
                at,
                Some(keel_ir::SourceLoc {
                    file: keel_ir::SourceFile::new(0),
                    line: 2,
                    col: 1,
                    scope: None,
                }),
            );
            assert!(
                select_packed(
                    &crate::kinds::FunctionFacts::new(&debug),
                    &mut Selection::default()
                )
                .is_empty()
            );
        }
    }
}
