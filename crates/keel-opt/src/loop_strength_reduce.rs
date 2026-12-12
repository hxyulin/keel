//! Replace invariant-times-induction products with same-width wrapping recurrences.
//! Invariant offsets are absorbed into existing recurrences without new state.
//! No pointer arithmetic is widened and no load or potentially trapping operation
//! is moved. Entry multiplication is pure, including on the zero-trip path.
use crate::analysis::Analysis;
use crate::counted_loop::{CountedLoop, TwoBlockLoop, invariant};
use crate::ir_match::{binary_args, def, int_const};
use crate::loop_ir::{clone_inst, has_debug};
use keel_ir::{
    BinaryOp as B, Block, Function, InsertPoint, Inst, InstData as D, Type, Value, ValueDef,
};

pub(crate) static LOOP_STRENGTH_REDUCE: crate::BuiltinPass = crate::BuiltinPass::serial(
    "loop-strength-reduce",
    "replace invariant induction products with same-width wrapping recurrences",
    |f, _| run(f),
    crate::PassFamily::Other,
);

/// A small two-block loop whose body is the `brif`'s first destination.
fn shape(f: &Function, analysis: &Analysis, header: Block) -> Option<TwoBlockLoop> {
    TwoBlockLoop::find(f, analysis, header).filter(|l| {
        l.body_edge == 0 && f.block_params(header).len() <= 8 && f.block_insts(l.body).len() <= 128
    })
}
fn emit(f: &mut Function, before: Inst, data: D) -> Value {
    let i = f.insert_inst(InsertPoint::Before(before), data);
    f.first_result(i)
}

fn offset_ptr(f: &mut Function, at: Inst, base: Value, offset: i64) -> Value {
    let disp = emit(f, at, D::iconst(Type::I64, offset));
    f.ins(InsertPoint::Before(at)).ptradd(base, disp)
}

/// Match a vector load from base + (sext(index) << log2(vector bytes)).
fn wide_load(f: &Function, body: Block, inst: Inst) -> Option<(Inst, Value, i64, Value)> {
    let D::Load { ty, addr, .. } = *f.inst_data(inst) else {
        return None;
    };
    let bytes = ty.vector()?.bytes();
    if !matches!(bytes, 32 | 64) {
        return None;
    }
    let (ptr, [base, offset]) = binary_args(f, addr, B::Ptradd)?;
    let (_, [extended, shift]) = binary_args(f, offset, B::Shl)?;
    if f.inst_block(ptr) != body || int_const(f, shift)? != i64::from(bytes.trailing_zeros()) {
        return None;
    }
    let D::Convert {
        op: keel_ir::ConvertOp::Sext,
        arg,
        ..
    } = *f.inst_data(def(f, extended)?)
    else {
        return None;
    };
    Some((ptr, base, i64::from(bytes), f.resolve(arg)))
}

/// During rotation, carry one pointer for wide loads of `a[i]` and
/// `a[i - k]`. The original induction variable still controls the exit.
pub(super) fn wide_stream(
    f: &mut Function,
    header: Block,
    body: Block,
    allow_pair: bool,
) -> Option<Value> {
    let [iv] = *f.block_params(header) else {
        return None;
    };
    if f.value_type(iv) != Type::I32 {
        return None;
    }
    let mut loads = f
        .block_insts(body)
        .iter()
        .filter_map(|&inst| wide_load(f, body, inst));
    let (current, base, stride, index) = loads.next()?;
    if index != iv {
        return None;
    }
    let (previous, _, _, shifted) =
        loads.find(|&(_, p, n, i)| p == base && n == stride && i != iv)?;
    let (_, [arg, distance]) = binary_args(f, shifted, B::Isub)?;
    let distance = int_const(f, distance)?;
    let mut analysis = None;
    let counted = CountedLoop::find(f, &mut analysis, header)?;
    let entry = counted.shape.entry;
    let start = int_const(f, f.inst_data(entry).branch_dests()[0].args[0])?;
    let end = int_const(f, counted.bound)?;
    // The unit increment cannot wrap before the signed comparison fails.
    // Check the other end too before distributing sext across subtraction.
    if arg != iv
        || !counted.signed
        || start >= end
        || distance <= 0
        || start - distance < i64::from(i32::MIN)
        || i32::try_from(-distance * stride).is_err()
        || f.layout_insts().any(|(_, inst)| {
            let data = f.inst_data(inst);
            matches!(data, D::InlineAsm { .. }) || crate::gcm::observes_x86_flags(data)
        })
    {
        return None;
    }
    if !invariant(f, &analysis?.dom, counted.shape.pre, base) {
        let symbol = def(f, base)?;
        if f.inst_block(symbol) != body || !matches!(f.inst_data(symbol), D::SymbolAddr { .. }) {
            return None;
        }
        f.move_inst(symbol, InsertPoint::Before(entry));
    }
    let seed = offset_ptr(f, entry, base, start * stride);
    let cursor = f.append_block_param(header, Type::Ptr);
    let back = counted.shape.back;
    f.inst_data_mut(entry).branch_dests_mut()[0].args.push(seed);
    let delta = -distance * stride;
    let disp = emit(f, previous, D::iconst(Type::I64, delta));
    *f.inst_data_mut(previous) = D::Binary {
        op: B::Ptradd,
        args: [cursor, disp],
    };
    f.replace_all_uses(f.first_result(current), cursor);
    f.remove_inst(current);

    let insts = f.block_insts(body);
    // With an even trip count, a second iteration needs no guard or
    // cleanup loop. Clone in order so a store can feed the next load.
    let pair = allow_pair
        && (end - start) % 2 == 0
        && insts.len() <= 18
        && keel_ir::FunctionPolicy::resolve(&f.attrs).is_ok_and(|p| p.unroll != Some(false))
        && insts.iter().all(|&i| match f.inst_data(i) {
            D::Load { flags, .. } | D::Store { flags, .. } => !flags.volatile,
            D::Binary { .. }
            | D::VectorBinary { .. }
            | D::Convert { .. }
            | D::Iconst { .. }
            | D::Jump { .. } => true,
            _ => false,
        });
    if pair {
        let original = insts[..insts.len() - 1].to_vec();
        let mut map = keel_ir::fxhash::FxHashMap::default();
        map.insert(iv, f.first_result(counted.step));
        map.insert(cursor, offset_ptr(f, back, cursor, stride));
        map.insert(
            f.first_result(previous),
            offset_ptr(f, back, cursor, stride + delta),
        );
        for i in original {
            if i != previous {
                clone_inst(f, InsertPoint::Before(back), i, &mut map);
            }
        }
        let two = emit(f, back, D::iconst(Type::I32, 2));
        let after = f.ins(InsertPoint::Before(back)).iadd(iv, two);
        f.inst_data_mut(back).branch_dests_mut()[0].args[0] = after;
    }
    let next = offset_ptr(f, back, cursor, if pair { 2 * stride } else { stride });
    f.inst_data_mut(back).branch_dests_mut()[0].args.push(next);
    Some(cursor)
}

pub fn run(f: &mut Function) -> bool {
    let analysis = crate::analysis::get(f);
    let dom = &analysis.dom;
    let headers: Vec<_> = f.blocks().collect();
    let mut budget = 16;
    let mut changed = false;
    for header in headers {
        if budget == 0 {
            break;
        }
        let Some(TwoBlockLoop {
            body,
            pre,
            back,
            entry,
            ..
        }) = shape(f, &analysis, header)
        else {
            continue;
        };
        let params = f.block_params(header).to_vec();
        for (index, iv) in params.into_iter().enumerate() {
            if budget == 0 {
                break;
            }
            let ty = f.value_type(iv);
            if !matches!(ty, Type::I32 | Type::I64) || f.resolve(iv) != iv {
                continue;
            }
            let next = f.inst_data(back).branch_dests()[0].args[index];
            let Some(step_inst) = def(f, next) else {
                continue;
            };
            let D::Binary { op: B::Iadd, args } = *f.inst_data(step_inst) else {
                continue;
            };
            let literal = if f.resolve(args[0]) == iv {
                args[1]
            } else if f.resolve(args[1]) == iv {
                args[0]
            } else {
                continue;
            };
            let Some(literal_inst) = def(f, literal) else {
                continue;
            };
            let D::Iconst { ty: step_ty, imm } = *f.inst_data(literal_inst) else {
                continue;
            };
            if step_ty != ty {
                continue;
            }
            let seed = f.inst_data(entry).branch_dests()[0].args[index];
            let candidates = f.block_insts(body).to_vec();
            for product in candidates {
                if budget == 0 {
                    break;
                }
                let D::Binary { op: B::Imul, args } = *f.inst_data(product) else {
                    continue;
                };
                let result = f.first_result(product);
                if !matches!(f.value_def(result), ValueDef::Result(i, 0) if i == product) {
                    continue;
                }
                let stride = if f.resolve(args[0]) == iv {
                    args[1]
                } else if f.resolve(args[1]) == iv {
                    args[0]
                } else {
                    continue;
                };
                if f.value_type(stride) != ty || !invariant(f, dom, pre, stride) {
                    continue;
                }
                let initial = emit(
                    f,
                    entry,
                    D::Binary {
                        op: B::Imul,
                        args: [seed, stride],
                    },
                );
                let step = emit(f, entry, D::iconst(ty, imm));
                let delta = emit(
                    f,
                    entry,
                    D::Binary {
                        op: B::Imul,
                        args: [stride, step],
                    },
                );
                let recurrence = f.append_block_param(header, ty);
                let next_product = emit(
                    f,
                    back,
                    D::Binary {
                        op: B::Iadd,
                        args: [recurrence, delta],
                    },
                );
                f.inst_data_mut(entry).branch_dests_mut()[0]
                    .args
                    .push(initial);
                f.inst_data_mut(back).branch_dests_mut()[0]
                    .args
                    .push(next_product);
                f.replace_all_uses(result, recurrence);
                f.remove_inst(product);
                budget -= 1;
                changed = true;
            }
        }
    }
    changed | fold_offsets(f)
}

/// Translate an existing recurrence rather than creating another one:
///     r = seed; use(r + offset); r += delta
/// becomes
///     r = seed + offset; use(r); r += delta.
/// This is an identity modulo the original width, including across signed wrap.
/// In particular, sext remains AFTER the wrapping add/recurrence, never outside
/// it. Only the pure seed add moves to entry; effects and guards stay in place.
fn fold_offsets(f: &mut Function) -> bool {
    // Each candidate checks all uses. Bound the work and avoid changing the
    // interpretation of values described by debugger metadata.
    if f.num_blocks() > 512
        || f.layout_insts().count() > 8192
        || has_debug(f)
        || !f.debug_scopes.is_empty()
        || f.layout_insts().any(|(_, i)| f.inst_loc(i).is_some())
    {
        return false;
    }
    let analysis = crate::analysis::get(f);
    let dom = &analysis.dom;
    let mut budget = 16;
    let mut changed = false;
    for header in f.blocks().collect::<Vec<_>>() {
        if budget == 0 {
            break;
        }
        let Some(TwoBlockLoop {
            body,
            pre,
            back,
            entry,
            ..
        }) = shape(f, &analysis, header)
        else {
            continue;
        };
        for (index, r) in f.block_params(header).to_vec().into_iter().enumerate() {
            if budget == 0 {
                break;
            }
            // Count attempted candidates too: the whole-function use scans
            // remain bounded even for functions with many rejected loops.
            budget -= 1;
            let ty = f.value_type(r);
            if !matches!(ty, Type::I32 | Type::I64) || f.resolve(r) != r {
                continue;
            }
            let next = f.inst_data(back).branch_dests()[0].args[index];
            let Some(update) = def(f, next) else { continue };
            if f.inst_block(update) != body || f.resolve(next) != next {
                continue;
            }
            let D::Binary { op: B::Iadd, args } = *f.inst_data(update) else {
                continue;
            };
            let delta = if f.resolve(args[0]) == r {
                args[1]
            } else if f.resolve(args[1]) == r {
                args[0]
            } else {
                continue;
            };
            // Literal steps may still be in the body before GCM. Every other
            // step must already dominate entry, so it cannot depend on r.
            if !invariant(f, dom, pre, delta)
                && !def(f, delta).is_some_and(|i| matches!(f.inst_data(i), D::Iconst { .. }))
            {
                continue;
            }
            let mut offset = None;
            let mut adds = Vec::new();
            let mut valid = true;
            for (_, i) in f.layout_insts() {
                // The next value must feed ONLY its own backedge slot. Its
                // numerical meaning changes along with the parameter.
                if i == back {
                    if f.inst_data(i).branch_dests()[0]
                        .args
                        .iter()
                        .enumerate()
                        .any(|(n, &v)| n != index && f.resolve(v) == next)
                    {
                        valid = false;
                    }
                } else {
                    f.inst_data(i)
                        .for_each_operand(|v| valid &= f.resolve(v) != next);
                }
                let mut uses_r = false;
                f.inst_data(i)
                    .for_each_operand(|v| uses_r |= f.resolve(v) == r);
                if !uses_r || i == update {
                    continue;
                }
                let D::Binary { op: B::Iadd, args } = *f.inst_data(i) else {
                    valid = false;
                    break;
                };
                let other = if f.resolve(args[0]) == r {
                    args[1]
                } else {
                    args[0]
                };
                let other = f.resolve(other);
                if f.inst_block(i) != body
                    || !invariant(f, dom, pre, other)
                    || offset.is_some_and(|o| o != other)
                    || f.resolve(f.first_result(i)) != f.first_result(i)
                {
                    valid = false;
                    break;
                }
                offset = Some(other);
                adds.push(i);
            }
            let Some(offset) = offset.filter(|_| valid) else {
                continue;
            };
            let seed = f.inst_data(entry).branch_dests()[0].args[index];
            let initial = emit(
                f,
                entry,
                D::Binary {
                    op: B::Iadd,
                    args: [seed, offset],
                },
            );
            f.inst_data_mut(entry).branch_dests_mut()[0].args[index] = initial;
            for i in adds {
                f.replace_all_uses(f.first_result(i), r);
                f.remove_inst(i);
            }
            changed = true;
        }
    }
    changed
}
