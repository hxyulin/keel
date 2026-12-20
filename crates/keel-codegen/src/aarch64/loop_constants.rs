//! Moves constants that take several instructions out of loops.
//!
//! The optimizer gives each block its own copy of a constant, which assumes
//! that building one is cheap. A `double` takes up to five instructions here.
use std::borrow::Cow;

use keel_ir::{Function, InstData, Type};

/// The constant's type and bits, if building it takes several instructions.
fn long_constant(data: &InstData) -> Option<(Type, u64)> {
    match *data {
        InstData::Fconst { ty, bits } => {
            let value = match ty {
                Type::F32 => f64::from(f32::from_bits(bits as u32)),
                Type::F64 => f64::from_bits(bits),
                _ => return None,
            };
            if bits == 0 || super::fmov_imm8(value).is_some() {
                return None;
            }
            // A non-immediate float needs a move and a register transfer.
            Some((ty, bits))
        }
        InstData::Iconst {
            ty: ty @ (Type::I32 | Type::I64),
            imm,
        } => {
            let plan = super::constant_plan::Plan::new(imm as u64, ty == Type::I64);
            plan.patches().next().map(|_| (ty, imm as u64))
        }
        _ => None,
    }
}

pub(super) fn hoist(
    func: Cow<'_, Function>,
    enabled: bool,
    goal: crate::CodegenGoal,
) -> Cow<'_, Function> {
    // Long masks can take four instructions each. Limit the extra live
    // ranges to eight even when every mask has a distinct value.
    crate::loop_constants::hoist(
        func,
        enabled,
        usize::MAX,
        if goal == crate::CodegenGoal::Speed {
            8
        } else {
            0
        },
        long_constant,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CodegenGoal::{Size, Speed};
    use crate::loop_constants::LIMIT;
    use keel_ir::{Block, EntityRef};

    const LOOP: &str = "decl @sink(f64)
func @f(ptr, i64) -> f64 {
block0(v0: ptr, v1: i64):
 v2 = fconst.f64 0x3ffd47ae3f2dd4d4
 v3 = fconst.f64 0x3ff0000000000000
 jump block1(v1, v3)
block1(v4: i64, v5: f64):
 v6 = fconst.f64 0x3ffd47ae3f2dd4d4
 v7 = fmul v5, v6
 v8 = iconst.i64 305419896
 v9 = icmp.ult v4, v8
 brif v9, block2, block3
block2:
 v10 = fconst.f64 0x400921f9f01b866e
 v11 = fadd v7, v10
 CALL
 jump block3
block3:
 v12 = iconst.i64 1
 v13 = isub v4, v12
 v14 = icmp.ne v13, v12
 brif v14, block1(v13, v7), block4
block4:
 return v7
}";

    fn parse(source: &str) -> Function {
        let module = keel_ir::parse(source).unwrap_or_else(|e| panic!("{e:?}"));
        keel_ir::verify_module(&module).unwrap();
        module.functions[0].clone()
    }

    #[test]
    fn constants_of_every_iteration_leave_a_call_free_loop() {
        let func = parse(&LOOP.replace("CALL", ""));
        let output = hoist(Cow::Borrowed(&func), true, Speed);
        let long = |block| {
            let insts = output.block_insts(Block::new(block)).iter();
            insts
                .filter(|&&i| long_constant(output.inst_data(i)).is_some())
                .count()
        };
        // The multiplier joins its equal outside the loop. The conditional
        // addend stays.
        assert_eq!([0, 1, 2, 3].map(long), [2, 0, 1, 0]);
        assert!(matches!(
            hoist(Cow::Borrowed(&func), false, Speed),
            Cow::Borrowed(_)
        ));
        let calls = parse(&LOOP.replace("CALL", "call @sink(v11)"));
        assert!(matches!(
            hoist(Cow::Borrowed(&calls), true, Speed),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn only_a_large_guarded_body_can_speculate_integer_constants_for_speed() {
        let build = |steps: usize, extra: usize| {
            let chain = |start, n| {
                (start..start + n)
                    .map(|v: usize| format!(" v{} = iadd v{v}, v1\n", v + 1))
                    .collect::<String>()
            };
            parse(&format!(
                "func @f(i64) -> i64 {{
block0(v0: i64):
 jump block1(v0, v0)
block1(v1: i64, v2: i64):
 v3 = iconst.i64 1
 v4 = icmp.ugt v1, v3
 brif v4, block2, block3(v2)
block2:
 v5 = iconst.i64 305419896
 v6 = iconst.i64 3735928559
 v7 = iadd v2, v5
 v8 = imul v7, v6
{} jump block3(v{})
block3(v30: i64):
{} v50 = isub v1, v3
 brif v50, block1(v50, v{}), block4
block4:
 return v30
}}",
                chain(8, steps),
                8 + steps,
                chain(30, extra),
                30 + extra
            ))
        };
        // Sixteen instructions can pay for two four-move constants.
        let func = build(11, 0);
        let output = hoist(Cow::Borrowed(&func), true, Speed);
        let entry = output.entry_block().unwrap();
        assert_eq!(output.block_insts(entry).len(), 3);
        assert!(matches!(
            hoist(Cow::Borrowed(&func), true, Size),
            Cow::Borrowed(_)
        ));
        // One instruction too short, or only half of the loop.
        for small in [build(10, 0), build(11, 11)] {
            assert!(matches!(
                hoist(Cow::Borrowed(&small), true, Speed),
                Cow::Borrowed(_)
            ));
        }
    }

    #[test]
    fn hoisted_materialization_does_not_move_source_stops() {
        let mut func = parse(&LOOP.replace("CALL", ""));
        let point = keel_ir::SourceLoc {
            file: keel_ir::SourceFile::new(0),
            line: 3,
            col: 7,
            scope: None,
        };
        func.debug_loc = Some(point);
        let [before, constant, after] = [1, 2, 3].map(|i| func.block_insts(Block::new(1))[i]);
        for inst in [before, constant, after] {
            func.set_inst_loc(inst, Some(point));
        }
        let moved = hoist(Cow::Borrowed(&func), true, Speed);
        assert_eq!(moved.inst_block(constant), Block::new(0));
        assert_eq!(moved.inst_loc(constant), None);
        for inst in [before, after] {
            assert_eq!(moved.inst_loc(inst), Some(point));
        }
        for (inst, loc) in [
            (before, Some(keel_ir::SourceLoc { col: 6, ..point })),
            (after, Some(keel_ir::SourceLoc { line: 4, ..point })),
            (constant, None),
        ] {
            func.set_inst_loc(inst, loc);
            assert!(matches!(
                hoist(Cow::Borrowed(&func), true, Speed),
                Cow::Borrowed(_)
            ));
            func.set_inst_loc(inst, Some(point));
        }
    }

    #[test]
    fn constants_of_many_loops_do_not_all_wait_in_one_block() {
        let loops = 2 * LIMIT;
        let mut source = String::from(
            "func @f(i64, f64) -> f64 {\nblock0(v0: i64, v1: f64):\n jump block1(v0, v1)\n",
        );
        for block in 1..=loops {
            let [count, sum, one, rest, factor, product, more] =
                std::array::from_fn(|i| format!("v{}", 7 * block + i));
            let bits = 0x3ffd_47ae_3f2d_d4d4_u64 + block as u64;
            source += &format!(
                "block{block}({count}: i64, {sum}: f64):
 {one} = iconst.i64 1
 {rest} = isub {count}, {one}
 {factor} = fconst.f64 {bits:#x}
 {product} = fmul {sum}, {factor}
 {more} = icmp.ne {rest}, {one}
 brif {more}, block{block}({rest}, {product}), block{}({rest}, {product})\n",
                block + 1,
            );
        }
        source += &format!("block{}(v2: i64, v3: f64):\n return v3\n}}", loops + 1);
        let func = parse(&source);
        let output = hoist(Cow::Borrowed(&func), true, Speed);
        let entry = output.entry_block().unwrap();
        assert_eq!(output.block_insts(entry).len(), LIMIT + 1);
    }
}
