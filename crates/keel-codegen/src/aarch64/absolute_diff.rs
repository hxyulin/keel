//! Exact signed low-i32 absolute differences accumulated modulo 2^64.
use super::*;
use crate::absolute::{self, Kind};
use crate::fold::{exact_int_splat, fresh_result};
use crate::kinds::FunctionFacts;
use keel_ir::{VectorBinaryOp as V, VectorType};

#[derive(Clone, Copy, Debug)]
pub(super) struct ExactSabal {
    pub accumulator: Value,
    pub left: Value,
    pub right: Value,
}

const WIDE: Type = Type::Vector(VectorType::I64x2);
const NARROW: Type = Type::Vector(VectorType::I32x4);

fn widen(f: &Function, i: Inst) -> Option<Value> {
    match *f.inst_data(i) {
        InstData::Convert {
            op: ConvertOp::SwidenLow,
            ty: WIDE,
            arg,
        } => {
            let arg = f.resolve(arg);
            (f.value_type(arg) == NARROW).then_some(arg)
        }
        _ => None,
    }
}

pub(super) fn select(
    facts: &FunctionFacts<'_>,
    plan: &mut crate::select::Selection,
) -> HashMap<Inst, ExactSabal> {
    let mut selected = HashMap::default();
    let f = facts.func;
    if facts.kinds.inline_asm || !facts.kinds.signed_widen_low_i64x2 {
        return selected;
    }
    let uses = facts.raw_uses();
    for b in f.blocks() {
        for chain in f.block_insts(b).windows(7) {
            if !matches!(
                f.inst_data(chain[0]),
                InstData::Convert {
                    op: ConvertOp::SwidenLow,
                    ..
                }
            ) {
                continue;
            }
            let line = |i| f.inst_loc(i).map(|l| (l.file, l.line));
            let first = line(chain[0]);
            if chain
                .iter()
                .any(|&i| line(i) != first || !plan.is_free_with_raw_operands(f, i))
            {
                continue;
            }
            let [cw, pw, sub, cmp, neg, mag, root] = <[Inst; 7]>::try_from(chain).unwrap();
            let [
                Some(c),
                Some(p),
                Some(d),
                Some(m),
                Some(n),
                Some(a),
                Some(_),
            ] = [cw, pw, sub, cmp, neg, mag, root].map(|i| fresh_result(f, i, WIDE))
            else {
                continue;
            };
            let (Some(left), Some(right)) = (widen(f, cw), widen(f, pw)) else {
                continue;
            };
            let InstData::VectorBinary { op: V::Isub, args } = *f.inst_data(sub) else {
                continue;
            };
            if args.map(|v| f.resolve(v)) != [c, p] {
                continue;
            }
            if absolute::input(f, [cmp, neg, mag], Kind::Packed, |zero| {
                exact_int_splat(f, zero, VectorType::I64x2) == Some(0)
            }) != Some(d)
            {
                continue;
            }
            let InstData::VectorBinary { op: V::Iadd, args } = *f.inst_data(root) else {
                continue;
            };
            let args = args.map(|v| f.resolve(v));
            let accumulator = match args {
                [x, y] if y == a && x != a => x,
                [x, y] if x == a && y != a => y,
                _ => continue,
            };
            // The matched operands prove each required occurrence is present.
            // Equal raw totals rule out any additional uses, including aliases.
            if f.value_type(accumulator) != WIDE
                || [c, p, d, m, n, a]
                    .into_iter()
                    .map(|v| uses[v.index()])
                    .ne([1, 1, 3, 1, 1, 1])
            {
                continue;
            }
            for &i in &chain[..6] {
                plan.cover(i);
            }
            plan.claim(crate::cover::Cover::Aarch64AbsDiff, root);
            plan.set_operands(root, vec![accumulator, left, right]);
            selected.insert(
                root,
                ExactSabal {
                    accumulator,
                    left,
                    right,
                },
            );
        }
    }
    selected
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        regalloc::{Constraint, OperandKind, ValuePart},
        select::Selection,
    };
    const SOURCE: &str = "func @test(i64x2,i32x4,i32x4) -> i64x2 {
block0(v0:i64x2,v1:i32x4,v2:i32x4):
 v3 = iconst.i64 0
 v4 = vsplat.i64x2 v3
 v5 = swiden_low.i64x2 v1
 v6 = swiden_low.i64x2 v2
 v7 = visub v5,v6
 v8 = vicmp.slt v7,v4
 v9 = vineg v7
 v10 = vselect v8,v9,v7
 v11 = viadd v0,v10
 return v11
}";
    fn function(source: &str) -> Function {
        let m = keel_ir::parse(source).unwrap();
        keel_ir::verify_module(&m).unwrap();
        m.functions.into_iter().next().unwrap()
    }
    fn chain(f: &Function) -> Vec<Inst> {
        f.block_insts(f.entry_block().unwrap())[2..9].to_vec()
    }
    fn select(f: &Function, plan: &mut Selection) -> HashMap<Inst, ExactSabal> {
        super::select(&FunctionFacts::new(f), plan)
    }
    fn reject(f: &Function) {
        let mut s = Selection::default();
        assert!(select(f, &mut s).is_empty());
        assert!(f.layout_insts().all(|(_, i)| !s.covered(i)));
    }
    #[test]
    fn exact_root_operands_multiplicity_and_covered_operands() {
        for same in [false, true] {
            let f = function(&if same {
                SOURCE.replace("swiden_low.i64x2 v2", "swiden_low.i64x2 v1")
            } else {
                SOURCE.to_owned()
            });
            let mut s = Selection::default();
            let found = select(&f, &mut s);
            assert_eq!(found.len(), 1);
            let (&root, cover) = found.iter().next().unwrap();
            assert_eq!(
                s.operands(&f, root),
                vec![cover.accumulator, cover.left, cover.right]
            );
            assert_eq!(
                s.operands(&f, root),
                vec![
                    Value::new(0),
                    Value::new(1),
                    Value::new(if same { 1 } else { 2 })
                ]
            );
            for &i in &chain(&f)[..6] {
                assert!(s.covered(i));
                assert!(s.operands(&f, i).is_empty());
            }
            assert!(!s.covered(root));
        }
    }
    #[test]
    fn every_producer_root_splat_and_literal_requires_fresh_canonical_result() {
        let f = function(SOURCE);
        for i in chain(&f)
            .into_iter()
            .chain([f.block_insts(f.entry_block().unwrap())[1]])
        {
            let mut aliased = f.clone();
            aliased.replace_all_uses(f.first_result(i), Value::new(0));
            reject(&aliased);
        }
        // A zero operand through a scalar parameter is not a literal proof.
        let mut f = function(
            &SOURCE
                .replace("i32x4) ->", "i32x4,i64) ->")
                .replace("v2:i32x4):", "v2:i32x4,v12:i64):"),
        );
        let literal = f.first_result(f.block_insts(f.entry_block().unwrap())[0]);
        let param = *f.block_params(f.entry_block().unwrap()).last().unwrap();
        f.replace_all_uses(literal, param);
        reject(&f);
    }
    #[test]
    fn resolved_operand_aliases_are_accepted_but_external_alias_uses_reject() {
        for v in 5..=11 {
            let src = SOURCE.replace(" v5 =", " v12 = viadd v0,v0\n v5 =");
            let mut f = function(&src);
            let insts = f.block_insts(f.entry_block().unwrap());
            let target = f.first_result(insts[v - 2]);
            let alias = f.first_result(insts[2]);
            // Replace only operand occurrences with the alias placeholder.
            let insts: Vec<_> = f.layout_insts().map(|(_, i)| i).collect();
            for i in insts {
                f.inst_data_mut(i).for_each_operand_mut(|arg| {
                    if *arg == target {
                        *arg = alias
                    }
                });
            }
            f.replace_all_uses(alias, target);
            keel_ir::verify(&f).unwrap();
            assert_eq!(
                select(&f, &mut Selection::default()).len(),
                1,
                "operand alias v{v}"
            );
        }
        for v in 5..=10 {
            let src=SOURCE.replace("return v11", "v12 = viadd v0,v0\n jump block1(v11,v12,v12)\nblock1(v13:i64x2,v14:i64x2,v15:i64x2):\n return v13");
            let mut f = function(&src);
            f.replace_all_uses(Value::new(12), Value::new(v));
            reject(&f);
        }
    }
    #[test]
    fn every_constraint_debug_boundary_or_prior_claim_rejects_atomically() {
        let f = function(SOURCE);
        for i in chain(&f) {
            for kind in [OperandKind::Use, OperandKind::Def] {
                let mut s = Selection::default();
                s.set_constraint(i, ValuePart::low(Value::new(0)), kind, Constraint::Any);
                assert!(select(&f, &mut s).is_empty());
                assert!(chain(&f).iter().all(|&at| !s.covered(at)));
            }
            let mut debug = f.clone();
            debug.set_inst_loc(
                i,
                Some(keel_ir::SourceLoc {
                    file: keel_ir::SourceFile::new(0),
                    line: 2,
                    col: 1,
                    scope: None,
                }),
            );
            reject(&debug);
            let mut s = Selection::default();
            s.set_operands(i, vec![]);
            assert!(select(&f, &mut s).is_empty());
            let mut s = Selection::default();
            s.cover(i);
            assert!(select(&f, &mut s).is_empty());
        }
        let mut debug = f.clone();
        for i in chain(&f) {
            debug.set_inst_loc(
                i,
                Some(keel_ir::SourceLoc {
                    file: keel_ir::SourceFile::new(0),
                    line: 2,
                    col: 1,
                    scope: None,
                }),
            );
        }
        assert_eq!(select(&debug, &mut Selection::default()).len(), 1);
        let i = chain(&f)[6];
        debug.set_inst_loc(
            i,
            Some(keel_ir::SourceLoc {
                file: keel_ir::SourceFile::new(0),
                line: 3,
                col: 1,
                scope: None,
            }),
        );
        reject(&debug);
    }
}
