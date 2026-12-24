//! Bounded unrolling of wrapping reductions and strided byte stores.
//! The original loop is retained as the scalar tail. Full runs this pass in its
//! epilogue, after loop-reduce-multi and before loop-rotate.
//! Accept zero-based signed/unsigned counted innermost loops at any nesting depth.
//! Run strength reduction (and alias cleanup) before unrolling, then rotation:
//! up to two extra same-width additive recurrences are forwarded sequentially.
//! Whole iterations are cloned in order, including both loads, before beginning
//! the next iteration. Only the non-observable wrapping sum is reassociated.
//! On AArch64, strided i64 reads may use four lanes and an advancing
//! pointer. This avoids regenerating a scaled address for every lane.
//! Checked products with a zero fallback can pack two rows per accumulator.
use crate::counted_loop::{CountedLoop, TwoBlockLoop, invariant};
use crate::ir_match::{binary_args, def, int_const, uses_outside, word_or_pointer};
use crate::loop_ir::{bin, branch, clone_inst, cmp, emit, has_debug, integer, jump};
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{
    BinaryOp as B, Block, BlockCall, ConvertOp, Function, InsertPoint, Inst, InstData as D, IntCC,
    Type, Value,
};

#[path = "loop_unroll_checked.rs"]
mod checked;
#[path = "loop_unroll_stride.rs"]
mod stride;

pub(crate) static LOOP_UNROLL: crate::BuiltinPass = crate::BuiltinPass::serial(
    "loop-unroll",
    "unroll wrapping integer reductions and variable-stride byte stores",
    |f, context| run(f, context.target == crate::VectorTarget::Aarch64Neon),
    crate::PassFamily::Unroll,
);

/// An invariant base plus a zero-based i64 index scaled by a fixed stride.
#[derive(Clone, Copy)]
struct Stream {
    address: Inst,
    single_load: Option<Inst>,
    base: Value,
    stride: i64,
    last: Option<Value>,
}

impl Stream {
    // AArch64 cannot fold an index scaled by more than the access width
    // into a load. Match one or two adjacent words in the same row.
    fn find(f: &Function, body: Block, iv: Value) -> Option<Self> {
        let mut reads = f
            .block_insts(body)
            .iter()
            .filter_map(|&i| match *f.inst_data(i) {
                D::Load { addr, ty, .. } => Some((i, f.resolve(addr), ty)),
                _ => None,
            });
        let (load, addr, Type::I64) = reads.next()? else {
            return None;
        };
        let (address, [base, offset]) = binary_args(f, addr, B::Ptradd)?;
        let (_, [index, shift]) = binary_args(f, offset, B::Shl)?;
        let scale = int_const(f, shift)?;
        if f.inst_block(address) != body || index != iv || !(4..=8).contains(&scale) {
            return None;
        }
        let second = reads.next();
        if let Some((_, other, ty)) = second {
            let (_, [row, displacement]) = binary_args(f, other, B::Ptradd)?;
            if ty != Type::I64 || row != addr || int_const(f, displacement)? != 8 {
                return None;
            }
        }
        Some(Self {
            address,
            single_load: second.is_none().then_some(load),
            base,
            stride: 1 << scale,
            last: None,
        })
    }
    // A reverse index costs a subtraction per lane. Advance both pointers
    // together so that every load has a constant displacement.
    fn reverse_pair(
        f: &Function,
        body: Block,
        iv: Value,
        invariant: impl Fn(Value) -> bool,
    ) -> Option<[Self; 2]> {
        let mut reads = f
            .block_insts(body)
            .iter()
            .filter_map(|&i| match *f.inst_data(i) {
                D::Load {
                    addr,
                    ty: Type::I64,
                    ..
                } => Some(addr),
                _ => None,
            });
        let mut next = || {
            let (address, [base, offset]) = binary_args(f, reads.next()?, B::Ptradd)?;
            let (_, [index, shift]) = binary_args(f, offset, B::Shl)?;
            if f.inst_block(address) != body || int_const(f, shift)? != 3 || !invariant(base) {
                return None;
            }
            let last = if index == iv {
                None
            } else {
                let (_, [last, counter]) = binary_args(f, index, B::Isub)?;
                if counter != iv || !invariant(last) {
                    return None;
                }
                Some(last)
            };
            Some(Self {
                address,
                single_load: None,
                base,
                stride: if last.is_some() { -8 } else { 8 },
                last,
            })
        };
        let pair = [next()?, next()?];
        (pair[0].address != pair[1].address && pair.iter().any(|s| s.last.is_some()))
            .then_some(pair)
    }

    fn start(self, f: &mut Function, block: Block) -> Value {
        let Some(last) = self.last else {
            return self.base;
        };
        let stride = integer(f, block, 8);
        let bytes = bin(f, block, B::Imul, last, stride);
        bin(f, block, B::Ptradd, self.base, bytes)
    }
}

const BODY_LIMIT: usize = 20;

struct Candidate {
    streams: [Option<Stream>; 2],
    header: Block,
    body: Block,
    pre_jump: Inst,
    iv: Value,
    sum: Value,
    start: Value,
    seed: Value,
    bound: Value,
    next_iv: Value,
    next_sum: Value,
    signed: bool,
    extras: Vec<(Value, Value, Value)>,
    affine: Option<(Inst, i64)>,
}
fn analyze(f: &Function, header: Block, arm64: bool) -> Option<Candidate> {
    let params = f.block_params(header);
    if !(2..=4).contains(&params.len()) || f.block_insts(header).len() != 2 {
        return None;
    }
    let (iv, sum) = (params[0], params[1]);
    if f.resolve(sum) != sum || !matches!(f.value_type(sum), Type::I32 | Type::I64) {
        return None;
    }
    let mut analysis = None;
    let CountedLoop {
        shape:
            TwoBlockLoop {
                body,
                pre,
                body_edge: 0,
                back,
                entry: pre_jump,
                ..
            },
        bound,
        signed,
        ..
    } = CountedLoop::find(f, &mut analysis, header)?
    else {
        return None;
    };
    let analysis = analysis.expect("CountedLoop::find computed the analyses");
    let dom = &analysis.dom;
    let bound = f.resolve(bound);
    if !invariant(f, dom, pre, bound) {
        return None;
    }
    let D::Jump { dest } = f.inst_data(pre_jump) else {
        unreachable!()
    };
    if int_const(f, dest.args[0]) != Some(0) || !invariant(f, dom, pre, dest.args[1]) {
        return None;
    }
    let (start, seed) = (f.resolve(dest.args[0]), f.resolve(dest.args[1]));
    let initial = dest.args.clone();
    let insts = f.block_insts(body);
    if insts.len() > BODY_LIMIT + 1 {
        return None;
    }
    let D::Jump { dest } = f.inst_data(back) else {
        unreachable!()
    };
    let (next_iv, next_sum) = (f.resolve(dest.args[0]), f.resolve(dest.args[1]));
    let mut extras = Vec::new();
    for (index, &param) in params.iter().enumerate().skip(2) {
        let seed = f.resolve(initial[index]);
        let next = f.resolve(dest.args[index]);
        let update = def(f, next)?;
        let D::Binary { op: B::Iadd, args } = *f.inst_data(update) else {
            return None;
        };
        let stride = if f.resolve(args[0]) == param {
            args[1]
        } else if f.resolve(args[1]) == param {
            args[0]
        } else {
            return None;
        };
        if f.resolve(param) != param
            || !matches!(f.value_type(param), Type::I32 | Type::I64)
            || f.inst_block(update) != body
            || !invariant(f, dom, pre, stride)
            || !invariant(f, dom, pre, seed)
        {
            return None;
        }
        extras.push((param, seed, next));
    }
    let reduction = def(f, next_sum)?;
    let D::Binary { op: B::Iadd, args } = *f.inst_data(reduction) else {
        return None;
    };
    if f.inst_block(reduction) != body {
        return None;
    }
    // An affine recurrence s'=k*s+x can be split into parity streams with
    // coefficient k*k. No term may otherwise depend on the carried sum.
    let carry = |v| {
        let v = f.resolve(v);
        if v == sum {
            return Some(None);
        }
        let i = def(f, v)?;
        let D::Binary { op: B::Imul, args } = *f.inst_data(i) else {
            return None;
        };
        let constant = if f.resolve(args[0]) == sum {
            args[1]
        } else if f.resolve(args[1]) == sum {
            args[0]
        } else {
            return None;
        };
        (f.inst_block(i) == body).then_some(())?;
        Some(Some((i, int_const(f, constant)?)))
    };
    let affine = match (carry(args[0]), carry(args[1])) {
        (Some(carry), None) | (None, Some(carry)) => carry,
        _ => return None,
    };
    let can_stream =
        arm64 && extras.is_empty() && affine.is_none() && f.value_type(iv) == Type::I64;
    let stream = if can_stream {
        Stream::find(f, body, iv).filter(|s| invariant(f, dom, pre, s.base))
    } else {
        None
    };
    // Discount the scaled address replaced by the cursor on the strided path.
    if insts.len() > BODY_LIMIT + usize::from(stream.is_some()) {
        return None;
    }
    let mut loads = 0;
    let mut local = FxHashSet::default();
    for &i in &insts[..insts.len() - 1] {
        match f.inst_data(i) {
            D::Iconst { ty, .. } if ty.is_int() => {}
            D::Binary {
                op:
                    B::Iadd
                    | B::Isub
                    | B::Imul
                    | B::And
                    | B::Or
                    | B::Xor
                    | B::Shl
                    | B::Ushr
                    | B::Sshr
                    | B::Ptradd,
                ..
            } => {}
            D::Binary {
                op: B::Umulhi | B::Smulhi,
                ..
            }
            | D::Icmp { .. }
            | D::Select { .. }
                if stream.is_some() => {}
            D::Convert {
                op: ConvertOp::Uext | ConvertOp::Sext | ConvertOp::Trunc,
                ty,
                ..
            } if ty.is_int() => {}
            D::Load { flags, ty, .. }
                if !flags.volatile
                    && (matches!(ty, Type::I32 | Type::I64)
                        || affine.is_some() && matches!(ty, Type::I8 | Type::I16)) =>
            {
                loads += 1;
            }
            _ => return None,
        }
        // An alias can leave its defining instruction in layout. Cloning it
        // under resolve(result) would overwrite the mapping for an invariant
        // or an earlier result and resurrect a dead computation.
        let &[result] = f.inst_results(i) else {
            return None;
        };
        let ty = f.value_type(result);
        if f.resolve(result) != result
            || !(word_or_pointer(ty) || stream.is_some() && ty == Type::I128)
        {
            return None;
        }
        let mut ok = true;
        f.inst_data(i).for_each_operand(|v| {
            let v = f.resolve(v);
            // The carried sum occurs only in its direct update or affine product;
            // its updated result cannot feed another operation in this body.
            if v == next_sum
                || v == sum && i != affine.map_or(reduction, |a| a.0)
                || affine.is_some_and(|a| v == f.first_result(a.0) && i != reduction)
                || !(params.contains(&v) || local.contains(&v) || invariant(f, dom, pre, v))
            {
                ok = false;
            }
        });
        if !ok {
            return None;
        }
        local.insert(f.resolve(f.first_result(i)));
    }
    if !(1..=2).contains(&loads) {
        return None;
    }
    // No body-defined value can bypass the tail's definitions on an exit.
    if uses_outside(f, |b| b == body, |v| local.contains(&v)) {
        return None;
    }
    let mut live = FxHashSet::from_iter([next_iv, next_sum]);
    live.extend(extras.iter().map(|e| e.2));
    for &i in insts[..insts.len() - 1].iter().rev() {
        for v in f.inst_results(i) {
            live.remove(&f.resolve(*v));
        }
        f.inst_data(i).for_each_operand(|v| {
            live.insert(f.resolve(v));
        });
        if live.len() > 16 {
            return None;
        }
    }
    let streams = if can_stream
        && stream.is_none()
        && loads == 2
        && let Some(pair) = Stream::reverse_pair(f, body, iv, |v| invariant(f, dom, pre, v))
    {
        pair.map(Some)
    } else {
        [stream, None]
    };
    Some(Candidate {
        streams,
        header,
        body,
        pre_jump,
        iv,
        sum,
        start,
        seed,
        bound,
        next_iv,
        next_sum,
        signed,
        extras,
        affine,
    })
}
fn transform(f: &mut Function, c: Candidate) {
    let iv_ty = f.value_type(c.iv);
    let sum_ty = f.value_type(c.sum);
    let squared = c.affine.map(|(_, coefficient)| {
        let i = f.insert_inst(
            InsertPoint::Before(c.pre_jump),
            D::iconst(sum_ty, coefficient.wrapping_mul(coefficient)),
        );
        f.first_result(i)
    });
    let group_header = f.create_block();
    let group_body = f.create_block();
    let combine = f.create_block();
    let iv = f.append_block_param(group_header, iv_ty);
    let width = if c.streams[0].is_some() { 4 } else { 2 };
    let mut lanes = [iv; 4];
    for lane in &mut lanes[..width] {
        *lane = f.append_block_param(group_header, sum_ty);
    }
    let streams = c
        .streams
        .map(|s| s.map(|s| (s, f.append_block_param(group_header, Type::Ptr))));
    let extra_params: Vec<_> = c
        .extras
        .iter()
        .map(|e| f.append_block_param(group_header, f.value_type(e.0)))
        .collect();
    let pre = f.inst_block(c.pre_jump);
    f.remove_inst(c.pre_jump);
    let cc = if c.signed { IntCC::Sge } else { IntCC::Uge };
    let (setup, enough) = if c.streams[1].is_some() {
        // Short inputs bypass both pointer setup and the lane reduction.
        // The rounded limit avoids computing a remaining count on each trip.
        let setup = f.create_block();
        let step = integer(f, pre, width as i64);
        let full = cmp(f, pre, cc, c.bound, step);
        branch(f, pre, full, setup, vec![], c.header, vec![c.start, c.seed]);
        let mask = integer(f, setup, -(width as i64));
        let limit = bin(f, setup, B::And, c.bound, mask);
        (setup, cmp(f, group_header, IntCC::Ult, iv, limit))
    } else {
        // Negative signed bounds take the untouched scalar tail.
        let remaining = bin(f, group_header, B::Isub, c.bound, iv);
        let step = emit(f, group_header, D::iconst(iv_ty, width as i64));
        (pre, cmp(f, group_header, cc, remaining, step))
    };
    f.append_inst(
        group_header,
        D::Brif {
            cond: enough,
            dests: Box::new([
                BlockCall {
                    cold: false,
                    block: group_body,
                    args: vec![],
                },
                BlockCall {
                    cold: false,
                    block: combine,
                    args: vec![],
                },
            ]),
        },
    );
    let originals = f.block_insts(c.body).to_vec();
    let mut next_iv = iv;
    let mut sums = lanes;
    let mut extra_values = extra_params.clone();
    for (index, lane) in sums[..width].iter_mut().enumerate() {
        let mut map = FxHashMap::from_iter([(c.iv, next_iv), (c.sum, *lane)]);
        map.extend(c.extras.iter().zip(&extra_values).map(|(e, &v)| (e.0, v)));
        for &i in &originals[..originals.len() - 1] {
            if let Some((s, cursor)) = streams.into_iter().flatten().find(|(s, _)| s.address == i) {
                // Keep each load in its original order. Only its address
                // changes, to the group pointer plus a constant displacement.
                let ptr = if index == 0 {
                    cursor
                } else {
                    let offset = integer(f, group_body, index as i64 * s.stride);
                    bin(f, group_body, B::Ptradd, cursor, offset)
                };
                map.insert(f.first_result(i), ptr);
            } else if c.affine.is_some_and(|a| a.0 == i) {
                let product = bin(f, group_body, B::Imul, *lane, squared.unwrap());
                map.insert(f.first_result(i), product);
            } else {
                clone_inst(f, InsertPoint::End(group_body), i, &mut map);
            }
        }
        next_iv = map[&c.next_iv];
        *lane = map[&c.next_sum];
        extra_values = c.extras.iter().map(|e| map[&e.2]).collect();
    }
    let mut back = Vec::with_capacity(f.block_params(group_header).len());
    back.push(next_iv);
    back.extend_from_slice(&sums[..width]);
    for (s, cursor) in streams.into_iter().flatten() {
        let bytes = integer(f, group_body, width as i64 * s.stride);
        back.push(bin(f, group_body, B::Ptradd, cursor, bytes));
    }
    back.extend(extra_values);
    jump(f, group_body, group_header, back);
    let mut sum = if let Some((_, coefficient)) = c.affine {
        let factor = emit(f, combine, D::iconst(sum_ty, coefficient));
        bin(f, combine, B::Imul, lanes[0], factor)
    } else {
        lanes[0]
    };
    for &lane in &lanes[1..width] {
        sum = bin(f, combine, B::Iadd, sum, lane);
    }
    let mut tail = vec![iv, sum];
    tail.extend(extra_params);
    jump(f, combine, c.header, tail);
    let zero = emit(f, setup, D::iconst(sum_ty, 0));
    // Put the seed in the odd stream: k*even+odd then equals the original
    // seed even when the paired loop executes zero times, for any k.
    let mut entry = if c.affine.is_some() {
        vec![c.start, zero, c.seed]
    } else {
        vec![c.start, c.seed, zero]
    };
    entry.resize(width + 1, zero);
    entry.extend(c.streams.into_iter().flatten().map(|s| s.start(f, setup)));
    entry.extend(c.extras.iter().map(|e| e.1));
    jump(f, setup, group_header, entry);
}

// A saturating product can still branch to a literal fallback here. Waiting
// for the normal select pass would let rotation hide the counted loop.
// Only consider branches that rejoin at the sum update. select_arms checks
// speculation safety and analyze checks the resulting loop as usual.
fn strided_choice(f: &Function, header: Block) -> Option<Block> {
    let (&[iv, sum], &[cmp, branch]) = (f.block_params(header), f.block_insts(header)) else {
        return None;
    };
    let test = crate::counted_loop::below(f, iv, cmp, branch)?;
    let body = test.dests[0].block;
    let D::Brif { dests, .. } = f.inst_data(*f.block_insts(body).last()?) else {
        return None;
    };
    if test.edge != 0 || f.value_type(iv) != Type::I64 || f.block_insts(body).len() > BODY_LIMIT {
        return None;
    }
    Stream::find(f, body, iv)?;
    // The branch becomes a literal and a select, costing one extra
    // instruction. The cursor replaces one address in the same body.
    for [choice, direct] in [[0, 1], [1, 0]] {
        let arm = dests[choice].block;
        let join = dests[direct].block;
        if let &[literal, jump] = f.block_insts(arm)
            && matches!(f.inst_data(literal), D::Iconst { .. })
            && matches!(f.inst_data(jump), D::Jump { dest } if dest.block == join)
            && f.block_insts(body).len() + f.block_insts(join).len() <= BODY_LIMIT
            && let &[term] = f.block_params(join)
            && let Some(&back) = f.block_insts(join).last()
            && let D::Jump { dest } = f.inst_data(back)
            && dest.block == header
            && crate::counted_loop::unit_step(f, dest.args[0], iv, join).is_some()
            && let Some((_, args)) = binary_args(f, dest.args[1], B::Iadd)
            && (args == [sum, term] || args == [term, sum])
        {
            return Some(body);
        }
    }
    None
}

fn run(f: &mut Function, arm64: bool) -> bool {
    // Variable location ranges cannot describe the extra accumulator. Skip debug
    // functions entirely rather than publishing misleading locations/ranges.
    if has_debug(f) || !f.debug_scopes.is_empty() {
        return false;
    }
    let mut changed = false;
    if arm64 {
        let choices: Vec<_> = f.blocks().filter_map(|b| strided_choice(f, b)).collect();
        if !choices.is_empty() && f.first_inst_loc().is_none() {
            changed = crate::select_arms::run_on(f, crate::VectorTarget::Aarch64Neon, &choices);
        }
    }
    let headers: Vec<_> = f.blocks().collect();
    for header in headers {
        if stride::unroll(f, header).is_some() {
            changed = true;
        } else if let Some(c) = analyze(f, header, arm64) {
            // Cloning would drop the loop's debugger locations. Calls and
            // locations elsewhere in the function do not affect the loop.
            if [c.header, c.body].iter().any(|&b| {
                f.block_insts(b).iter().any(|&i| {
                    f.inst_loc(i).is_some()
                        || matches!(f.inst_data(i), D::Call { .. } | D::CallIndirect { .. })
                })
            }) {
                continue;
            }
            if checked::unroll(f, &c).is_none() {
                transform(f, c);
            }
            changed = true;
        }
    }
    changed
}
