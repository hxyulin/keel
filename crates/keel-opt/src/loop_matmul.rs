//! Four-column i32 square matrix tiling behind range and alias guards.
//! The original graph is the fallback. Recognition consumes the complete
//! normalized graph; no unmatched operation is removed or speculated.
use crate::VectorTarget;
use crate::counted_loop::{Below, below, unit_step};
use crate::ir_match::{at_most, binary_args as binary, def, int_const};
use crate::loop_ir::{
    bin, branch_to as branch, cmp, edge, emit, iconst as constant, jump_to as jump,
};
use crate::loop_matrix::{self, Guard, pair};
use keel_ir::dominators::DominatorTree;
use keel_ir::fxhash::FxHashSet;
use keel_ir::{
    BinaryOp as B, Block, ConvertOp, Function, Inst, InstData as D, IntCC, MemoryFlags, Signature,
    Type, Value, VectorBinaryOp as V, VectorType,
};

const INSTRUCTION_LIMIT: usize = 96;
const DIMENSION_LIMIT: i64 = 46340;

pub(crate) static LOOP_MATMUL: crate::ModulePass = crate::ModulePass::scoped(
    "loop-matmul",
    "tile bounded square i32 matrix products with checked alias fallback",
    |module, context| {
        if context.target != VectorTarget::Aarch64Neon {
            return Some(false);
        }
        Some(loop_matrix::outline(
            module,
            context,
            "__keel_matmul_",
            analyze,
            recipe,
            guard,
        ))
    },
)
.with_family(crate::PassFamily::Vectorize);
struct Plan {
    a: usize,
    b: usize,
    c: usize,
    n: usize,
}
#[derive(Clone)]
struct Header {
    block: Block,
    iv: Value,
    body: Block,
    exit: Block,
    pre: Block,
    back: Block,
    bound: Value,
    seed: Vec<Value>,
    next: Vec<Value>,
    instructions: Vec<Inst>,
}
fn header(
    f: &Function,
    block: Block,
    dom: &DominatorTree,
    cfg: &keel_ir::dominators::ControlFlowGraph,
) -> Option<Header> {
    let params = f.block_params(block);
    if !(1..=2).contains(&params.len())
        || params.iter().any(|&v| f.resolve(v) != v)
        || f.value_type(params[0]) != Type::I32
    {
        return None;
    }
    let &[test, branch] = f.block_insts(block) else {
        return None;
    };
    let iv = params[0];
    let Below {
        bound, edge, dests, ..
    } = below(f, iv, test, branch)?;
    if dests.iter().any(|d| !d.args.is_empty()) {
        return None;
    }
    let preds = cfg.preds(block);
    if preds.len() != 2 {
        return None;
    }
    let back = *preds.iter().find(|&&b| dom.dominates(block, b))?;
    let pre = *preds.iter().find(|&&b| !dom.dominates(block, b))?;
    let back_inst = *f.block_insts(back).last()?;
    let pre_inst = *f.block_insts(pre).last()?;
    let D::Jump { dest: back_edge } = f.inst_data(back_inst) else {
        return None;
    };
    let D::Jump { dest: entry } = f.inst_data(pre_inst) else {
        return None;
    };
    if back_edge.block != block || entry.block != block || int_const(f, entry.args[0]) != Some(0) {
        return None;
    }
    let step = unit_step(f, back_edge.args[0], iv, back)?;
    Some(Header {
        block,
        iv,
        body: dests[edge].block,
        exit: dests[1 - edge].block,
        pre,
        back,
        bound: f.resolve(bound),
        seed: entry.args.iter().map(|&v| f.resolve(v)).collect(),
        next: back_edge.args.iter().map(|&v| f.resolve(v)).collect(),
        instructions: vec![test, branch, back_inst, pre_inst, step],
    })
}
fn address(
    f: &Function,
    value: Value,
    row: Value,
    col: Value,
    n: Value,
    covered: &mut FxHashSet<Inst>,
) -> Option<Value> {
    let (pointer, [base, offset]) = binary(f, value, B::Ptradd)?;
    let (scale, wide) = loop_matrix::scaled(f, offset, 4)?;
    let extend = def(f, wide)?;
    let D::Convert {
        op: ConvertOp::Sext | ConvertOp::Uext,
        ty: Type::I64,
        arg,
    } = *f.inst_data(extend)
    else {
        return None;
    };
    if f.value_type(arg) != Type::I32 {
        return None;
    }
    let (add, terms) = binary(f, arg, B::Iadd)?;
    for (scaled, column) in [(terms[0], terms[1]), (terms[1], terms[0])] {
        if column != col {
            continue;
        }
        if let Some((multiply, operands)) = binary(f, scaled, B::Imul)
            && pair(operands, row, n)
        {
            covered.extend([pointer, scale, extend, add, multiply]);
            return Some(base);
        }
    }
    None
}
fn analyze(original: &Function) -> Option<Plan> {
    if original
        .sig
        .params
        .iter()
        .filter(|p| p.ty == Type::Ptr)
        .count()
        != 3
        || original
            .sig
            .params
            .iter()
            .filter(|p| p.ty == Type::I32)
            .count()
            != 1
        || !at_most(original.blocks(), 16)
    {
        return None;
    }
    let f = loop_matrix::normalize(original, 4, INSTRUCTION_LIMIT)?;
    let entry = f.entry_block()?;
    let params = f.block_params(entry);
    if params.iter().any(|&v| f.resolve(v) != v) {
        return None;
    }
    let analysis = crate::analysis::get(&f);
    let mut headers: Vec<_> = f
        .blocks()
        .filter_map(|b| header(&f, b, &analysis.dom, &analysis.cfg))
        .collect();
    let outer = headers.iter().position(|h| h.pre == entry)?;
    let outer = headers.remove(outer);
    let middle = headers.iter().position(|h| h.pre == outer.body)?;
    let middle = headers.remove(middle);
    let inner = headers.iter().find(|h| h.pre == middle.body)?;
    if !headers.iter().all(|h| h.block == inner.block)
        || f.block_params(outer.block).len() != 1
        || f.block_params(middle.block).len() != 1
        || f.block_params(inner.block).len() != 2
        || inner.body != inner.back
        || middle.exit != outer.back
        || inner.exit != middle.back
        || outer.bound != middle.bound
        || outer.bound != inner.bound
        || int_const(&f, inner.seed[1]) != Some(0)
    {
        return None;
    }
    let n = params
        .iter()
        .position(|&v| v == outer.bound && f.value_type(v) == Type::I32)?;
    let roles = [
        entry,
        outer.block,
        outer.body,
        outer.exit,
        outer.back,
        middle.block,
        middle.body,
        middle.back,
        inner.block,
        inner.body,
    ];
    if roles.into_iter().collect::<FxHashSet<_>>().len() != 10 || f.blocks().count() != 10 {
        return None;
    }
    for (block, predecessor) in [
        (outer.body, outer.block),
        (outer.exit, outer.block),
        (outer.back, middle.block),
        (middle.body, middle.block),
        (middle.back, inner.block),
        (inner.body, inner.block),
    ] {
        if !f.block_params(block).is_empty() || analysis.cfg.preds(block) != [predecessor] {
            return None;
        }
    }
    let mut covered: FxHashSet<_> = outer
        .instructions
        .iter()
        .chain(&middle.instructions)
        .chain(&inner.instructions)
        .copied()
        .collect();
    let sum = f.block_params(inner.block)[1];
    if f.value_type(sum) != Type::I32 {
        return None;
    }
    let (update, operands) = binary(&f, inner.next[1], B::Iadd)?;
    let term = if operands[0] == sum {
        operands[1]
    } else if operands[1] == sum {
        operands[0]
    } else {
        return None;
    };
    let (multiply, inputs) = binary(&f, term, B::Imul)?;
    let [left, right] = inputs.map(|v| def(&f, v));
    let (left, right) = (left?, right?);
    let load = |i| match *f.inst_data(i) {
        D::Load {
            ty: Type::I32,
            addr,
            flags,
        } if !flags.volatile
            && (flags.notrap || flags.trap_ub)
            && f.inst_block(i) == inner.body =>
        {
            Some(addr)
        }
        _ => None,
    };
    let (left_addr, right_addr) = (load(left)?, load(right)?);
    let read_roles = [(left_addr, right_addr), (right_addr, left_addr)]
        .into_iter()
        .find_map(|(a, b)| {
            let mut tentative = covered.clone();
            let a = address(&f, a, outer.iv, inner.iv, outer.bound, &mut tentative)?;
            let b = address(&f, b, inner.iv, middle.iv, outer.bound, &mut tentative)?;
            covered = tentative;
            Some((a, b))
        })?;
    let store = f
        .block_insts(inner.exit)
        .iter()
        .copied()
        .find(|&i| matches!(f.inst_data(i), D::Store { .. }))?;
    let D::Store { value, addr, flags } = *f.inst_data(store) else {
        unreachable!()
    };
    if f.resolve(value) != sum || flags.volatile || !(flags.notrap || flags.trap_ub) {
        return None;
    }
    let output = address(&f, addr, outer.iv, middle.iv, outer.bound, &mut covered)?;
    if output == read_roles.0 || output == read_roles.1 {
        return None;
    }
    let a = params
        .iter()
        .position(|&v| v == read_roles.0 && f.value_type(v) == Type::Ptr)?;
    let b = params
        .iter()
        .position(|&v| v == read_roles.1 && f.value_type(v) == Type::Ptr)?;
    let c = params
        .iter()
        .position(|&v| v == output && f.value_type(v) == Type::Ptr)?;
    covered.extend([update, multiply, left, right, store]);
    let ret = *f.block_insts(outer.exit).last()?;
    if !matches!(f.inst_data(ret), D::Return { args } if args.is_empty()) {
        return None;
    }
    covered.insert(ret);
    if f.layout_insts().any(|(_, i)| {
        !covered.contains(&i)
            && !matches!(
                f.inst_data(i),
                D::Iconst {
                    ty: Type::I32 | Type::I64,
                    ..
                }
            )
    }) {
        return None;
    }
    Some(Plan { a, b, c, n })
}

fn params<const N: usize>(f: &mut Function, block: Block, types: [Type; N]) -> [Value; N] {
    types.map(|ty| f.append_block_param(block, ty))
}
fn recipe(sig: &Signature, name: &str, plan: &Plan) -> Function {
    let mut sig = sig.clone();
    for param in &mut sig.params {
        param.ext = keel_ir::ArgExt::None;
    }
    let mut f = loop_matrix::helper(sig, name);
    let [
        entry,
        setup,
        row,
        start_col,
        col,
        vector_k,
        vector_body,
        vector_store,
        tail,
        scalar_k,
        scalar_body,
        scalar_store,
        next_row,
        exit,
    ] = std::array::from_fn(|_| f.create_block());
    let args: Vec<_> = f
        .sig
        .params
        .clone()
        .into_iter()
        .map(|p| f.append_block_param(entry, p.ty))
        .collect();
    let (a, b, c, n) = (args[plan.a], args[plan.b], args[plan.c], args[plan.n]);
    let zero32 = constant(&mut f, entry, Type::I32, 0);
    let positive = cmp(&mut f, entry, IntCC::Sgt, n, zero32);
    branch(&mut f, entry, positive, edge(setup, &[]), edge(exit, &[]));
    let n64 = emit(
        &mut f,
        setup,
        D::Convert {
            op: ConvertOp::Uext,
            ty: Type::I64,
            arg: n,
        },
    );
    let two = constant(&mut f, setup, Type::I64, 2);
    let stride = bin(&mut f, setup, B::Shl, n64, two);
    let four = constant(&mut f, setup, Type::I64, 4);
    let sixteen = constant(&mut f, setup, Type::I64, 16);
    let one = constant(&mut f, setup, Type::I64, 1);
    let zero = constant(&mut f, setup, Type::I64, 0);
    let vector_ty = Type::Vector(VectorType::I32x4);
    let zero_vec = emit(
        &mut f,
        setup,
        D::VectorSplat {
            ty: vector_ty,
            arg: zero32,
        },
    );
    jump(&mut f, setup, edge(row, &[a, c, n64]));
    let [a_row, c_row, rows] = params(&mut f, row, [Type::Ptr, Type::Ptr, Type::I64]);
    let more = cmp(&mut f, row, IntCC::Ne, rows, zero);
    branch(&mut f, row, more, edge(start_col, &[]), edge(exit, &[]));
    jump(&mut f, start_col, edge(col, &[zero, b, c_row]));
    let [j, b_col, c_col] = params(&mut f, col, [Type::I64, Type::Ptr, Type::Ptr]);
    let remaining = bin(&mut f, col, B::Isub, n64, j);
    let full = cmp(&mut f, col, IntCC::Uge, remaining, four);
    branch(
        &mut f,
        col,
        full,
        edge(vector_k, &[n64, a_row, b_col, zero_vec]),
        edge(tail, &[j, b_col, c_col]),
    );
    let flags = MemoryFlags {
        trap_ub: true,
        ..Default::default()
    };
    let emit_columns = |f: &mut Function,
                        [header, body, store, next]: [Block; 4],
                        [j, b_col, c_col]: [Value; 3],
                        [columns, bytes]: [Value; 2],
                        ty: Type| {
        let [left, ap, bp, acc] = params(f, header, [Type::I64, Type::Ptr, Type::Ptr, ty]);
        let more = cmp(f, header, IntCC::Ne, left, zero);
        branch(f, header, more, edge(body, &[]), edge(store, &[]));
        let [av, bv] = [(Type::I32, ap), (ty, bp)]
            .map(|(ty, addr)| emit(f, body, D::Load { ty, addr, flags }));
        let acc_next = if ty.is_vector() {
            let av = emit(f, body, D::VectorSplat { ty, arg: av });
            let product = emit(
                f,
                body,
                D::VectorBinary {
                    op: V::Imul,
                    args: [av, bv],
                },
            );
            emit(
                f,
                body,
                D::VectorBinary {
                    op: V::Iadd,
                    args: [acc, product],
                },
            )
        } else {
            let product = bin(f, body, B::Imul, av, bv);
            bin(f, body, B::Iadd, acc, product)
        };
        let ap_next = bin(f, body, B::Ptradd, ap, four);
        let bp_next = bin(f, body, B::Ptradd, bp, stride);
        let left_next = bin(f, body, B::Isub, left, one);
        jump(
            f,
            body,
            edge(header, &[left_next, ap_next, bp_next, acc_next]),
        );
        f.append_inst(
            store,
            D::Store {
                value: acc,
                addr: c_col,
                flags,
            },
        );
        let j_next = bin(f, store, B::Iadd, j, columns);
        let b_next = bin(f, store, B::Ptradd, b_col, bytes);
        let c_next = bin(f, store, B::Ptradd, c_col, bytes);
        jump(f, store, edge(next, &[j_next, b_next, c_next]));
    };
    emit_columns(
        &mut f,
        [vector_k, vector_body, vector_store, col],
        [j, b_col, c_col],
        [four, sixteen],
        vector_ty,
    );
    let [j, b_col, c_col] = params(&mut f, tail, [Type::I64, Type::Ptr, Type::Ptr]);
    let more = cmp(&mut f, tail, IntCC::Ult, j, n64);
    branch(
        &mut f,
        tail,
        more,
        edge(scalar_k, &[n64, a_row, b_col, zero32]),
        edge(next_row, &[]),
    );
    emit_columns(
        &mut f,
        [scalar_k, scalar_body, scalar_store, tail],
        [j, b_col, c_col],
        [one, four],
        Type::I32,
    );
    let a_next = bin(&mut f, next_row, B::Ptradd, a_row, stride);
    let c_next = bin(&mut f, next_row, B::Ptradd, c_row, stride);
    let rows_next = bin(&mut f, next_row, B::Isub, rows, one);
    jump(&mut f, next_row, edge(row, &[a_next, c_next, rows_next]));
    f.append_inst(exit, D::Return { args: vec![] });
    f
}

fn guard(f: &mut Function, helper: &Function, plan: &Plan) {
    let guard = Guard::new(f, plan.n, 4..=DIMENSION_LIMIT, true);
    let alias = guard.alias;
    let n = emit(
        f,
        alias,
        D::Convert {
            op: ConvertOp::Uext,
            ty: Type::I64,
            arg: guard.args[plan.n],
        },
    );
    let square = bin(f, alias, B::Imul, n, n);
    let two = constant(f, alias, Type::I64, 2);
    let bytes = bin(f, alias, B::Shl, square, two);
    guard.call_if_disjoint(f, helper, [plan.a, plan.b, plan.c].map(|i| (i, bytes)));
}
