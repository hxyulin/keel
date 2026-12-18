//! Four independent addresses for a byte-store loop with a runtime stride.
use crate::counted_loop::{below, forward_entry, invariant};
use crate::ir_match::{binary_args, int_const};
use crate::loop_ir::{bin, branch, cmp, integer, redirect};
use keel_ir::{BinaryOp as B, Block, Function, InstData as D, IntCC, Type};

pub(super) fn unroll(f: &mut Function, header: Block) -> Option<()> {
    let [iv] = *f.block_params(header) else {
        return None;
    };
    if f.value_type(iv) != Type::I64 || f.resolve(iv) != iv || Some(header) == f.entry_block() {
        return None;
    }
    let (literals, &[compare, term]) = f.block_insts(header).split_last_chunk::<2>()?;
    if !literals
        .iter()
        .all(|&i| matches!(f.inst_data(i), D::Iconst { .. }))
    {
        return None;
    }
    let test = below(f, iv, compare, term)?;
    let body = test.dests[test.edge].block;
    if test.signed
        || body == header
        || test.dests[1 - test.edge].block == body
        || !f.block_params(body).is_empty()
        || f.block_insts(body).len() > 6
    {
        return None;
    }
    let &back = f.block_insts(body).last()?;
    let D::Jump { dest } = f.inst_data(back) else {
        return None;
    };
    if dest.block != header {
        return None;
    }
    let (add, [a, b]) = binary_args(f, dest.args[0], B::Iadd)?;
    let step = if a == iv {
        b
    } else if b == iv {
        a
    } else {
        return None;
    };
    if int_const(f, step).is_some() || f.inst_block(add) != body {
        return None;
    }
    let store = f
        .block_insts(body)
        .iter()
        .copied()
        .find(|&i| matches!(f.inst_data(i), D::Store { .. }))?;
    let D::Store { addr, value, flags } = *f.inst_data(store) else {
        unreachable!()
    };
    let (address, [base, index]) = binary_args(f, addr, B::Ptradd)?;
    if flags.volatile
        || index != iv
        || f.value_type(value) != Type::I8
        || f.block_insts(header)
            .iter()
            .chain(f.block_insts(body))
            .any(|&i| f.inst_loc(i).is_some())
        || f.block_insts(body).iter().any(|&i| {
            ![address, store, add, back].contains(&i) && !matches!(f.inst_data(i), D::Iconst { .. })
        })
    {
        return None;
    }
    let analysis = crate::analysis::get(f);
    let entry = forward_entry(f, &analysis, header, body)?;
    let pre = f.inst_block(entry);
    let available = |v| invariant(f, &analysis.dom, pre, v);
    if analysis.cfg.preds(body) != [header]
        || !analysis.dom.dominates(header, body)
        || !available(step)
        || !available(base)
        || !available(value) && int_const(f, value).is_none()
        || !available(test.bound) && int_const(f, test.bound).is_none()
    {
        return None;
    }
    let bound = test.bound;
    let guard = f.create_block();
    let count = f.create_block();
    let group = f.create_block();
    let start = f.append_block_param(guard, Type::I64);
    redirect(f, entry, header, guard);
    let bound = if let Some(n) = int_const(f, bound) {
        integer(f, guard, n)
    } else {
        bound
    };
    let zero = integer(f, guard, 0);
    let nonzero = cmp(f, guard, IntCC::Ne, step, zero);
    let ordered = cmp(f, guard, IntCC::Ult, start, bound);
    let valid = bin(f, guard, B::And, nonzero, ordered);
    branch(f, guard, valid, count, vec![], header, vec![start]);

    // Count only increments whose result is still below bound. The last
    // increment can wrap, so leave it and any remainder to the scalar loop.
    let distance = bin(f, count, B::Isub, bound, start);
    let one = integer(f, count, 1);
    let last = bin(f, count, B::Isub, distance, one);
    let steps = bin(f, count, B::Udiv, last, step);
    let two = integer(f, count, 2);
    let groups = bin(f, count, B::Ushr, steps, two);
    let stride = bin(f, count, B::Shl, step, two);
    let mut bases = [base; 4];
    for lane in 1..4 {
        bases[lane] = bin(f, count, B::Ptradd, bases[lane - 1], step);
    }
    let fill = if let Some(n) = int_const(f, value) {
        crate::loop_ir::iconst(f, count, Type::I8, n)
    } else {
        value
    };
    let enough = cmp(f, count, IntCC::Ne, groups, zero);
    let index = f.append_block_param(group, Type::I64);
    let remaining = f.append_block_param(group, Type::I64);
    branch(
        f,
        count,
        enough,
        group,
        vec![start, groups],
        header,
        vec![start],
    );
    for base in bases {
        let addr = bin(f, group, B::Ptradd, base, index);
        f.append_inst(
            group,
            D::Store {
                addr,
                value: fill,
                flags,
            },
        );
    }
    let next = bin(f, group, B::Iadd, index, stride);
    let left = bin(f, group, B::Isub, remaining, one);
    let more = cmp(f, group, IntCC::Ne, left, zero);
    branch(f, group, more, group, vec![next, left], header, vec![next]);
    Some(())
}
