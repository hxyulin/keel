//! Alias-checked register tiles for complete square floating column reductions.
//! Every lane keeps its original row order; output is never read.
use crate::VectorTarget;
use crate::counted_loop::{Below, CountedLoop, below, unit_step};
use crate::ir_match::{binary_args, def, int_const};
use crate::loop_ir::{
    bin, branch_to as branch, cmp, edge, emit, has_debug, integer, jump_to as jump,
};
use crate::loop_matrix::{self, Guard, pair};
use keel_ir::fxhash::FxHashSet;
use keel_ir::{
    BinaryOp as B, Block, Function, Inst, InstData as D, IntCC, MemoryFlags, Signature, Type,
    Value, VectorBinaryOp, VectorType,
};

const MIN_DIMENSION: i64 = 128;
// Bounds both n*n*8 and all scalar/vector offsets without checked arithmetic.
const MAX_DIMENSION: i64 = 1 << 20;
const INSTRUCTION_LIMIT: usize = 64;

pub(crate) static LOOP_COLUMNS: crate::ModulePass = crate::ModulePass::scoped(
    "loop-column-reduce",
    "tile square floating column sums behind range and alias guards",
    |module, context| {
        if context.target == VectorTarget::Portable {
            return Some(false);
        }
        Some(loop_matrix::outline(
            module,
            context,
            "__keel_columns_",
            analyze,
            recipe,
            guard,
        ))
    },
)
.with_family(crate::PassFamily::Vectorize);
struct Plan {
    input: usize,
    output: usize,
    n: usize,
    ty: Type,
    read: MemoryFlags,
    write: MemoryFlags,
}
fn binary(f: &Function, v: Value, op: B, covered: &mut FxHashSet<Inst>) -> Option<[Value; 2]> {
    let (inst, args) = binary_args(f, v, op)?;
    covered.insert(inst);
    Some(args)
}
fn scaled(f: &Function, v: Value, bytes: u32, covered: &mut FxHashSet<Inst>) -> Option<Value> {
    let (inst, value) = loop_matrix::scaled(f, v, bytes)?;
    covered.insert(inst);
    Some(value)
}
fn analyze(original: &Function) -> Option<Plan> {
    if original.personality.is_some() || has_debug(original) || !original.debug_scopes.is_empty() {
        return None;
    }
    let f = loop_matrix::normalize(original, 3, INSTRUCTION_LIMIT)?;
    if f.blocks().count() != 7 {
        return None;
    }
    let entry = f.entry_block()?;
    let params = f.block_params(entry);
    if params.iter().any(|&v| f.resolve(v) != v) {
        return None;
    }
    let n = params.iter().position(|&v| f.value_type(v) == Type::I64)?;
    if params
        .iter()
        .filter(|&&v| f.value_type(v) == Type::Ptr)
        .count()
        != 2
    {
        return None;
    }
    let bound = params[n];
    let mut covered = FxHashSet::default();
    let &initial = f.block_insts(entry).last()?;
    let D::Jump { dest } = f.inst_data(initial) else {
        return None;
    };
    let outer = dest.block;
    let &[column] = f.block_params(outer) else {
        return None;
    };
    if f.value_type(column) != Type::I64
        || dest.args.len() != 1
        || int_const(&f, dest.args[0]) != Some(0)
    {
        return None;
    }
    covered.insert(initial);
    let (literals, &[test, branch]) = f.block_insts(outer).split_last_chunk::<2>()?;
    if !literals
        .iter()
        .all(|&i| matches!(f.inst_data(i), D::Iconst { .. }))
    {
        return None;
    }
    let Below {
        bound: compared,
        signed,
        edge,
        dests,
    } = below(&f, column, test, branch)?;
    if signed || f.resolve(compared) != bound || dests.iter().any(|d| !d.args.is_empty()) {
        return None;
    }
    let pre = dests[edge].block;
    let exit = dests[1 - edge].block;
    let &jump_inner = f.block_insts(pre).last()?;
    let D::Jump { dest: init } = f.inst_data(jump_inner) else {
        return None;
    };
    let inner = init.block;
    let mut analysis = None;
    let counted = CountedLoop::find(&f, &mut analysis, inner)?;
    if counted.signed || f.resolve(counted.bound) != bound || counted.shape.pre != pre {
        return None;
    }
    let analysis = analysis.as_ref()?;
    let body = counted.shape.body;
    let D::Brif { dests, .. } = f.inst_data(*f.block_insts(inner).last()?) else {
        return None;
    };
    let back = dests[1 - counted.shape.body_edge].block;
    let &[row, sum] = f.block_params(inner) else {
        return None;
    };
    let ty = f.value_type(sum);
    if !matches!(ty, Type::F32 | Type::F64)
        || init.args.len() != 2
        || int_const(&f, init.args[0]) != Some(0)
    {
        return None;
    }
    if !matches!(f.inst_data(def(&f,init.args[1])?),D::Fconst{ty:t,bits:0}if *t==ty) {
        return None;
    }
    let roles = [entry, outer, pre, exit, inner, body, back];
    if roles.into_iter().collect::<FxHashSet<_>>().len() != 7 {
        return None;
    }
    for (b, pred) in [(pre, outer), (exit, outer), (body, inner), (back, inner)] {
        if !f.block_params(b).is_empty() || analysis.cfg.preds(b) != [pred] {
            return None;
        }
    }
    let mut outer_preds = analysis.cfg.preds(outer).to_vec();
    outer_preds.sort();
    let mut expected = vec![entry, back];
    expected.sort();
    if outer_preds != expected {
        return None;
    }
    let D::Jump { dest: inner_back } = f.inst_data(counted.shape.back) else {
        return None;
    };
    let update = def(&f, inner_back.args[1])?;
    let D::Binary {
        op: B::Fadd,
        args: [acc, term],
    } = *f.inst_data(update)
    else {
        return None;
    };
    if f.resolve(acc) != sum || f.inst_block(update) != body {
        return None;
    }
    let load = def(&f, term)?;
    let D::Load {
        ty: load_ty,
        addr,
        flags: read,
    } = *f.inst_data(load)
    else {
        return None;
    };
    if load_ty != ty
        || f.inst_block(load) != body
        || read.volatile
        || !(read.notrap || read.trap_ub)
    {
        return None;
    }
    let bytes = ty.bytes()?;
    let [input, offset] = binary(&f, addr, B::Ptradd, &mut covered)?;
    let index = scaled(&f, offset, bytes, &mut covered)?;
    let indices = binary(&f, index, B::Iadd, &mut covered)?;
    let product = if indices[0] == column {
        indices[1]
    } else if indices[1] == column {
        indices[0]
    } else {
        return None;
    };
    if !pair(binary(&f, product, B::Imul, &mut covered)?, row, bound) {
        return None;
    }
    let stores: Vec<_> = f
        .block_insts(back)
        .iter()
        .copied()
        .filter(|&i| matches!(f.inst_data(i), D::Store { .. }))
        .collect();
    let &[store] = stores.as_slice() else {
        return None;
    };
    let D::Store {
        value,
        addr,
        flags: write,
    } = *f.inst_data(store)
    else {
        return None;
    };
    if f.resolve(value) != sum || write.volatile || !(write.notrap || write.trap_ub) {
        return None;
    }
    let [output, offset] = binary(&f, addr, B::Ptradd, &mut covered)?;
    if scaled(&f, offset, bytes, &mut covered)? != column || input == output {
        return None;
    }
    let input = params
        .iter()
        .position(|&v| v == input && f.value_type(v) == Type::Ptr)?;
    let output = params
        .iter()
        .position(|&v| v == output && f.value_type(v) == Type::Ptr)?;
    let &outer_back = f.block_insts(back).last()?;
    let D::Jump { dest } = f.inst_data(outer_back) else {
        return None;
    };
    if dest.block != outer || dest.args.len() != 1 {
        return None;
    }
    covered.insert(unit_step(&f, dest.args[0], column, back)?);
    let &ret = f.block_insts(exit).last()?;
    if !matches!(f.inst_data(ret),D::Return{args}if args.is_empty()) {
        return None;
    }
    covered.extend([
        test,
        branch,
        jump_inner,
        counted.shape.back,
        counted.step,
        update,
        load,
        store,
        outer_back,
        ret,
    ]);
    covered.extend(f.block_insts(inner));
    if f.layout_insts().any(|(_, i)| {
        !covered.contains(&i) && !matches!(f.inst_data(i), D::Iconst { .. } | D::Fconst { .. })
    }) {
        return None;
    }
    Some(Plan {
        input,
        output,
        n,
        ty,
        read,
        write,
    })
}
fn address(f: &mut Function, b: Block, base: Value, index: Value, bytes: Value) -> Value {
    let offset = bin(f, b, B::Imul, index, bytes);
    bin(f, b, B::Ptradd, base, offset)
}
fn guard(f: &mut Function, helper: &Function, p: &Plan) {
    let guard = Guard::new(f, p.n, MIN_DIMENSION..=MAX_DIMENSION, false);
    let (alias, n) = (guard.alias, guard.args[p.n]);
    let bytes = integer(f, alias, i64::from(p.ty.bytes().expect("float size")));
    let square = bin(f, alias, B::Imul, n, n);
    let length = bin(f, alias, B::Imul, square, bytes);
    let out_length = bin(f, alias, B::Imul, n, bytes);
    guard.call_if_disjoint(f, helper, [(p.input, length), (p.output, out_length)]);
}
fn recipe(sig: &Signature, name: &str, p: &Plan) -> Function {
    let mut f = loop_matrix::helper(sig.clone(), name);
    let [
        entry,
        tile,
        row,
        body,
        store,
        tail,
        scalar_row,
        scalar_body,
        scalar_store,
        exit,
    ] = std::array::from_fn(|_| f.create_block());
    let args: Vec<_> = f
        .sig
        .params
        .clone()
        .iter()
        .map(|p| f.append_block_param(entry, p.ty))
        .collect();
    let (input, output, n) = (args[p.input], args[p.output], args[p.n]);
    let shape = if p.ty == Type::F32 {
        VectorType::F32x4
    } else {
        VectorType::F64x2
    };
    let vt = Type::Vector(shape);
    let width = i64::from(shape.lanes()) * 4;
    let zero = integer(&mut f, entry, 0);
    let one = integer(&mut f, entry, 1);
    let bytes = integer(&mut f, entry, i64::from(p.ty.bytes().expect("float size")));
    let step = integer(&mut f, entry, width);
    let stride = bin(&mut f, entry, B::Imul, n, bytes);
    let scalar_zero = emit(&mut f, entry, D::Fconst { ty: p.ty, bits: 0 });
    let vector_zero = emit(
        &mut f,
        entry,
        D::VectorSplat {
            ty: vt,
            arg: scalar_zero,
        },
    );
    let reduce = |f: &mut Function,
                  [row, body, store, next]: [Block; 4],
                  [column, target, step]: [Value; 3],
                  ty: Type| {
        let vector = ty == vt;
        let count = if vector { 4 } else { 1 };
        let r = f.append_block_param(row, Type::I64);
        let pointer = f.append_block_param(row, Type::Ptr);
        let sums: Vec<_> = (0..count).map(|_| f.append_block_param(row, ty)).collect();
        let more = cmp(f, row, IntCC::Ult, r, n);
        branch(f, row, more, edge(body, &[]), edge(store, &[]));

        let address = |f: &mut Function, block, base, i| {
            if vector {
                let delta = integer(f, block, (i * 16) as i64);
                bin(f, block, B::Ptradd, base, delta)
            } else {
                base
            }
        };
        let flags = |mut flags: MemoryFlags| {
            if vector {
                flags.align = flags.align.min(16);
            }
            flags
        };
        let totals: Vec<_> = sums
            .iter()
            .enumerate()
            .map(|(i, &sum)| {
                let addr = address(f, body, pointer, i);
                let value = emit(
                    f,
                    body,
                    D::Load {
                        ty,
                        addr,
                        flags: flags(p.read),
                    },
                );
                if vector {
                    emit(
                        f,
                        body,
                        D::VectorBinary {
                            op: VectorBinaryOp::Fadd,
                            args: [sum, value],
                        },
                    )
                } else {
                    bin(f, body, B::Fadd, sum, value)
                }
            })
            .collect();
        let next_r = bin(f, body, B::Iadd, r, one);
        let next_ptr = bin(f, body, B::Ptradd, pointer, stride);
        let mut back = vec![next_r, next_ptr];
        back.extend(totals);
        jump(f, body, edge(row, &back));

        for (i, value) in sums.into_iter().enumerate() {
            let addr = address(f, store, target, i);
            f.append_inst(
                store,
                D::Store {
                    value,
                    addr,
                    flags: flags(p.write),
                },
            );
        }
        let next_col = bin(f, store, B::Iadd, column, step);
        jump(f, store, edge(next, &[next_col]));
    };
    jump(&mut f, entry, edge(tile, &[zero]));
    let col = f.append_block_param(tile, Type::I64);
    let remaining = bin(&mut f, tile, B::Isub, n, col);
    let enough = cmp(&mut f, tile, IntCC::Uge, remaining, step);
    let start = address(&mut f, tile, input, col, bytes);
    let target = address(&mut f, tile, output, col, bytes);
    branch(
        &mut f,
        tile,
        enough,
        edge(
            row,
            &[
                zero,
                start,
                vector_zero,
                vector_zero,
                vector_zero,
                vector_zero,
            ],
        ),
        edge(tail, &[col]),
    );
    reduce(&mut f, [row, body, store, tile], [col, target, step], vt);
    let c = f.append_block_param(tail, Type::I64);
    let more = cmp(&mut f, tail, IntCC::Ult, c, n);
    let start = address(&mut f, tail, input, c, bytes);
    let target = address(&mut f, tail, output, c, bytes);
    branch(
        &mut f,
        tail,
        more,
        edge(scalar_row, &[zero, start, scalar_zero]),
        edge(exit, &[]),
    );
    reduce(
        &mut f,
        [scalar_row, scalar_body, scalar_store, tail],
        [c, target, one],
        p.ty,
    );
    f.append_inst(exit, D::Return { args: vec![] });
    f
}
