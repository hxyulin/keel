//! Bounded, bit-preserving lane rewrites. Floating lanes are transported
//! without arithmetic. Architectural operations stay pinned.
use super::{Fold, Uses};
use crate::ir_match::int_bits;
use keel_ir::{
    BinaryOp, ConvertOp, Function, InstData as D, Type, Value, ValueDef, VectorBinaryOp as B,
    VectorReduceOp, VectorType,
};

fn producer(f: &Function, v: Value) -> Option<&D> {
    let ValueDef::Result(i, 0) = f.value_def(f.resolve(v)) else {
        return None;
    };
    Some(f.inst_data(i))
}

fn splat(f: &Function, v: Value) -> Option<Value> {
    match *producer(f, v)? {
        D::VectorSplat { arg, .. } => Some(f.resolve(arg)),
        _ => None,
    }
}

fn splat_bits(f: &Function, v: Value) -> Option<u128> {
    int_bits(f, splat(f, v)?)
}

/// A 64-bit vector operation may be implemented on two identical copies
/// in a 128-bit register. Repeating either half then changes no bits.
fn repeated_halves(f: &Function, v: Value, depth: u8) -> bool {
    if depth == 0 {
        return false;
    }
    let repeated = |&arg| repeated_halves(f, arg, depth - 1);
    match producer(f, v) {
        Some(D::VectorSplat { .. }) => true,
        Some(D::VectorShuffle { lanes, .. }) => {
            let (lo, hi) = lanes.split_at(lanes.len() / 2);
            lo == hi
        }
        Some(D::Convert {
            op: ConvertOp::Bitcast,
            arg,
            ..
        }) => repeated(arg),
        Some(D::VectorBinary { op, args }) if op.to_scalar().is_some() && !op.is_float() => {
            args.iter().all(repeated)
        }
        // Both halves saturate identically. Keep the instruction itself
        // and its observable update of the cumulative saturation flag.
        Some(D::Neon {
            op: keel_ir::NeonIntrinsic::Sqdmulh,
            args,
            ..
        }) => args.iter().all(repeated),
        _ => false,
    }
}

pub(super) fn simplify(f: &Function, data: &D, uses: Uses<'_>) -> Option<Fold> {
    match data {
        D::Binary {
            op: BinaryOp::Iadd,
            args,
        } if matches!(uses, Uses::Users(_)) => wrapping_sum(f, *args, uses),
        D::VectorSplat {
            ty: Type::Vector(ty),
            arg,
        } if ty.bytes() == 16 => {
            let D::VectorExtract { arg: source, lane } = *producer(f, *arg)? else {
                return None;
            };
            let source = f.resolve(source);
            if f.value_type(source) != Type::Vector(*ty) {
                return None;
            }
            if ty.lanes() == 2 && repeated_halves(f, source, 6) {
                return Some(Fold::Value(source));
            }
            // Both NEON and SSE2 have a direct shuffle for these widths.
            // Keep a shared scalar extract or a narrower broadcast intact.
            (ty.lanes() <= 4 && uses.single(f, *arg)).then(|| {
                Fold::Data(D::VectorShuffle {
                    args: [source; 2],
                    lanes: vec![lane; usize::from(ty.lanes())],
                })
            })
        }
        D::VectorExtract { arg, lane } => match producer(f, *arg)? {
            D::VectorSplat { arg, .. } => Some(Fold::Value(*arg)),
            D::VectorInsert {
                args,
                lane: inserted,
            } => Some(if lane == inserted {
                Fold::Value(args[1])
            } else {
                Fold::Data(D::VectorExtract {
                    arg: args[0],
                    lane: *lane,
                })
            }),
            D::VectorShuffle { args, lanes } => {
                let Type::Vector(ty) = f.value_type(*arg) else {
                    return None;
                };
                let index = lanes[*lane as usize];
                Some(Fold::Data(D::VectorExtract {
                    arg: args[usize::from(index >= ty.lanes())],
                    lane: index % ty.lanes(),
                }))
            }
            // A single integer lane already occupies the entire register.
            // Keep the bits in SSA instead of extracting through a stack slot.
            D::Convert {
                op: ConvertOp::Bitcast,
                arg: source,
                ..
            } if f.value_type(*arg) == Type::Vector(VectorType::I64x1)
                && f.value_type(*source).is_vector() =>
            {
                Some(Fold::Data(D::Convert {
                    op: ConvertOp::Bitcast,
                    ty: Type::I64,
                    arg: *source,
                }))
            }
            _ => None,
        },
        D::VectorInsert {
            args: [vector, scalar],
            lane,
        } => {
            if splat(f, *vector) == Some(*scalar) {
                return Some(Fold::Value(*vector));
            }
            if let Some(D::VectorExtract {
                arg,
                lane: extracted,
            }) = producer(f, *scalar)
                && f.resolve(*arg) == *vector
                && extracted == lane
            {
                return Some(Fold::Value(*vector));
            }
            if let Some(D::VectorInsert {
                args,
                lane: inserted,
            }) = producer(f, *vector)
                && inserted == lane
            {
                return Some(Fold::Data(D::VectorInsert {
                    args: [f.resolve(args[0]), *scalar],
                    lane: *lane,
                }));
            }
            None
        }
        D::VectorShuffle { args, lanes } => shuffle(f, *args, lanes, uses),
        D::VectorSelect { args: [mask, a, b] } => {
            if a == b {
                return Some(Fold::Value(*a));
            }
            splat_bits(f, *mask).map(|bits| Fold::Value(if bits != 0 { *a } else { *b }))
        }
        D::VectorBinary { op, args: [a, b] } => {
            if matches!(op, B::Shl | B::Ushr | B::Sshr) && splat_bits(f, *b) == Some(0) {
                return Some(Fold::Value(*a));
            }
            if a == b && matches!(op, B::And | B::Or) {
                return Some(Fold::Value(*a));
            }
            // Only integer bitwise identities. A select's arbitrary nonzero
            // mask must never be treated as an all-ones bit blend.
            if !matches!(op, B::And | B::Or | B::Xor) {
                return None;
            }
            let Type::Vector(ty) = f.value_type(*a) else {
                return None;
            };
            let ones = super::mask(ty.lane_type());
            for (value, constant) in [(*a, *b), (*b, *a)] {
                match (op, splat_bits(f, constant)) {
                    (B::And, Some(0)) => return Some(Fold::Value(constant)),
                    (B::And, Some(x)) if x == ones => return Some(Fold::Value(value)),
                    (B::Or | B::Xor, Some(0)) => return Some(Fold::Value(value)),
                    (B::Or, Some(x)) if x == ones => return Some(Fold::Value(constant)),
                    _ => {}
                }
            }
            None
        }
        D::Convert {
            op: ConvertOp::Bitcast,
            ty,
            arg,
        } => {
            if *ty == f.value_type(*arg) {
                return Some(Fold::Value(*arg));
            }
            if let Some(D::Convert {
                op: ConvertOp::Bitcast,
                arg: original,
                ..
            }) = producer(f, *arg)
            {
                let original = f.resolve(*original);
                return Some(if *ty == f.value_type(original) {
                    Fold::Value(original)
                } else {
                    Fold::Data(D::Convert {
                        op: ConvertOp::Bitcast,
                        ty: *ty,
                        arg: original,
                    })
                });
            }
            None
        }
        D::Convert { op, ty, arg } if matches!(op, ConvertOp::SwidenLow | ConvertOp::UwidenLow) => {
            let D::Convert {
                op: inner,
                arg: original,
                ..
            } = *producer(f, *arg)?
            else {
                return None;
            };
            // Sign extending a zero extension is still zero extension. Zero
            // extending a sign extension must retain its intermediate width.
            let combined = match (*op, inner) {
                (_, ConvertOp::UwidenLow) => ConvertOp::UwidenLow,
                (ConvertOp::SwidenLow, ConvertOp::SwidenLow) => ConvertOp::SwidenLow,
                _ => return None,
            };
            Some(Fold::Data(D::Convert {
                op: combined,
                ty: *ty,
                arg: f.resolve(original),
            }))
        }
        _ => None,
    }
}

// Pilot for the C u32 lane sum. Inspect at most a four-leaf add tree, with
// no casts, seeds, repeated/missing lanes or other scalar operations. All
// intermediate sums and extracts must become dead; Fast has no use proof.
// i32 addition and vreduce_add both wrap modulo 2^32. No FP is inspected.
fn wrapping_sum(f: &Function, args: [Value; 2], uses: Uses<'_>) -> Option<Fold> {
    fn visit(
        f: &Function,
        value: Value,
        uses: Uses<'_>,
        depth: u8,
        source: &mut Option<Value>,
        lanes: &mut u8,
    ) -> Option<()> {
        let value = f.resolve(value);
        if depth == 0 || f.value_type(value) != Type::I32 {
            return None;
        }
        match *producer(f, value)? {
            D::Binary {
                op: BinaryOp::Iadd,
                args,
            } => {
                visit(f, args[0], uses, depth - 1, source, lanes)?;
                visit(f, args[1], uses, depth - 1, source, lanes)?;
            }
            D::VectorExtract { arg, lane } => {
                let arg = f.resolve(arg);
                if f.value_type(arg) != Type::Vector(VectorType::I32x4)
                    || lane >= 4
                    || *lanes & (1 << lane) != 0
                    || source.is_some_and(|s| s != arg)
                {
                    return None;
                }
                *source = Some(arg);
                *lanes |= 1 << lane;
            }
            _ => return None,
        }
        // Ordinary scalar adds should not trigger a function-wide use count.
        uses.single(f, value).then_some(())
    }
    let mut source = None;
    let mut lanes = 0;
    for arg in args {
        visit(f, arg, uses, 3, &mut source, &mut lanes)?;
    }
    (lanes == 0b1111).then(|| {
        Fold::Data(D::VectorReduce {
            op: VectorReduceOp::Add,
            arg: source.expect("complete lane set"),
        })
    })
}

fn shuffle(f: &Function, args: [Value; 2], lanes: &[u8], uses: Uses<'_>) -> Option<Fold> {
    let Type::Vector(ty) = f.value_type(args[0]) else {
        return None;
    };
    let n = ty.lanes();
    let lane_source = |index: u8| (args[usize::from(index >= n)], index % n);
    if let Some(scalar) = splat(f, lane_source(lanes[0]).0)
        && lanes
            .iter()
            .all(|&i| splat(f, lane_source(i).0) == Some(scalar))
    {
        return Some(Fold::Data(D::VectorSplat {
            ty: Type::Vector(ty),
            arg: scalar,
        }));
    }
    // Eliminate a written identity before inspecting its producer: the selected
    // input may itself be a permutation that must retain its native recipe.
    for (slot, &arg) in args.iter().enumerate() {
        if lanes
            .iter()
            .copied()
            .eq(slot as u8 * n..(slot as u8 + 1) * n)
        {
            return Some(Fold::Value(arg));
        }
    }
    // Flatten exactly one level, only through unshared shuffles. This cannot
    // duplicate a live permutation. At most two source vectors are expressible.
    // Fixed-width IR has at most 64 lanes. Do not allocate scratch vectors on
    // every visit, especially for shuffles that will remain unchanged.
    let mut sources = [args[0]; 2];
    let mut source_count = 0;
    let mut storage = [0u8; 64];
    let indices = &mut storage[..lanes.len()];
    let mut composed = false;
    for (&index, output) in lanes.iter().zip(indices.iter_mut()) {
        let (mut value, mut lane) = lane_source(index);
        if let Some(D::VectorShuffle {
            args: inner,
            lanes: map,
        }) = producer(f, value)
            && uses.single(f, value)
        {
            let i = map[lane as usize];
            value = f.resolve(inner[usize::from(i >= n)]);
            lane = i % n;
            composed = true;
        }
        let slot = match sources[..source_count].iter().position(|&v| v == value) {
            Some(slot) => slot,
            None if source_count < 2 => {
                sources[source_count] = value;
                source_count += 1;
                source_count - 1
            }
            None => return None,
        };
        *output = lane + slot as u8 * n;
    }
    if indices.iter().copied().eq(0..n) {
        return Some(Fold::Value(sources[0]));
    }
    // Only use composition when it eliminates the permutation entirely above.
    // Fewer IR shuffles can lose packed ZIP/SHUFPS recipes and scalarize. Keep
    // every nontrivial chain until target cost feedback can justify rewriting it.
    // Uncomposed two-source forms also retain their written operand order.
    if composed || source_count == 2 {
        return None;
    }
    let new_args = [sources[0], sources[source_count - 1]];
    if new_args == args && indices == lanes {
        return None;
    }
    Some(Fold::Data(D::VectorShuffle {
        args: new_args,
        lanes: indices.to_vec(),
    }))
}

#[test]
fn scalar_add_tree_leaves_use_counts_lazy() {
    let module = keel_ir::parse(
        "func @f(i32, i32) -> i32 {
block0(v0: i32, v1: i32):
    v2 = iadd v0, v1
    v3 = iadd v2, v1
    return v3
}",
    )
    .unwrap();
    let f = &module.functions[0];
    let users = super::LazyUsers::new(f);
    for (_, inst) in f.layout_insts() {
        assert!(simplify(f, f.inst_data(inst), Uses::Users(&users)).is_none());
    }
    assert!(users.counts.get().is_none() && users.users.get().is_none());
}
