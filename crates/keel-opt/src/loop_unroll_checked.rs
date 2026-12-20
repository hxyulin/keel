//! Filter overflowing terms before summing. Multiplication distributes over
//! wrapping addition, so only the final subtotal needs the constant factor.
use super::Candidate;
use crate::ir_match::{binary_args, def, int_const};
use crate::loop_ir::{bin, branch, cmp, emit, integer, jump};
use keel_ir::{
    BinaryOp as B, Block, ConvertOp, Function, Inst, InstData as D, IntCC, MemoryFlags, Type,
    Value, VectorBinaryOp as V, VectorReduceOp, VectorType,
};

const PAIR: Type = Type::Vector(VectorType::I64x2);

struct Product {
    flags: MemoryFlags,
    factor: i64,
    low: i64,
    span: i64,
}

fn convert(f: &Function, v: Value, op: ConvertOp, ty: Type) -> Option<Value> {
    let D::Convert {
        op: actual,
        ty: to,
        arg,
    } = *f.inst_data(def(f, v)?)
    else {
        return None;
    };
    (actual == op && ty == to).then(|| f.resolve(arg))
}

fn shift(f: &Function, v: Value, op: B, amount: i64) -> Option<Value> {
    let (_, [x, n]) = binary_args(f, v, op)?;
    (int_const(f, n) == Some(amount)).then_some(x)
}

// Require the high word of the same product to be zero (unsigned) or
// identical to the sign extension of the selected low word (signed).
fn checked(f: &Function, term: Value) -> Option<(Value, bool)> {
    let D::Select {
        args: [test, yes, no],
    } = *f.inst_data(def(f, term)?)
    else {
        return None;
    };
    let (low, on_true) = if int_const(f, no) == Some(0) {
        (f.resolve(yes), true)
    } else if int_const(f, yes) == Some(0) {
        (f.resolve(no), false)
    } else {
        return None;
    };
    let product = convert(f, low, ConvertOp::Trunc, Type::I64)?;
    if f.value_type(product) != Type::I128 {
        return None;
    }
    let fits = if on_true { IntCC::Eq } else { IntCC::Ne };
    let (high, signed) = match *f.inst_data(def(f, test)?) {
        D::Icmp { cond, args } if cond == fits => {
            let [a, b] = args.map(|v| f.resolve(v));
            let other = |x| if x == a { b } else { a };
            if let Some(zero) = [a, b].into_iter().find(|&x| int_const(f, x) == Some(0)) {
                (other(zero), false)
            } else {
                let sign = [a, b]
                    .into_iter()
                    .find(|&x| shift(f, x, B::Sshr, 63) == Some(low))?;
                (other(sign), true)
            }
        }
        _ if !on_true => (f.resolve(test), false),
        _ => return None,
    };
    let wide = convert(f, high, ConvertOp::Trunc, Type::I64)?;
    let op = if signed { B::Sshr } else { B::Ushr };
    (shift(f, wide, op, 64) == Some(product)).then_some((product, signed))
}

fn analyze(f: &Function, c: &Candidate, load: Inst) -> Option<Product> {
    let (_, [a, b]) = binary_args(f, c.next_sum, B::Iadd)?;
    let (product, signed) = checked(f, if a == c.sum { b } else { a })?;
    let (_, args) = binary_args(f, product, B::Imul)?;
    let ext = if signed {
        ConvertOp::Sext
    } else {
        ConvertOp::Uext
    };
    let D::Load { flags, .. } = *f.inst_data(load) else {
        return None;
    };
    let x = f.first_result(load);
    let [lhs, rhs] = args;
    let k = if convert(f, lhs, ext, Type::I128) == Some(x) {
        rhs
    } else if convert(f, rhs, ext, Type::I128) == Some(x) {
        lhs
    } else {
        return None;
    };
    // A negative i128 immediate is not a zero-extended i64.
    let factor = if let Some(word) = convert(f, k, ext, Type::I128) {
        if f.value_type(word) != Type::I64 {
            return None;
        }
        int_const(f, word)?
    } else {
        let imm = int_const(f, k)?;
        if !signed && imm < 0 {
            return None;
        }
        imm
    };
    if matches!(factor, -1..=1) {
        return None;
    }
    // Division truncates toward zero, rounding each endpoint inward.
    // Negative factors reverse the interval. Unsigned subtraction then
    // tests membership even when the valid interval straddles zero.
    let (low, high) = if signed {
        let (a, b) = (i64::MIN / factor, i64::MAX / factor);
        (a.min(b), a.max(b))
    } else {
        (0, (u64::MAX / factor as u64) as i64)
    };
    Some(Product {
        flags,
        factor,
        low,
        span: high.wrapping_sub(low),
    })
}

fn splat(f: &mut Function, block: Block, n: i64) -> Value {
    let arg = integer(f, block, n);
    emit(f, block, D::VectorSplat { ty: PAIR, arg })
}

fn packed(f: &mut Function, block: Block, op: V, a: Value, b: Value) -> Value {
    emit(f, block, D::VectorBinary { op, args: [a, b] })
}

pub(super) fn unroll(f: &mut Function, c: &Candidate) -> Option<()> {
    let s = c.streams[0]?;
    let p = analyze(f, c, s.single_load?)?;
    // A short input enters the original scalar loop directly. Once inside
    // the packed loop there are always four valid rows, including on entry.
    let guard = f.create_block();
    let body = f.create_block();
    let finish = f.create_block();
    let iv = f.append_block_param(body, Type::I64);
    let ptr = f.append_block_param(body, Type::Ptr);
    let lanes = [PAIR; 2].map(|ty| f.append_block_param(body, ty));
    let cc = if c.signed { IntCC::Sge } else { IntCC::Uge };
    let step = integer(f, guard, 4);
    let enough = cmp(f, guard, cc, c.bound, step);
    let zero = splat(f, guard, 0);
    branch(
        f,
        guard,
        enough,
        body,
        vec![c.start, s.base, zero, zero],
        c.header,
        vec![c.start, c.seed],
    );

    // Materialize bounds locally so loop-invariant motion can keep them
    // near this loop instead of sharing a spilled vector across calls.
    let low = (p.low != 0).then(|| splat(f, body, p.low));
    let limit = splat(f, body, p.span);
    let next = bin(f, body, B::Iadd, iv, step);
    let bytes = integer(f, body, 4 * s.stride);
    let cursor = bin(f, body, B::Ptradd, ptr, bytes);
    let mut sums = lanes;
    for (i, lane) in sums.iter_mut().enumerate() {
        // Read exactly one word per row. Padding and skipped fields may be
        // uninitialized or inaccessible, including after the last word.
        let args = [0, 1].map(|offset| {
            let row = 2 * i as i64 + offset;
            let addr = if row == 0 {
                ptr
            } else {
                let delta = integer(f, body, row * s.stride);
                bin(f, body, B::Ptradd, ptr, delta)
            };
            let arg = emit(
                f,
                body,
                D::Load {
                    ty: Type::I64,
                    addr,
                    flags: p.flags,
                },
            );
            emit(f, body, D::VectorSplat { ty: PAIR, arg })
        });
        let x = emit(
            f,
            body,
            D::VectorShuffle {
                args,
                lanes: vec![0, 2],
            },
        );
        let biased = if let Some(lo) = low {
            packed(f, body, V::Isub, x, lo)
        } else {
            x
        };
        let valid = emit(
            f,
            body,
            D::VectorIcmp {
                cond: IntCC::Ule,
                args: [biased, limit],
            },
        );
        let term = packed(f, body, V::And, x, valid);
        *lane = packed(f, body, V::Iadd, *lane, term);
    }
    let remaining = bin(f, body, B::Isub, c.bound, next);
    let more = cmp(f, body, cc, remaining, step);
    branch(
        f,
        body,
        more,
        body,
        vec![next, cursor, sums[0], sums[1]],
        finish,
        vec![],
    );
    let arg = packed(f, finish, V::Iadd, sums[0], sums[1]);
    let subtotal = emit(
        f,
        finish,
        D::VectorReduce {
            op: VectorReduceOp::Add,
            arg,
        },
    );
    let factor = integer(f, finish, p.factor);
    let scaled = bin(f, finish, B::Imul, subtotal, factor);
    let total = bin(f, finish, B::Iadd, c.seed, scaled);
    jump(f, finish, c.header, vec![next, total]);
    f.replace_branch_dest(c.pre_jump, 0, crate::loop_ir::edge(guard, &[]));
    Some(())
}
