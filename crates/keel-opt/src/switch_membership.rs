//! Replace small many-to-one switches with a guarded register bit test.
use keel_ir::{BinaryOp, BlockCall, ConvertOp, Function, InsertPoint, InstData, IntCC, Type};

pub(crate) fn run(f: &mut Function, context: &crate::OptimizationContext) -> bool {
    if context.target == crate::VectorTarget::Portable {
        return false;
    }
    let mut changed = false;
    for block in f.blocks().collect::<Vec<_>>() {
        let Some(&term) = f.block_insts(block).last() else {
            continue;
        };
        let InstData::Switch { arg, dests, cases } = f.inst_data(term) else {
            continue;
        };
        let [miss, hit, rest @ ..] = dests.as_slice() else {
            continue;
        };
        if cases.len() < 4
            || hit == miss
            || rest.iter().any(|dest| dest != hit)
            || f.inst_loc(term).is_some()
        {
            continue;
        }
        let ty = f.value_type(*arg);
        let bytes = match ty {
            Type::I8 => 1,
            Type::I16 => 2,
            Type::I32 => 4,
            Type::I64 => 8,
            _ => continue,
        };
        let width_mask = u64::MAX >> (64 - bytes * 8);
        let (mut mask, mut max) = (0u64, 0u64);
        for &case in cases.iter() {
            let bits = case as u64 & width_mask;
            if bits >= 64 {
                mask = 0;
                break;
            }
            mask |= 1 << bits;
            max = max.max(bits);
        }
        // For fewer than seven cases, require the density that would trigger
        // a native jump table. Longer compare chains cost more than loading
        // even a full-width mask and testing one bit.
        if mask == 0
            || (cases.len() < 7 && max - u64::from(mask.trailing_zeros()) >= 3 * cases.len() as u64)
        {
            continue;
        }

        let (arg, hit, miss) = (*arg, hit.clone(), miss.clone());
        let test = f.create_block();
        let before = InsertPoint::Before(term);
        let limit = f.ins(before).iconst(ty, max as i64);
        let cmp = f.ins(before).icmp(IntCC::Ule, arg, limit);
        f.replace_inst(
            term,
            InstData::Brif {
                cond: cmp,
                dests: Box::new([
                    BlockCall {
                        cold: false,
                        block: test,
                        args: vec![],
                    },
                    miss.clone(),
                ]),
            },
        );

        let at = InsertPoint::End(test);
        let word = if max < 32 { Type::I32 } else { Type::I64 };
        // The range check also proves any narrowing to the mask width lossless.
        let shift = if ty == word {
            arg
        } else {
            let op = if bytes < word.bytes().expect("integer mask width") {
                ConvertOp::Uext
            } else {
                ConvertOp::Trunc
            };
            f.ins(at).convert(op, word, arg)
        };
        let literal = f.ins(at).iconst(word, mask as i64);
        let shifted = f.ins(at).binary(BinaryOp::Ushr, literal, shift);
        let one = f.ins(at).iconst(word, 1);
        let bit = f.ins(at).binary(BinaryOp::And, shifted, one);
        f.ins(at)
            .brif(bit, hit.block, &hit.args, miss.block, &miss.args);
        changed = true;
    }
    changed
}
