//! Conservative fixed-width loop vectorization with a scalar fallback.
//!
//! Recognizes unit-stride, two-block counted loops with invariant starts, one store,
//! a uniform element type and no carried values except the induction variable.
//! The separate loop-reduce passes handle read-only wrapping integer sums.
//! Runtime range checks permit identical or disjoint streams, rejecting partial
//! overlap. The original loop handles short inputs, aliasing, and the tail.
use crate::counted_loop::{CountedLoop, TwoBlockLoop, forward_entry, invariant};
use crate::ir_match::{at_most, def, int_bits, int_const};
use crate::loop_ir::{bin, branch, cmp, emit, iconst, jump};
use crate::scratch::Scratch;
use keel_ir::dominators::DominatorTree;
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{
    BinaryOp as B, Block, BlockCall, ConvertOp, EntityRef, Function, Inst, InstData as D, IntCC,
    Type, Value, ValueDef, VectorBinaryOp as V, VectorType,
};
use std::collections::BTreeMap;
mod copy;
pub(crate) use copy::LOOP_COPY;
mod narrow;
mod region;
mod scan;
mod word_compare;

const WORD_BYTES: i64 = 8;
/// Distinct addresses that a loop steps through. `loop-jam` makes loops with one
/// output and four inputs.
const MAX_STREAMS: usize = 5;

fn word_advance(f: &Function, next: Value, base: Value) -> Option<Inst> {
    let inst = def(f, next)?;
    match *f.inst_data(inst) {
        D::Binary {
            op: B::Ptradd,
            args,
        } if f.resolve(args[0]) == base && int_const(f, args[1]) == Some(WORD_BYTES) => Some(inst),
        _ => None,
    }
}
pub(crate) use word_compare::LOOP_UNROLL_WORDS;

/// Packed 128-bit capabilities used for vectorization profitability. Portable
/// uses the intersection of the two supported targets, not scalar fallbacks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VectorTarget {
    #[default]
    Portable,
    Aarch64Neon,
    X86Sse2,
}
impl VectorTarget {
    fn binary(self, op: B, ty: Type) -> Option<V> {
        let neon = self == Self::Aarch64Neon;
        let supported = match op {
            B::Imul => ty == Type::I16 || neon && matches!(ty, Type::I8 | Type::I32),
            B::Shl | B::Ushr | B::Sshr => neon && ty == Type::I32,
            B::Iadd | B::Isub | B::And | B::Or | B::Xor | B::Fadd | B::Fsub | B::Fmul | B::Fdiv => {
                true
            }
            _ => false,
        };
        if supported { V::from_scalar(op) } else { None }
    }
}
pub(crate) static LOOP_VECTORIZE: crate::BuiltinPass = crate::BuiltinPass::serial(
    "loop-vectorize",
    "vectorize contiguous counted loops with runtime alias checks and scalar tails",
    |f, context| run(f, *context),
    crate::PassFamily::Vectorize,
);

pub(crate) static LOOP_REDUCE: crate::BuiltinPass = crate::BuiltinPass::serial(
    "loop-reduce",
    "unrolled read-only wrapping i32/i64 sum loops with independent vector accumulators",
    |f, context| {
        let changed = run_candidates_with_context(f, *context, true, false);
        // Conditional normalization and every other recipe retain 128-bit policy.
        let changed = normalize_conditional_loop(f, context.target, false) || changed;
        region::run(f, context.target, false) || changed
    },
    crate::PassFamily::Vectorize,
);

/// Up to four independent read-only recurrences of a common lane width.
pub(crate) static LOOP_REDUCE_MULTI: crate::BuiltinPass = crate::BuiltinPass::serial(
    "loop-reduce-multi",
    "vectorize bounded same-width independent integer sum recurrences",
    |f, context| {
        let target = context.target;
        let changed = run_extended(f, target, true, true);
        normalize_conditional_loop(f, target, true) || changed
    },
    crate::PassFamily::Vectorize,
);

pub(crate) static FAST_LOOP_REDUCE: crate::BuiltinPass = crate::BuiltinPass::serial(
    "fast-loop-reduce",
    "bounded small-function single-stream integer sum vectorization",
    |f, context| {
        // Bound eligibility work before constructing CFG/dominators. Large
        // functions stay on Fast's local-only path. These limits apply before
        // any transformation, not to the scalar loop retained after unrolling.
        if !at_most(f.layout_insts(), 256) || !at_most(f.blocks(), 16) {
            return false;
        }
        run_candidates_with_budget(f, context.target, true, true)
    },
    crate::PassFamily::Vectorize,
);

struct Candidate {
    header: Block,
    body: Block,
    pre: Block,
    iv: Value,
    start: Value,
    bound: Value,
    signed: bool,
    output: Output,
    shape: VectorType,
    // Original scalar stream address -> invariant base pointer.
    addresses: FxHashMap<Value, Value>,
    vectors: FxHashSet<Value>,
    offsets: FxHashMap<Value, Value>,
    /// Literal element offsets of scalar stream addresses.
    displacements: FxHashMap<Value, i64>,
    /// Invariant instructions of the body, operands first. `transform` moves
    /// them to the preheader.
    hoisted: Vec<Inst>,
    casts: FxHashMap<Value, NarrowRoundTrip>,
    extra_sums: Vec<Reduction>,
    // All streams use this scalar memory width. Accumulator lanes may be wider.
    stream_bytes: u32,
    widening_inputs: FxHashMap<Value, (Value, ConvertOp)>,
    // Each expression keeps its scalar ring; only explicit extensions widen.
    widths: FxHashMap<Value, VectorType>,
    divisions: FxHashMap<Value, NarrowDivision>,
    predicates: FxHashMap<Value, Value>,
}
#[derive(Clone, Copy)]
struct NarrowDivision {
    multiplier: i64,
    shift: i64,
    negative: bool,
    signed_product: bool,
}

// For |n| <= 2^(bits-1), choose a reciprocal whose rounding error is less
// than 1/d. Then floor(n*m/2^shift) is exactly floor(n/d), including the
// largest numerator and remainders immediately below a multiple of d.
fn narrow_division(f: &Function, numerator: Value, divisor: Value) -> Option<NarrowDivision> {
    if f.value_type(numerator) != Type::I32 {
        return None;
    }
    let D::Convert {
        op: ConvertOp::Sext,
        arg,
        ..
    } = *f.inst_data(def(f, numerator)?)
    else {
        return None;
    };
    let bits = match f.value_type(arg) {
        Type::I8 => 8,
        Type::I16 => 16,
        _ => return None,
    };
    let divisor = int_const(f, divisor)?;
    let d = divisor.unsigned_abs();
    if !(2..=32768).contains(&d) {
        return None;
    }
    let maximum = 1u64 << (bits - 1);
    for shift in bits..32 {
        let power = 1u64 << shift;
        let multiplier = power.div_ceil(d);
        let error = multiplier * d - power;
        if maximum * error < power && maximum * multiplier <= u64::from(u32::MAX) {
            return Some(NarrowDivision {
                multiplier: multiplier as i64,
                shift: i64::from(shift),
                negative: divisor < 0,
                signed_product: error != 0 && maximum * multiplier <= i32::MAX as u64,
            });
        }
    }
    None
}

struct Reduction {
    accumulator: Value,
    initial: Value,
    update: Value,
    value: Value,
}
#[derive(Clone, Copy)]
struct NarrowRoundTrip {
    input: Value,
    bits: u32,
    signed: bool,
}
#[derive(Clone, Copy)]
enum Output {
    Store(Inst),
    Sum {
        accumulator: Value,
        initial: Value,
        update: Value,
    },
}
// Accepted headers contain only integer literals before their compare/branch.
// transform() moves these definitions to the preheader before creating guards.
fn header_literal(f: &Function, header: Block, v: Value) -> bool {
    def(f, v)
        .is_some_and(|i| f.inst_block(i) == header && matches!(f.inst_data(i), D::Iconst { .. }))
}
/// What a stream index adds to the induction variable.
#[derive(Default, PartialEq)]
struct IndexOffset {
    value: Option<Value>,
    literal: i64,
}
struct Analyze<'a> {
    f: &'a Function,
    dom: &'a DominatorTree,
    c: Candidate,
    target: VectorTarget,
    allowed: FxHashSet<Inst>,
    affine: bool,
    casts: bool,
    conditional: bool,
}
impl Analyze<'_> {
    fn invariant(&self, v: Value) -> bool {
        invariant(self.f, self.dom, self.c.pre, v) || header_literal(self.f, self.c.header, v)
    }
    /// Accept an invariant base pointer. GCM leaves symbol and stack addresses
    /// and constant pointer offsets in the body, next to their uses.
    fn base(&mut self, v: Value) -> Option<()> {
        if self.invariant(v) {
            return Some(());
        }
        let i = def(self.f, v)?;
        match *self.f.inst_data(i) {
            D::SymbolAddr { .. } | D::StackAddr { .. } => {}
            D::Binary {
                op: B::Ptradd,
                args: [base, offset],
            } if int_const(self.f, offset).is_some() => {
                // Constant offsets are combined, so look through only one.
                if !self.invariant(base) {
                    let base = def(self.f, base)?;
                    if !matches!(
                        self.f.inst_data(base),
                        D::SymbolAddr { .. } | D::StackAddr { .. }
                    ) {
                        return None;
                    }
                    self.hoist(base)?;
                }
                if !self.invariant(offset) {
                    self.hoist(def(self.f, offset)?)?;
                }
            }
            _ => return None,
        }
        self.hoist(i)
    }
    fn hoist(&mut self, i: Inst) -> Option<()> {
        if self.f.inst_block(i) != self.c.body {
            return None;
        }
        if !self.c.hoisted.contains(&i) {
            self.c.hoisted.push(i);
            self.allowed.insert(i);
        }
        Some(())
    }
    fn index(&mut self, v: Value) -> Option<IndexOffset> {
        let v = self.f.resolve(v);
        if v == self.c.iv {
            return Some(IndexOffset::default());
        }
        let i = def(self.f, v)?;
        match self.f.inst_data(i) {
            D::Convert {
                op,
                ty: Type::I64,
                arg,
            } if self.f.value_type(*arg) == Type::I32
                && (*op == ConvertOp::Uext || *op == ConvertOp::Sext && self.c.signed) =>
            {
                if self.f.resolve(*arg) != self.c.iv {
                    return None;
                }
                self.allowed.insert(i);
                Some(IndexOffset::default())
            }
            D::Binary {
                op: op @ (B::Iadd | B::Isub),
                args,
            } if self.affine && self.f.value_type(v) == Type::I64 => {
                // Only addition at address width: never reassociate a narrow
                // wrapping add through an extension. The guard checks the sum
                // with an unknown offset.
                for (index, offset) in [(args[0], args[1]), (args[1], args[0])] {
                    let literal = int_const(self.f, offset);
                    let fixed = match op {
                        B::Iadd => literal.is_some() || self.invariant(offset),
                        _ => literal.is_some() && offset == args[1],
                    };
                    if fixed
                        && (self.f.resolve(index) == self.c.iv
                            || matches!(
                                def(self.f, index).map(|i| self.f.inst_data(i)),
                                Some(D::Convert {
                                    op: ConvertOp::Uext | ConvertOp::Sext,
                                    ..
                                })
                            ))
                        && self.index(index)? == IndexOffset::default()
                    {
                        self.allowed.insert(i);
                        return Some(match literal {
                            Some(n) => IndexOffset {
                                value: None,
                                literal: if *op == B::Iadd { n } else { n.wrapping_neg() },
                            },
                            None => IndexOffset {
                                value: Some(self.f.resolve(offset)),
                                literal: 0,
                            },
                        });
                    }
                }
                None
            }
            _ => None,
        }
    }
    fn address(&mut self, v: Value) -> Option<()> {
        let v = self.f.resolve(v);
        if self.c.addresses.contains_key(&v) {
            return Some(());
        }
        let i = def(self.f, v)?;
        let D::Binary {
            op: B::Ptradd,
            args: [base, offset],
        } = *self.f.inst_data(i)
        else {
            return None;
        };
        self.base(base)?;
        let bytes = self.c.stream_bytes;
        let offset = self.f.resolve(offset);
        let invariant_offset = if bytes == 1 {
            self.index(offset)?
        } else {
            let scale = def(self.f, offset)?;
            let D::Binary { op, args } = *self.f.inst_data(scale) else {
                return None;
            };
            let (index, amount) = match op {
                B::Shl if int_const(self.f, args[1]) == Some(i64::from(bytes.trailing_zeros())) => {
                    (args[0], args[1])
                }
                B::Imul if int_const(self.f, args[1]) == Some(i64::from(bytes)) => {
                    (args[0], args[1])
                }
                B::Imul if int_const(self.f, args[0]) == Some(i64::from(bytes)) => {
                    (args[1], args[0])
                }
                _ => return None,
            };
            let invariant_offset = self.index(index)?;
            self.allowed.insert(scale);
            if let Some(i) = def(self.f, amount) {
                self.allowed.insert(i);
            }
            invariant_offset
        };
        if let Some(offset) = invariant_offset.value {
            self.c.offsets.insert(v, offset);
        }
        if invariant_offset.literal != 0 {
            self.c.displacements.insert(v, invariant_offset.literal);
        }
        self.allowed.insert(i);
        self.c.addresses.insert(v, self.f.resolve(base));
        Some(())
    }
    fn expression(&mut self, v: Value, depth: usize) -> Option<()> {
        self.expression_width(v, depth, self.c.shape)
    }
    fn expression_width(&mut self, v: Value, depth: usize, shape: VectorType) -> Option<()> {
        let v = self.f.resolve(v);
        if depth > 32 || self.f.value_type(v) != shape.lane_type() {
            return None;
        }
        if matches!(self.c.output, Output::Sum { accumulator, update, .. } if v == accumulator || v == update)
            || self
                .c
                .extra_sums
                .iter()
                .any(|r| v == r.accumulator || v == r.update)
        {
            return None;
        }
        if self.c.vectors.contains(&v) {
            return (self.c.widths.get(&v).copied().unwrap_or(self.c.shape) == shape).then_some(());
        }
        self.c.widths.insert(v, shape);
        if self.invariant(v) {
            self.c.vectors.insert(v);
            return Some(());
        }
        let i = def(self.f, v)?;
        if self.f.inst_block(i) != self.c.body {
            return None;
        }
        match *self.f.inst_data(i) {
            D::Load { flags, addr, .. } if !flags.volatile => {
                let bytes = shape.lane_type().bytes()?;
                if !self.c.addresses.is_empty() && self.c.stream_bytes != bytes {
                    return None;
                }
                self.c.stream_bytes = bytes;
                self.address(addr)?;
            }
            D::Unary {
                op: keel_ir::UnaryOp::Fabs,
                arg,
            } => {
                self.expression_width(arg, depth + 1, shape)?;
            }
            // Native packed square root preserves each lane's arithmetic.
            // Restrict the new recipe to explicit fast-math functions so strict
            // compilation retains its existing scheduling and generated code.
            D::Unary {
                op: keel_ir::UnaryOp::Fsqrt,
                arg,
            } if self.f.attrs.fast_math => {
                self.expression_width(arg, depth + 1, shape)?;
            }
            D::Binary { op: B::Sdiv, args }
                if self.conditional
                    && self.target == VectorTarget::Aarch64Neon
                    && matches!(self.c.output, Output::Sum { .. }) =>
            {
                let plan = narrow_division(self.f, args[0], args[1])?;
                self.expression_width(args[0], depth + 1, shape)?;
                self.c.divisions.insert(v, plan);
            }
            D::Binary { op, args } => {
                if matches!(op, B::Shl | B::Ushr | B::Sshr) && int_const(self.f, args[1]).is_none()
                {
                    return None;
                }
                self.target.binary(op, shape.lane_type())?;
                for arg in args {
                    self.expression_width(arg, depth + 1, shape)?;
                }
            }
            D::Convert {
                op: ConvertOp::Uext | ConvertOp::Sext,
                arg,
                ..
            } if self.conditional
                && self.target == VectorTarget::Aarch64Neon
                && matches!(shape.lane_type(), Type::I32 | Type::I64)
                && self.f.value_type(arg) == Type::I8
                && def(self.f, arg)
                    .is_some_and(|i| matches!(self.f.inst_data(i), D::Icmp { .. })) =>
            {
                let compare = def(self.f, arg)?;
                let D::Icmp { args: operands, .. } = *self.f.inst_data(compare) else {
                    return None;
                };
                let predicate_ty = self.f.value_type(operands[0]);
                if !matches!(predicate_ty, Type::I32 | Type::I64)
                    || predicate_ty.bytes()? > shape.lane_type().bytes()?
                    || self.f.inst_block(compare) != self.c.body
                {
                    return None;
                }
                let predicate_shape = VectorType::for_lane(predicate_ty, 16)?;
                for operand in operands {
                    self.expression_width(operand, depth + 1, predicate_shape)?;
                }
                let mask = self.f.resolve(arg);
                self.allowed.insert(compare);
                self.c.widths.insert(mask, predicate_shape);
                self.c.vectors.insert(mask);
                self.c.predicates.insert(v, mask);
            }
            D::Select { args } if self.conditional => {
                let mask = self.f.resolve(args[0]);
                let compare = def(self.f, mask)?;
                let D::Icmp {
                    cond,
                    args: operands,
                } = *self.f.inst_data(compare)
                else {
                    return None;
                };
                let predicate_ty = self.f.value_type(operands[0]);
                let predicate_shape = VectorType::for_lane(predicate_ty, 16)?;
                if self.f.inst_block(compare) != self.c.body
                    || !matches!(predicate_ty, Type::I32 | Type::I64)
                    || predicate_shape != shape
                        && !(matches!(
                            self.target,
                            VectorTarget::Aarch64Neon | VectorTarget::X86Sse2
                        ) && predicate_ty == Type::I32
                            && shape.lane_type() == Type::I64)
                    || predicate_ty == Type::I64
                        && !matches!(
                            self.target,
                            VectorTarget::Aarch64Neon | VectorTarget::X86Sse2
                        )
                        && !matches!(cond, IntCC::Eq | IntCC::Ne)
                    || self.target == VectorTarget::Portable
                        && matches!(cond, IntCC::Ult | IntCC::Ule | IntCC::Ugt | IntCC::Uge)
                {
                    return None;
                }
                for operand in operands {
                    self.expression_width(operand, depth + 1, predicate_shape)?;
                }
                for arm in &args[1..] {
                    self.expression_width(*arm, depth + 1, shape)?;
                }
                self.allowed.insert(compare);
                self.c.widths.insert(mask, predicate_shape);
                self.c.vectors.insert(mask);
            }
            D::Convert {
                op: op @ (ConvertOp::Uext | ConvertOp::Sext),
                arg,
                ..
            } if self.conditional
                && matches!(
                    self.target,
                    VectorTarget::Aarch64Neon | VectorTarget::X86Sse2
                )
                && matches!(self.c.output, Output::Sum { .. })
                && !def(self.f, arg).is_some_and(|i| {
                    matches!(
                        self.f.inst_data(i),
                        D::Convert {
                            op: ConvertOp::Trunc,
                            ..
                        }
                    )
                }) =>
            {
                let source = self.f.value_type(arg);
                let source_shape = VectorType::for_lane(source, 16)?;
                if !matches!(source, Type::I8 | Type::I16 | Type::I32)
                    || source.bytes()? >= shape.lane_type().bytes()?
                    // Bound arithmetic/select support to i32 -> i64. Existing
                    // smaller direct loads keep their original eligibility.
                    || !(source == Type::I32 && shape.lane_type() == Type::I64)
                        && !def(self.f, arg).is_some_and(|i| matches!(self.f.inst_data(i), D::Load { .. }))
                {
                    return None;
                }
                self.expression_width(arg, depth + 1, source_shape)?;
                self.c.widening_inputs.insert(v, (self.f.resolve(arg), op));
            }
            D::Convert {
                op: ConvertOp::Uext | ConvertOp::Sext,
                arg,
                ..
            } if self.casts => {
                // Preserve each scalar arithmetic ring. The private truncation
                // becomes a destination-width mask/sign extension; a smaller
                // input is widened before masking, without changing stream stride.
                let narrow = def(self.f, arg)?;
                let D::Convert {
                    op: ConvertOp::Trunc,
                    arg: input,
                    ty,
                } = *self.f.inst_data(narrow)
                else {
                    return None;
                };
                if self.f.inst_block(narrow) != self.c.body
                    || self.f.value_type(input).bytes()? > shape.lane_type().bytes()?
                    || !matches!(
                        self.f.value_type(input),
                        Type::I8 | Type::I16 | Type::I32 | Type::I64
                    )
                    || !matches!(ty, Type::I8 | Type::I16 | Type::I32)
                    || ty.bytes()? >= shape.lane_type().bytes()?
                {
                    return None;
                }
                let source_shape = VectorType::for_lane(self.f.value_type(input), 16)?;
                self.expression_width(input, depth + 1, source_shape)?;
                self.allowed.insert(narrow);
                self.c.casts.insert(
                    v,
                    NarrowRoundTrip {
                        input: self.f.resolve(input),
                        bits: ty.bytes()? * 8,
                        signed: matches!(
                            self.f.inst_data(i),
                            D::Convert {
                                op: ConvertOp::Sext,
                                ..
                            }
                        ),
                    },
                );
            }
            D::Iconst { .. } | D::Fconst { .. } => {}
            _ => return None,
        }
        self.allowed.insert(i);
        self.c.vectors.insert(v);
        Some(())
    }
}
/// Facts about the whole function, shared by its candidates. Vectorizing a loop
/// leaves them valid for the others: it adds blocks between the preheader and
/// the header, and moves literals from the header to the preheader.
#[derive(Default)]
struct Shared {
    analysis: Option<std::rc::Rc<crate::analysis::Analysis>>,
    escapes: Option<Escapes>,
}

impl Shared {
    fn invalidate(&mut self) {
        self.analysis = None;
        self.escapes = None;
    }
}

/// Which values blocks use from elsewhere.
struct Escapes {
    /// Whether another block uses a result defined in the block.
    results: Scratch<bool>,
    /// A block, other than its own, that uses the block's first parameter.
    parameter: Scratch<u32>,
    /// Whether more than one such block does.
    shared_parameter: Scratch<bool>,
}

impl Escapes {
    const NONE: u32 = u32::MAX;

    fn compute(f: &Function) -> Self {
        let mut escapes = Self {
            results: Scratch::filled(f.num_blocks(), false),
            parameter: Scratch::filled(f.num_blocks(), Self::NONE),
            shared_parameter: Scratch::filled(f.num_blocks(), false),
        };
        for (block, inst) in f.layout_insts() {
            f.inst_data(inst)
                .for_each_operand(|v| match f.value_def(f.resolve(v)) {
                    ValueDef::Result(def, _) => {
                        let home = f.inst_block(def);
                        escapes.results[home.index()] |= home != block;
                    }
                    ValueDef::Param(home, 0) if home != block => {
                        let user = block.index() as u32;
                        let first = &mut escapes.parameter[home.index()];
                        if *first == Self::NONE {
                            *first = user;
                        }
                        escapes.shared_parameter[home.index()] |= *first != user;
                    }
                    _ => {}
                });
        }
        escapes
    }

    /// Whether a block outside the loop uses its body's results or its
    /// induction variable, the header's first parameter.
    fn leave_loop(&self, header: Block, body: Block) -> bool {
        let user = self.parameter[header.index()];
        self.results[body.index()]
            || self.shared_parameter[header.index()]
            || user != Self::NONE && user != body.index() as u32
    }
}

struct AnalysisOptions {
    affine: bool,
    casts: bool,
    multi: bool,
    conditional: bool,
}

fn analyze(
    f: &Function,
    header: Block,
    target: VectorTarget,
    shared: &mut Shared,
    options: AnalysisOptions,
) -> Option<Candidate> {
    let AnalysisOptions {
        affine,
        casts,
        multi,
        conditional,
    } = options;
    let params = f.block_params(header);
    if !(1..=if multi { 5 } else { 2 }).contains(&params.len())
        || params.iter().any(|&v| f.resolve(v) != v)
    {
        return None;
    }
    let CountedLoop {
        shape:
            TwoBlockLoop {
                body,
                pre,
                back,
                entry: pre_jump,
                ..
            },
        iv,
        bound,
        signed,
        step,
    } = CountedLoop::find(f, &mut shared.analysis, header)?;
    let analysis = shared
        .analysis
        .as_deref()
        .expect("CountedLoop::find computed the analyses");
    let dom = &analysis.dom;
    if !(invariant(f, dom, pre, bound) || header_literal(f, header, bound)) {
        return None;
    }
    let D::Jump { dest } = f.inst_data(pre_jump) else {
        unreachable!()
    };
    if !dest.args.iter().all(|&v| invariant(f, dom, pre, v)) {
        return None;
    }
    let start = f.resolve(dest.args[0]);
    let initial = dest.args.get(1).copied().map(|v| f.resolve(v));
    let D::Jump { dest } = f.inst_data(back) else {
        unreachable!()
    };
    let stores: Vec<_> = f
        .block_insts(body)
        .iter()
        .copied()
        .filter(|&i| matches!(f.inst_data(i), D::Store { .. }))
        .collect();
    let (output, value, root) = match (stores.as_slice(), params) {
        ([store], [_]) => {
            let D::Store { flags, value, .. } = *f.inst_data(*store) else {
                unreachable!()
            };
            if flags.volatile {
                return None;
            }
            (Output::Store(*store), value, *store)
        }
        ([], [_, accumulator, ..])
            if matches!(f.value_type(*accumulator), Type::I32 | Type::I64) =>
        {
            let update = f.resolve(dest.args[1]);
            let root = def(f, update)?;
            if f.inst_block(root) != body {
                return None;
            }
            let D::Binary { op: B::Iadd, args } = *f.inst_data(root) else {
                return None;
            };
            let value = if f.resolve(args[0]) == *accumulator {
                args[1]
            } else if f.resolve(args[1]) == *accumulator {
                args[0]
            } else {
                return None;
            };
            (
                Output::Sum {
                    accumulator: *accumulator,
                    initial: initial?,
                    update,
                },
                value,
                root,
            )
        }
        _ => return None,
    };
    let mut extra_sums = Vec::new();
    let D::Jump { dest: entry } = f.inst_data(pre_jump) else {
        unreachable!()
    };
    for (index, &accumulator) in params.iter().enumerate().skip(2) {
        if f.value_type(accumulator) != f.value_type(value) {
            return None;
        }
        let update = f.resolve(dest.args[index]);
        let root = def(f, update)?;
        if f.inst_block(root) != body {
            return None;
        }
        let D::Binary { op: B::Iadd, args } = *f.inst_data(root) else {
            return None;
        };
        let value = if f.resolve(args[0]) == accumulator {
            args[1]
        } else if f.resolve(args[1]) == accumulator {
            args[0]
        } else {
            return None;
        };
        extra_sums.push(Reduction {
            accumulator,
            initial: f.resolve(entry.args[index]),
            update,
            value,
        });
    }
    let shape = VectorType::for_lane(f.value_type(value), 16)?;
    let unsigned = |n: i64| {
        if f.value_type(iv) == Type::I32 {
            u64::from(n as u32)
        } else {
            n as u64
        }
    };
    let negative = |n: i64| {
        signed
            && if f.value_type(iv) == Type::I32 {
                (n as i32) < 0
            } else {
                n < 0
            }
    };
    if int_const(f, start).is_some_and(negative) || int_const(f, bound).is_some_and(negative) {
        return None;
    }
    if let (Some(start), Some(bound)) = (int_const(f, start), int_const(f, bound)) {
        let (start, bound) = (unsigned(start), unsigned(bound));
        if bound < start || bound - start < u64::from(shape.lanes()) * 4 {
            return None;
        }
    }
    let c = Candidate {
        header,
        body,
        pre,
        iv,
        start,
        bound: f.resolve(bound),
        signed,
        output,
        shape,
        addresses: FxHashMap::default(),
        vectors: FxHashSet::default(),
        offsets: FxHashMap::default(),
        displacements: FxHashMap::default(),
        hoisted: Vec::new(),
        casts: FxHashMap::default(),
        extra_sums,
        stream_bytes: shape.lane_type().bytes()?,
        widening_inputs: FxHashMap::default(),
        widths: FxHashMap::default(),
        divisions: FxHashMap::default(),
        predicates: FxHashMap::default(),
    };
    let mut a = Analyze {
        f,
        dom,
        c,
        target,
        allowed: FxHashSet::from_iter([back, step, root]),
        affine,
        casts,
        conditional,
    };
    if let Output::Store(store) = output {
        let D::Store { addr, .. } = *f.inst_data(store) else {
            unreachable!()
        };
        a.address(addr)?;
    }
    a.expression(value, 0)?;
    if let Output::Sum { update, .. } = output {
        a.c.vectors.insert(update);
        // Analyze every contribution independently. Any use of a carried value
        // inside a contribution fails expression(), excluding coupled sums.
        for index in 0..a.c.extra_sums.len() {
            let reduction = &a.c.extra_sums[index];
            let (value, update) = (reduction.value, reduction.update);
            a.expression(value, 0)?;
            a.allowed.insert(def(f, update)?);
            a.c.vectors.insert(update);
        }
        // No point vectorizing an entirely invariant expression here. Keep
        // this initial reduction support tied to actual contiguous reads.
        if a.c.addresses.is_empty() {
            return None;
        }
    }
    // Reading A then B a vector at a time could fault at A[1] before the
    // scalar loop's B[0]. A sum with at most one read whose fault is
    // observable keeps the first fault on the access the scalar loop faults
    // on. A map also stores a whole vector after its reads, so a fault
    // anywhere in a group drops the stores the scalar loop makes for the
    // group's earlier lanes: every access needs `notrap`, or `trap_ub`
    // where a fault is undefined behavior anyway.
    let observable_faults = a
        .allowed
        .iter()
        .filter(|&&i| {
            matches!(f.inst_data(i), D::Load { flags, .. } | D::Store { flags, .. }
                if !flags.notrap && !flags.trap_ub)
        })
        .count();
    if observable_faults > usize::from(matches!(output, Output::Sum { .. })) {
        return None;
    }
    if a.c
        .addresses
        .iter()
        .map(|(v, &base)| (base, a.c.displacements.get(v)))
        .collect::<FxHashSet<_>>()
        .len()
        > MAX_STREAMS
        || a.c.vectors.len() > if a.c.divisions.is_empty() { 24 } else { 48 }
    {
        return None;
    }
    // No hidden side effects, loads, extra recurrences, induction uses as data, or
    // values escaping to the scalar tail. Literals used for address/step are OK.
    for &i in f.block_insts(body) {
        if !a.allowed.contains(&i) && !matches!(f.inst_data(i), D::Iconst { .. } | D::Fconst { .. })
        {
            return None;
        }
    }
    let escapes = shared.escapes.get_or_insert_with(|| Escapes::compute(f));
    if escapes.leave_loop(header, body) {
        return None;
    }
    Some(a.c)
}
// Source vectors can have more physical lanes than the reduction. Only the
// low reduction-lane count is observed, including after source-width arithmetic.
fn reduction_load(
    f: &mut Function,
    block: Block,
    reduction: VectorType,
    shape: VectorType,
    source: Type,
    mut flags: keel_ir::MemoryFlags,
    addr: Value,
) -> Value {
    flags.align = flags.align.min(source.bytes().unwrap());
    // The wide signed-i32 pilot consumes all four source lanes, exactly 16 bytes.
    // Do not generalize grouped loads for other recipes or unused physical lanes.
    if shape == reduction
        || reduction == VectorType::I64x4 && shape == VectorType::I32x4 && source == Type::I32
    {
        return emit(
            f,
            block,
            D::Load {
                ty: Type::Vector(shape),
                flags,
                addr,
            },
        );
    }
    let packed_bytes = u32::from(reduction.lanes()) * source.bytes().unwrap();
    let packed_ty = match packed_bytes {
        2 => Type::I16,
        4 => Type::I32,
        8 => Type::I64,
        _ => unreachable!(),
    };
    let bits = emit(
        f,
        block,
        D::Load {
            ty: packed_ty,
            flags,
            addr,
        },
    );
    let packed_shape = VectorType::for_lane(packed_ty, 16).unwrap();
    let packed = emit(
        f,
        block,
        D::VectorSplat {
            ty: Type::Vector(packed_shape),
            arg: bits,
        },
    );
    emit(
        f,
        block,
        D::Convert {
            op: ConvertOp::Bitcast,
            ty: Type::Vector(shape),
            arg: packed,
        },
    )
}
fn select_mask(
    f: &mut Function,
    block: Block,
    c: &Candidate,
    mapping: &FxHashMap<Value, Value>,
    mask: Value,
    shape: VectorType,
) -> Value {
    let mask = f.resolve(mask);
    let value = mapping[&mask];
    if c.widths[&mask] == shape {
        value
    } else {
        // Integer compares produce all-ones/zero masks. Sign extension keeps
        // that canonical representation across the explicit lane boundary.
        emit(
            f,
            block,
            D::Convert {
                op: ConvertOp::SwidenLow,
                ty: Type::Vector(shape),
                arg: value,
            },
        )
    }
}

/// Keep a select in the source ring when both arms are exactly representable
/// by the same extension. In particular, a nested i32 clamp needs only one
/// widening of its result, rather than widening each comparison mask to i64.
/// Inspect generated SSA, so shared arms and their other wide users keep their
/// original values. No arithmetic, predicates, or memory operations move.
fn narrow_select_arm(
    f: &Function,
    value: Value,
    op: ConvertOp,
    constants: &FxHashMap<Value, (i64, Value)>,
) -> Option<Value> {
    let value = f.resolve(value);
    if let Some(&(imm, narrow)) = constants.get(&value) {
        let fits = if op == ConvertOp::SwidenLow {
            i32::try_from(imm).is_ok()
        } else {
            u32::try_from(imm).is_ok()
        };
        return fits.then_some(narrow);
    }
    match *f.inst_data(def(f, value)?) {
        D::Convert {
            op: actual,
            arg,
            ty: Type::Vector(VectorType::I64x2),
        } if actual == op && f.value_type(arg) == Type::Vector(VectorType::I32x4) => Some(arg),
        _ => None,
    }
}
// Share generated literals across casts and unrolled chunks. Insert before the
// setup jump when emission has already moved into the loop body.
fn reduction_splat(f: &mut Function, setup: Block, shape: VectorType, n: i64) -> Value {
    for &i in f.block_insts(setup) {
        if let D::VectorSplat { ty, arg } = *f.inst_data(i)
            && ty == Type::Vector(shape)
            && int_const(f, arg) == Some(n)
        {
            return f.first_result(i);
        }
    }
    let point = f
        .block_insts(setup)
        .last()
        .copied()
        .filter(|&i| f.inst_data(i).is_terminator())
        .map(keel_ir::InsertPoint::Before)
        .unwrap_or(keel_ir::InsertPoint::End(setup));
    let scalar = f.insert_inst(point, D::iconst(shape.lane_type(), n));
    let splat = f.insert_inst(
        point,
        D::VectorSplat {
            ty: Type::Vector(shape),
            arg: f.first_result(scalar),
        },
    );
    f.first_result(splat)
}

// Integer min/max selects can use one packed operation. Literal arms may
// have distinct SSA definitions after branch normalization.
fn reduction_minmax(f: &Function, args: [Value; 3]) -> Option<V> {
    let D::Icmp {
        cond,
        args: compared,
    } = *f.inst_data(def(f, args[0])?)
    else {
        return None;
    };
    let same = |a: Value, b: Value| {
        f.resolve(a) == f.resolve(b)
            || (f.value_type(a) == f.value_type(b)
                && int_const(f, a).is_some_and(|n| int_const(f, b) == Some(n)))
    };
    let direct = same(args[1], compared[0]) && same(args[2], compared[1]);
    let reversed = same(args[1], compared[1]) && same(args[2], compared[0]);
    if !direct && !reversed {
        return None;
    }
    Some(match (cond, direct) {
        (IntCC::Slt | IntCC::Sle, true) | (IntCC::Sgt | IntCC::Sge, false) => V::Smin,
        (IntCC::Sgt | IntCC::Sge, true) | (IntCC::Slt | IntCC::Sle, false) => V::Smax,
        (IntCC::Ult | IntCC::Ule, true) | (IntCC::Ugt | IntCC::Uge, false) => V::Umin,
        (IntCC::Ugt | IntCC::Uge, true) | (IntCC::Ult | IntCC::Ule, false) => V::Umax,
        _ => return None,
    })
}

/// Use every i32 lane only when one terminal extension feeds the i64 sum.
fn split_narrow_sum(
    f: &Function,
    c: &Candidate,
    target: VectorTarget,
) -> Option<(Value, Value, ConvertOp)> {
    let Output::Sum {
        accumulator,
        update,
        ..
    } = c.output
    else {
        return None;
    };
    if target != VectorTarget::Aarch64Neon
        || c.shape != VectorType::I64x2
        || c.addresses.len() != 1
        || !c.extra_sums.is_empty()
    {
        return None;
    }
    let D::Binary { op: B::Iadd, args } = *f.inst_data(def(f, update)?) else {
        return None;
    };
    let wide = f.resolve(if f.resolve(args[0]) == accumulator {
        args[1]
    } else {
        args[0]
    });
    if c.vectors
        .iter()
        .any(|&v| f.value_type(v) == Type::I64 && v != wide && v != update)
    {
        return None;
    }
    if let Some(mask) = c.predicates.get(&wide) {
        return (c.widths[mask] == VectorType::I32x4).then_some((wide, wide, ConvertOp::UwidenLow));
    }
    let &(input, op) = c.widening_inputs.get(&wide)?;
    // Direct-load sums already have four independent cheap recurrences. The
    // split recipe helps arithmetic DAGs but regressed that streaming case.
    if c.divisions.is_empty()
        && def(f, input).is_some_and(|i| matches!(f.inst_data(i), D::Load { .. }))
    {
        return None;
    }
    if f.value_type(input) != Type::I32
        || c.vectors
            .iter()
            .any(|&v| f.value_type(v) == Type::I64 && v != wide && v != update)
    {
        return None;
    }
    Some((
        wide,
        input,
        if op == ConvertOp::Sext {
            ConvertOp::SwidenLow
        } else {
            ConvertOp::UwidenLow
        },
    ))
}

/// Unroll a read-only reduction into independent wrapping recurrences. Stream
/// pointers advance once per group; fixed offsets expose load addressing modes.
/// A countdown avoids carrying an otherwise unused element induction variable.
fn reduce_body(
    f: &mut Function,
    c: &Candidate,
    target: VectorTarget,
    setup: Block,
    vector: Block,
    remaining: Value,
    count: Value,
) {
    if target == VectorTarget::Aarch64Neon
        && let Some(plan) = narrow::Plan::find(f, c)
    {
        plan.emit(f, c, setup, vector, remaining, count);
        return;
    }
    let Output::Sum {
        accumulator,
        initial,
        update,
    } = c.output
    else {
        unreachable!()
    };
    // Bound code growth/register pressure for larger expression DAGs/stream sets.
    let mut reductions = vec![(accumulator, initial, update)];
    reductions.extend(
        c.extra_sums
            .iter()
            .map(|r| (r.accumulator, r.initial, r.update)),
    );
    // Keep the expression in i32x4, then widen both halves before adding to
    // any carried sum. An i32 accumulator would wrap before the scalar i64 sum.
    let split = split_narrow_sum(f, c, target);
    let halves = if split.is_some() { 2 } else { 1 };
    let lanes = i64::from(c.shape.lanes()) * halves as i64;
    let unroll = if split.is_some() {
        // Existing entry guards require eight elements for i64x2 sums.
        // Two four-lane chunks fit that threshold, including tiny DAGs.
        2
    } else if reductions.len() == 1 && c.vectors.len() <= 8 && c.addresses.len() <= 2 {
        4
    } else {
        2
    };
    let ty = f.value_type(c.iv);
    let group = lanes * unroll;
    let shift = iconst(f, setup, ty, i64::from(group.trailing_zeros()));
    let groups = bin(f, setup, B::Ushr, count, shift);
    let length = bin(f, setup, B::Shl, groups, shift);
    let end = if int_const(f, c.start) == Some(0) {
        length
    } else {
        bin(f, setup, B::Iadd, c.start, length)
    };
    let zero = iconst(f, setup, c.shape.lane_type(), 0);
    let zero = emit(
        f,
        setup,
        D::VectorSplat {
            ty: Type::Vector(c.shape),
            arg: zero,
        },
    );
    let numeric_ones: FxHashMap<_, _> = [VectorType::I32x4, VectorType::I64x2]
        .into_iter()
        .filter(|shape| c.predicates.values().any(|mask| c.widths[mask] == *shape))
        .map(|shape| (shape, reduction_splat(f, setup, shape, 1)))
        .collect();
    let sums: Vec<_> = (0..unroll as usize * reductions.len() * halves)
        .map(|_| f.append_block_param(vector, Type::Vector(c.shape)))
        .collect();
    let mut invariants = FxHashMap::default();
    let mut narrow_constants = FxHashMap::default();
    let narrow_selects = matches!(target, VectorTarget::Aarch64Neon | VectorTarget::X86Sse2)
        && c.shape == VectorType::I64x2
        && c.widths.values().any(|&s| s == VectorType::I32x4);
    let mut values: Vec<_> = c.vectors.iter().copied().collect();
    values.sort();
    for v in values {
        let scalar = match def(f, v) {
            Some(i) if f.inst_block(i) == c.body => match f.inst_data(i) {
                D::Iconst { .. } | D::Fconst { .. } => emit(f, setup, f.inst_data(i).clone()),
                _ => continue,
            },
            _ => v,
        };
        let shape = c.widths.get(&v).copied().unwrap_or(c.shape);
        let splat = if let Some(n) = int_const(f, scalar) {
            reduction_splat(f, setup, shape, n)
        } else {
            emit(
                f,
                setup,
                D::VectorSplat {
                    ty: Type::Vector(shape),
                    arg: scalar,
                },
            )
        };
        invariants.insert(v, splat);
        if narrow_selects
            && f.value_type(scalar) == Type::I64
            && let Some(imm) = int_const(f, scalar)
            && (i32::try_from(imm).is_ok() || u32::try_from(imm).is_ok())
        {
            let bits = iconst(f, setup, Type::I32, imm as i32 as i64);
            let narrow = emit(
                f,
                setup,
                D::VectorSplat {
                    ty: Type::Vector(VectorType::I32x4),
                    arg: bits,
                },
            );
            narrow_constants.insert(splat, (imm, narrow));
        }
    }
    let mut cast_masks = FxHashMap::default();
    let mut casts: Vec<_> = c.casts.iter().collect();
    casts.sort_by_key(|(v, _)| **v);
    for (&v, cast) in casts {
        let splat = |f: &mut Function, n| {
            reduction_splat(f, setup, c.widths.get(&v).copied().unwrap_or(c.shape), n)
        };
        let mask = splat(f, (1i64 << cast.bits) - 1);
        let sign = cast.signed.then(|| splat(f, 1i64 << (cast.bits - 1)));
        cast_masks.insert(v, (mask, sign));
    }
    let mut bases: Vec<_> = c.addresses.values().copied().collect();
    bases.sort();
    bases.dedup();
    let mut pointers = FxHashMap::default();
    let mut args = vec![length];
    args.extend(sums.iter().map(|_| zero));
    for base in bases {
        let pointer = f.append_block_param(vector, Type::Ptr);
        pointers.insert(base, pointer);
        let start = if int_const(f, c.start) == Some(0) {
            base
        } else {
            let index = if ty == Type::I64 {
                c.start
            } else {
                emit(
                    f,
                    setup,
                    D::Convert {
                        op: ConvertOp::Uext,
                        ty: Type::I64,
                        arg: c.start,
                    },
                )
            };
            let shift = iconst(
                f,
                setup,
                Type::I64,
                i64::from(c.stream_bytes.trailing_zeros()),
            );
            let offset = bin(f, setup, B::Shl, index, shift);
            bin(f, setup, B::Ptradd, base, offset)
        };
        args.push(start);
    }
    jump(f, setup, vector, args);
    let mut next_sums = Vec::new();
    let mut addresses: Vec<_> = c.addresses.iter().map(|(&a, &b)| (a, b)).collect();
    addresses.sort();
    for chunk in 0..unroll as usize {
        let mut mapping = invariants.clone();
        for (index, &(accumulator, _, _)) in reductions.iter().enumerate() {
            mapping.insert(accumulator, sums[chunk * reductions.len() + index]);
        }
        for &(addr, base) in &addresses {
            let p = pointers[&base];
            let p = if chunk == 0 {
                p
            } else {
                let offset = iconst(
                    f,
                    vector,
                    Type::I64,
                    chunk as i64 * lanes * i64::from(c.stream_bytes),
                );
                bin(f, vector, B::Ptradd, p, offset)
            };
            mapping.insert(addr, p);
        }
        for i in f.block_insts(c.body).to_vec() {
            let result = f.inst_results(i).first().copied().map(|v| f.resolve(v));
            if split.is_some_and(|(wide, input, _)| {
                result == Some(update) || wide != input && result == Some(wide)
            }) {
                continue;
            }
            if !result.is_some_and(|v| c.vectors.contains(&v)) {
                continue;
            }
            let shape =
                if split.is_some_and(|(wide, input, _)| wide == input && result == Some(wide)) {
                    VectorType::I32x4
                } else {
                    result
                        .and_then(|v| c.widths.get(&v).copied())
                        .unwrap_or(c.shape)
                };
            if let D::Select { args } = *f.inst_data(i) {
                let mask = f.resolve(args[0]);
                if narrow_selects
                    && shape == VectorType::I64x2
                    && c.widths[&mask] == VectorType::I32x4
                {
                    let arms = [mapping[&f.resolve(args[1])], mapping[&f.resolve(args[2])]];
                    let narrowed = [ConvertOp::SwidenLow, ConvertOp::UwidenLow]
                        .into_iter()
                        .find_map(|op| {
                            Some((
                                op,
                                [
                                    narrow_select_arm(f, arms[0], op, &narrow_constants)?,
                                    narrow_select_arm(f, arms[1], op, &narrow_constants)?,
                                ],
                            ))
                        });
                    if let Some((op, arms)) = narrowed {
                        let narrow = f.append_inst(
                            vector,
                            D::VectorSelect {
                                args: [mapping[&mask], arms[0], arms[1]],
                            },
                        );
                        f.set_inst_loc(narrow, f.inst_loc(i));
                        let extended = f.append_inst(
                            vector,
                            D::Convert {
                                op,
                                ty: Type::Vector(shape),
                                arg: f.first_result(narrow),
                            },
                        );
                        f.set_inst_loc(extended, f.inst_loc(i));
                        mapping.insert(result.unwrap(), f.first_result(extended));
                        continue;
                    }
                }
            }
            let data = match *f.inst_data(i) {
                D::Load { flags, addr, ty } => {
                    let loaded = reduction_load(
                        f,
                        vector,
                        if split.is_some() {
                            VectorType::I32x4
                        } else {
                            c.shape
                        },
                        shape,
                        ty,
                        flags,
                        mapping[&f.resolve(addr)],
                    );
                    mapping.insert(result.unwrap(), loaded);
                    continue;
                }
                D::Binary { op: B::Sdiv, args } if c.divisions.contains_key(&result.unwrap()) => {
                    let plan = c.divisions[&result.unwrap()];
                    let input = mapping[&f.resolve(args[0])];
                    let splat = |f: &mut Function, n| reduction_splat(f, setup, shape, n);
                    let quotient = if plan.signed_product {
                        // The bounded signed product cannot overflow. For a
                        // nonexact reciprocal, a negative nonzero product has
                        // a fractional part, so adding one after arithmetic
                        // shifting restores truncation toward zero.
                        let multiplier = splat(f, plan.multiplier);
                        let product = emit(
                            f,
                            vector,
                            D::VectorBinary {
                                op: V::Imul,
                                args: [input, multiplier],
                            },
                        );
                        let shift = splat(f, plan.shift);
                        let quotient = emit(
                            f,
                            vector,
                            D::VectorBinary {
                                op: V::Sshr,
                                args: [product, shift],
                            },
                        );
                        let shift31 = splat(f, 31);
                        let correction = emit(
                            f,
                            vector,
                            D::VectorBinary {
                                op: V::Ushr,
                                args: [input, shift31],
                            },
                        );
                        emit(
                            f,
                            vector,
                            D::VectorBinary {
                                op: V::Iadd,
                                args: [quotient, correction],
                            },
                        )
                    } else {
                        let shift31 = splat(f, 31);
                        let sign = emit(
                            f,
                            vector,
                            D::VectorBinary {
                                op: V::Sshr,
                                args: [input, shift31],
                            },
                        );
                        let biased = emit(
                            f,
                            vector,
                            D::VectorBinary {
                                op: V::Xor,
                                args: [input, sign],
                            },
                        );
                        let magnitude = emit(
                            f,
                            vector,
                            D::VectorBinary {
                                op: V::Isub,
                                args: [biased, sign],
                            },
                        );
                        let multiplier = splat(f, plan.multiplier);
                        let product = emit(
                            f,
                            vector,
                            D::VectorBinary {
                                op: V::Imul,
                                args: [magnitude, multiplier],
                            },
                        );
                        let shift = splat(f, plan.shift);
                        let quotient = emit(
                            f,
                            vector,
                            D::VectorBinary {
                                op: V::Ushr,
                                args: [product, shift],
                            },
                        );
                        let biased = emit(
                            f,
                            vector,
                            D::VectorBinary {
                                op: V::Xor,
                                args: [quotient, sign],
                            },
                        );
                        emit(
                            f,
                            vector,
                            D::VectorBinary {
                                op: V::Isub,
                                args: [biased, sign],
                            },
                        )
                    };
                    if plan.negative {
                        let zero = splat(f, 0);
                        D::VectorBinary {
                            op: V::Isub,
                            args: [zero, quotient],
                        }
                    } else {
                        mapping.insert(result.unwrap(), quotient);
                        continue;
                    }
                }
                D::Binary { op, args } => D::VectorBinary {
                    op: target.binary(op, shape.lane_type()).unwrap(),
                    args: args.map(|v| mapping[&f.resolve(v)]),
                },
                D::Icmp { cond, args } => D::VectorIcmp {
                    cond,
                    args: args.map(|v| mapping[&f.resolve(v)]),
                },
                // Every accepted select predicate is an integer comparison:
                // its vector mask is canonical, so selecting zero needs only
                // a packed AND, with no second mask normalization or blending.
                D::Select { args } if int_const(f, args[2]) == Some(0) => D::VectorBinary {
                    op: V::And,
                    args: [
                        select_mask(f, vector, c, &mapping, args[0], shape),
                        mapping[&f.resolve(args[1])],
                    ],
                },
                D::Select { args }
                    if target == VectorTarget::Aarch64Neon
                        && shape == VectorType::I32x4
                        && reduction_minmax(f, args).is_some() =>
                {
                    D::VectorBinary {
                        op: reduction_minmax(f, args).unwrap(),
                        args: [mapping[&f.resolve(args[1])], mapping[&f.resolve(args[2])]],
                    }
                }
                D::Select { args } => D::VectorSelect {
                    args: [
                        select_mask(f, vector, c, &mapping, args[0], shape),
                        mapping[&f.resolve(args[1])],
                        mapping[&f.resolve(args[2])],
                    ],
                },
                D::Convert { .. } if c.predicates.contains_key(&result.unwrap()) => {
                    let mask = c.predicates[&result.unwrap()];
                    let predicate_shape = c.widths[&mask];
                    let boolean_inst = f.append_inst(
                        vector,
                        D::VectorBinary {
                            op: V::And,
                            args: [mapping[&mask], numeric_ones[&predicate_shape]],
                        },
                    );
                    f.set_inst_loc(boolean_inst, f.inst_loc(i));
                    let boolean = f.first_result(boolean_inst);
                    if predicate_shape == shape {
                        mapping.insert(result.unwrap(), boolean);
                        continue;
                    }
                    D::Convert {
                        op: ConvertOp::UwidenLow,
                        ty: Type::Vector(shape),
                        arg: boolean,
                    }
                }
                D::Convert { .. } if c.widening_inputs.contains_key(&result.unwrap()) => {
                    let (input, op) = c.widening_inputs[&result.unwrap()];
                    D::Convert {
                        op: if op == ConvertOp::Sext {
                            ConvertOp::SwidenLow
                        } else {
                            ConvertOp::UwidenLow
                        },
                        ty: Type::Vector(shape),
                        arg: mapping[&input],
                    }
                }
                D::Convert { .. } if c.casts.contains_key(&result.unwrap()) => {
                    let v = result.unwrap();
                    let cast = c.casts[&v];
                    let (mask, sign) = cast_masks[&v];
                    let mut input = mapping[&cast.input];
                    if f.value_type(input) != Type::Vector(shape) {
                        input = emit(
                            f,
                            vector,
                            D::Convert {
                                op: ConvertOp::UwidenLow,
                                ty: Type::Vector(shape),
                                arg: input,
                            },
                        );
                    }
                    // Signed truncation followed by extension is a lane-local
                    // shift pair. This avoids three mask constants/operations.
                    if sign.is_some()
                        && target == VectorTarget::Aarch64Neon
                        && shape == VectorType::I32x4
                    {
                        let shift = reduction_splat(
                            f,
                            setup,
                            shape,
                            i64::from(shape.lane_type().bytes().unwrap() * 8 - cast.bits),
                        );
                        let shifted = emit(
                            f,
                            vector,
                            D::VectorBinary {
                                op: V::Shl,
                                args: [input, shift],
                            },
                        );
                        D::VectorBinary {
                            op: V::Sshr,
                            args: [shifted, shift],
                        }
                    } else {
                        let masked = emit(
                            f,
                            vector,
                            D::VectorBinary {
                                op: V::And,
                                args: [input, mask],
                            },
                        );
                        if let Some(sign) = sign {
                            let biased = emit(
                                f,
                                vector,
                                D::VectorBinary {
                                    op: V::Xor,
                                    args: [masked, sign],
                                },
                            );
                            D::VectorBinary {
                                op: V::Isub,
                                args: [biased, sign],
                            }
                        } else {
                            mapping.insert(v, masked);
                            continue;
                        }
                    }
                }
                _ => continue,
            };
            let new = f.append_inst(vector, data);
            f.set_inst_loc(new, f.inst_loc(i));
            mapping.insert(result.unwrap(), f.first_result(new));
        }
        if let Some((_, input, op)) = split {
            let value = mapping[&input];
            for half in 0..2 {
                let op = if half == 0 {
                    op
                } else if op == ConvertOp::SwidenLow {
                    ConvertOp::SwidenHigh
                } else {
                    ConvertOp::UwidenHigh
                };
                let widened = emit(
                    f,
                    vector,
                    D::Convert {
                        op,
                        ty: Type::Vector(c.shape),
                        arg: value,
                    },
                );
                let sum = sums[chunk * halves + half];
                next_sums.push(emit(
                    f,
                    vector,
                    D::VectorBinary {
                        op: V::Iadd,
                        args: [sum, widened],
                    },
                ));
            }
        } else {
            next_sums.extend(reductions.iter().map(|&(_, _, update)| mapping[&update]));
        }
    }
    let step = iconst(f, vector, ty, group);
    let next = bin(f, vector, B::Isub, remaining, step);
    let mut args = vec![next];
    args.extend_from_slice(&next_sums);
    let mut bases: Vec<_> = pointers.keys().copied().collect();
    bases.sort();
    for base in bases {
        let step = iconst(
            f,
            vector,
            Type::I64,
            unroll * lanes * i64::from(c.stream_bytes),
        );
        args.push(bin(f, vector, B::Ptradd, pointers[&base], step));
    }
    let zero = iconst(f, vector, ty, 0);
    let more = cmp(f, vector, IntCC::Ne, next, zero);
    let finish = f.create_block();
    branch(f, vector, more, vector, args, finish, vec![]);
    let mut tail = vec![end];
    for (index, &(_, initial, _)) in reductions.iter().enumerate() {
        let mut sum = next_sums[index];
        for chunk in 1..unroll as usize * halves {
            sum = emit(
                f,
                finish,
                D::VectorBinary {
                    op: V::Iadd,
                    args: [sum, next_sums[chunk * reductions.len() + index]],
                },
            );
        }
        let lanes = emit(
            f,
            finish,
            D::VectorReduce {
                op: keel_ir::VectorReduceOp::Add,
                arg: sum,
            },
        );
        let scalar = bin(f, finish, B::Iadd, initial, lanes);
        tail.push(scalar);
    }
    jump(f, finish, c.header, tail);
}

fn transform(f: &mut Function, mut c: Candidate, context: crate::OptimizationContext) {
    let target = context.target;
    // Keep rejected candidates untouched. Only accepted loops move their pure
    // header literals and body addresses, preserving SSA identities for scalar
    // tails and exits.
    let header = f.block_insts(c.header);
    let mut literals = header[..header.len() - 2].to_vec();
    literals.append(&mut c.hoisted);
    let pre_jump = *f.block_insts(c.pre).last().unwrap();
    for literal in literals {
        f.move_inst(literal, keel_ir::InsertPoint::Before(pre_jump));
    }
    let guard = f.create_block();
    let entry = guard;
    let setup = f.create_block();
    let vector = f.create_block();
    let ty = f.value_type(c.iv);
    let vi = f.append_block_param(vector, ty);
    let vector_lanes = i64::from(c.shape.lanes());
    // The lanes of a map are independent, so a short body runs several vectors
    // per iteration. The trip-count guard below ensures at least one iteration.
    let only_arithmetic = f.block_insts(c.body).iter().all(|&i| {
        !matches!(
            f.inst_data(i),
            D::Unary { .. } | D::Binary { op: B::Fdiv, .. }
        )
    });
    // Copies and fills gain less than their larger body costs an inliner.
    let computes = f.block_insts(c.body).iter().any(|&i| {
        matches!(f.inst_data(i), D::Binary { .. })
            && c.vectors.contains(&f.resolve(f.first_result(i)))
    });
    let unroll = if target == VectorTarget::Aarch64Neon
        && matches!(c.output, Output::Store(_))
        && keel_ir::FunctionPolicy::resolve(&f.attrs).is_ok_and(|p| p.unroll != Some(false))
        && only_arithmetic
        && computes
    {
        // A body with more vectors fills a wide core with fewer copies.
        match (c.vectors.len(), c.addresses.len()) {
            (..=16, ..=3) => 4,
            (..=24, ..=MAX_STREAMS) => 2,
            _ => 1,
        }
    } else {
        1
    };
    let bytes = c.stream_bytes;
    let zero = iconst(f, guard, ty, 0);
    let min = iconst(f, guard, ty, vector_lanes * 4);
    let from_zero = int_const(f, c.start) == Some(0);
    let count = if from_zero {
        c.bound
    } else {
        bin(f, guard, B::Isub, c.bound, c.start)
    };
    let enough = cmp(
        f,
        guard,
        if c.signed && from_zero {
            IntCC::Sge
        } else {
            IntCC::Uge
        },
        count,
        min,
    );
    let mut safe = enough;
    if !from_zero {
        // Subtraction alone can turn an empty range into a huge unsigned count.
        let ordered = cmp(
            f,
            guard,
            if c.signed { IntCC::Sge } else { IntCC::Uge },
            c.bound,
            c.start,
        );
        safe = bin(f, guard, B::And, safe, ordered);
        if c.signed {
            // Vector address reconstruction zero-extends i32 indices. Negative
            // starts retain the original scalar sign-extension and arithmetic.
            let nonnegative = cmp(f, guard, IntCC::Sge, c.start, zero);
            safe = bin(f, guard, B::And, safe, nonnegative);
        }
    }
    let mut scalar_args = vec![c.start];
    if let Output::Sum { initial, .. } = c.output {
        scalar_args.push(initial);
        scalar_args.extend(c.extra_sums.iter().map(|r| r.initial));
    }
    // Short, reversed and negative ranges take the scalar path before any
    // pointer-wrap or overlap checks. Those checks only serve vector execution.
    let reduction = matches!(c.output, Output::Sum { .. });
    let range = f.create_block();
    branch(f, guard, safe, range, vec![], c.header, scalar_args.clone());
    let guard = range;
    let n64 = if ty == Type::I64 {
        c.bound
    } else {
        emit(
            f,
            guard,
            D::Convert {
                op: ConvertOp::Uext,
                ty: Type::I64,
                arg: c.bound,
            },
        )
    };
    let len = if bytes == 1 {
        n64
    } else {
        let shift = iconst(f, guard, Type::I64, i64::from(bytes.trailing_zeros()));
        let len = bin(f, guard, B::Shl, n64, shift);
        let recovered = bin(f, guard, B::Ushr, len, shift);
        let fits = cmp(f, guard, IntCC::Eq, n64, recovered);
        safe = fits;
        len
    };
    // Hoist base + offset*element_size only after checking that the
    // original address-width addition and scaling do not wrap anywhere in
    // the vector range. Rejecting valid wrapping inputs is fine: scalar
    // fallback retains their exact address arithmetic and first fault.
    let mut displacements: Vec<_> = c.displacements.iter().map(|(&a, &n)| (a, n)).collect();
    displacements.sort();
    let mut displaced = FxHashMap::default();
    for (address, n) in displacements {
        // Pointer arithmetic is modular, so moving a literal to the base keeps
        // every address. The range check below covers the moved base.
        let base = c.addresses[&address];
        let moved = *displaced.entry((base, n)).or_insert_with(|| {
            let offset = iconst(f, guard, Type::I64, n.wrapping_mul(i64::from(bytes)));
            bin(f, guard, B::Ptradd, base, offset)
        });
        c.addresses.insert(address, moved);
    }
    let mut offsets: Vec<_> = c.offsets.iter().map(|(&a, &o)| (a, o)).collect();
    offsets.sort();
    for (address, offset) in offsets {
        let last = bin(f, guard, B::Iadd, offset, n64);
        let nowrap = cmp(f, guard, IntCC::Uge, last, offset);
        safe = bin(f, guard, B::And, safe, nowrap);
        let shift = iconst(f, guard, Type::I64, i64::from(bytes.trailing_zeros()));
        let scaled_end = bin(f, guard, B::Shl, last, shift);
        let recovered = bin(f, guard, B::Ushr, scaled_end, shift);
        let fits = cmp(f, guard, IntCC::Eq, last, recovered);
        safe = bin(f, guard, B::And, safe, fits);
        let scaled = bin(f, guard, B::Shl, offset, shift);
        let base = c.addresses[&address];
        let p = emit(
            f,
            guard,
            D::Convert {
                op: ConvertOp::PtrToInt,
                ty: Type::I64,
                arg: base,
            },
        );
        let adjusted = bin(f, guard, B::Iadd, p, scaled);
        let nowrap = cmp(f, guard, IntCC::Uge, adjusted, p);
        safe = bin(f, guard, B::And, safe, nowrap);
        let base = bin(f, guard, B::Ptradd, base, scaled);
        c.addresses.insert(address, base);
    }
    let dst = match c.output {
        Output::Store(store) => {
            let D::Store { addr, .. } = *f.inst_data(store) else {
                unreachable!()
            };
            Some(c.addresses[&f.resolve(addr)])
        }
        Output::Sum { .. } => None,
    };
    let mut bases: Vec<_> = c.addresses.values().copied().collect();
    bases.sort();
    bases.dedup();
    let mut ints = BTreeMap::new();
    for base in bases {
        let p = emit(
            f,
            guard,
            D::Convert {
                op: ConvertOp::PtrToInt,
                ty: Type::I64,
                arg: base,
            },
        );
        let end = bin(f, guard, B::Iadd, p, len);
        let nowrap = cmp(f, guard, IntCC::Uge, end, p);
        safe = bin(f, guard, B::And, safe, nowrap);
        ints.insert(base, p);
    }
    for (&base, &p) in &ints {
        let Some(dst) = dst else {
            break;
        };
        if base == dst {
            continue;
        }
        let d = ints[&dst];
        let same = cmp(f, guard, IntCC::Eq, p, d);
        let delta = bin(f, guard, B::Isub, p, d);
        let reverse = bin(f, guard, B::Isub, d, p);
        let forward = cmp(f, guard, IntCC::Uge, delta, len);
        let backward = cmp(f, guard, IntCC::Uge, reverse, len);
        let disjoint = bin(f, guard, B::And, forward, backward);
        let ok = bin(f, guard, B::Or, same, disjoint);
        safe = bin(f, guard, B::And, safe, ok);
    }
    branch(f, guard, safe, setup, vec![], c.header, scalar_args);
    *f.inst_data_mut(pre_jump) = D::Jump {
        dest: BlockCall {
            cold: false,
            block: entry,
            args: vec![],
        },
    };
    let setup = if context.disable_memset_idiom {
        setup
    } else if let Some(next) = fill_path(f, &c, setup, dst, len) {
        next
    } else {
        f.remove_block(vector);
        return;
    };
    if reduction {
        reduce_body(f, &c, target, setup, vector, vi, count);
        return;
    }
    let end_of = |f: &mut Function, lanes: i64| {
        let round = iconst(f, setup, ty, i64::from(lanes.trailing_zeros()));
        let groups = bin(f, setup, B::Ushr, count, round);
        let length = bin(f, setup, B::Shl, groups, round);
        if from_zero {
            length
        } else {
            bin(f, setup, B::Iadd, c.start, length)
        }
    };
    let end = end_of(f, vector_lanes);
    let mut mapping = FxHashMap::default();
    // Broadcast invariants once, outside the vector loop. Local literals are
    // cloned here too; the scalar body retains its original definitions.
    let mut values: Vec<_> = c.vectors.iter().copied().collect();
    values.sort();
    for v in values {
        let scalar = match def(f, v) {
            Some(i) if f.inst_block(i) == c.body => match f.inst_data(i) {
                D::Iconst { .. } | D::Fconst { .. } => emit(f, setup, f.inst_data(i).clone()),
                _ => continue,
            },
            _ => v,
        };
        let splat = emit(
            f,
            setup,
            D::VectorSplat {
                ty: Type::Vector(c.shape),
                arg: scalar,
            },
        );
        mapping.insert(v, splat);
    }
    if unroll > 1 {
        let wide_end = end_of(f, vector_lanes * unroll);
        let wide = f.create_block();
        let i = f.append_block_param(wide, ty);
        jump(f, setup, wide, vec![c.start]);
        let next = map_body(f, &c, target, &mut mapping, (wide, i), unroll);
        let rest = f.create_block();
        let more = cmp(f, wide, IntCC::Ult, next, wide_end);
        branch(f, wide, more, wide, vec![next], rest, vec![]);
        let more = cmp(f, rest, IntCC::Ult, next, end);
        branch(f, rest, more, vector, vec![next], c.header, vec![next]);
    } else {
        jump(f, setup, vector, vec![c.start]);
    }
    let next = map_body(f, &c, target, &mut mapping, (vector, vi), 1);
    let more = cmp(f, vector, IntCC::Ult, next, end);
    branch(f, vector, more, vector, vec![next], c.header, vec![next]);
}

/// The range checks already proved the whole output fits. A uniform byte
/// fill consumes it, including the tail. An invariant word can become a
/// literal only after its caller inlines this loop, so guard that case too.
fn fill_path(
    f: &mut Function,
    c: &Candidate,
    setup: Block,
    dst: Option<Value>,
    len: Value,
) -> Option<Block> {
    use keel_ir::InsertPoint::End;
    let Output::Store(store) = c.output else {
        return Some(setup);
    };
    let D::Store { value, .. } = *f.inst_data(store) else {
        unreachable!()
    };
    let value = f.resolve(value);
    let ty = f.value_type(value);
    if !ty.is_int()
        || int_const(f, c.start) != Some(0)
        || f.name == "memset"
        || f.name == "bzero"
        || def(f, value).is_some_and(|i| f.inst_block(i) == c.body && int_const(f, value).is_none())
    {
        return Some(setup);
    }
    let mut fallback = None;
    let (fill, byte) = if int_const(f, value).is_some() {
        let Some(byte) = crate::ir_match::splat_byte(f, value) else {
            return Some(setup);
        };
        (setup, iconst(f, setup, Type::I8, i64::from(byte as i8)))
    } else if ty == Type::I8 {
        (setup, value)
    } else {
        let byte = f.ins(End(setup)).trunc(Type::I8, value);
        let low = f.ins(End(setup)).uext(ty, byte);
        let pattern = iconst(
            f,
            setup,
            ty,
            ((u64::MAX / 255) >> (64 - c.stream_bytes * 8)) as i64,
        );
        let repeated = bin(f, setup, B::Imul, low, pattern);
        let uniform = cmp(f, setup, IntCC::Eq, repeated, value);
        let fill = f.create_block();
        let vector = f.create_block();
        branch(f, setup, uniform, fill, vec![], vector, vec![]);
        fallback = Some(vector);
        (fill, byte)
    };
    f.ins(End(fill)).intrinsic(
        keel_ir::Intrinsic::Memset,
        &[dst.expect("store destination"), byte, len],
    );
    jump(f, fill, c.header, vec![c.bound]);
    fallback
}

/// Emits `unroll` vectors of a map into `vector`, whose counter is `vi`.
/// Returns the next counter.
fn map_body(
    f: &mut Function,
    c: &Candidate,
    target: VectorTarget,
    mapping: &mut FxHashMap<Value, Value>,
    (vector, vi): (Block, Value),
    unroll: i64,
) -> Value {
    let ty = f.value_type(vi);
    let bytes = c.stream_bytes;
    let vector_lanes = i64::from(c.shape.lanes());
    mapping.insert(c.iv, vi);
    // Rebuild addresses from the vector induction, avoiding scalar address
    // conversion/sign-extension subtleties after grouping iterations.
    let index = if ty == Type::I64 {
        vi
    } else {
        emit(
            f,
            vector,
            D::Convert {
                op: ConvertOp::Uext,
                ty: Type::I64,
                arg: vi,
            },
        )
    };
    let offset = if bytes == 1 {
        index
    } else {
        let shift = iconst(f, vector, Type::I64, i64::from(bytes.trailing_zeros()));
        bin(f, vector, B::Shl, index, shift)
    };
    let mut addresses: Vec<_> = c.addresses.iter().map(|(&a, &b)| (a, b)).collect();
    addresses.sort();
    for (_, address) in &mut addresses {
        *address = bin(f, vector, B::Ptradd, *address, offset);
    }
    for chunk in 0..unroll {
        for &(a, first) in &addresses {
            let ptr = if chunk == 0 {
                first
            } else {
                let delta = chunk * vector_lanes * i64::from(bytes);
                let delta = iconst(f, vector, Type::I64, delta);
                bin(f, vector, B::Ptradd, first, delta)
            };
            mapping.insert(a, ptr);
        }
        for i in f.block_insts(c.body).to_vec() {
            let original = f.inst_data(i).clone();
            let result = f.inst_results(i).first().copied().map(|v| f.resolve(v));
            let data = match original {
                D::Load {
                    mut flags, addr, ..
                } if result.is_some_and(|v| c.vectors.contains(&v)) => {
                    flags.align = flags.align.min(bytes);
                    D::Load {
                        flags,
                        ty: Type::Vector(c.shape),
                        addr: mapping[&f.resolve(addr)],
                    }
                }
                D::Unary {
                    op: op @ (keel_ir::UnaryOp::Fsqrt | keel_ir::UnaryOp::Fabs),
                    arg,
                } if result.is_some_and(|v| c.vectors.contains(&v)) => D::VectorUnary {
                    op,
                    arg: mapping[&f.resolve(arg)],
                },
                D::Binary { op, args } if result.is_some_and(|v| c.vectors.contains(&v)) => {
                    D::VectorBinary {
                        op: target.binary(op, c.shape.lane_type()).unwrap(),
                        args: args.map(|v| mapping[&f.resolve(v)]),
                    }
                }
                D::Store {
                    mut flags,
                    value,
                    addr,
                } => {
                    flags.align = flags.align.min(bytes);
                    D::Store {
                        flags,
                        value: mapping[&f.resolve(value)],
                        addr: mapping[&f.resolve(addr)],
                    }
                }
                _ => continue,
            };
            let new = f.append_inst(vector, data);
            f.set_inst_loc(new, f.inst_loc(i));
            if let Some(v) = result {
                mapping.insert(v, f.first_result(new));
            }
        }
    }
    let step = iconst(f, vector, ty, vector_lanes * unroll);
    bin(f, vector, B::Iadd, vi, step)
}

fn run_candidates(f: &mut Function, target: VectorTarget, reductions: bool) -> bool {
    run_candidates_with_budget(f, target, reductions, false)
}
fn run_candidates_with_budget(
    f: &mut Function,
    target: VectorTarget,
    reductions: bool,
    fast: bool,
) -> bool {
    run_candidates_with_context(f, target.into(), reductions, fast)
}

/// Upgrade only an already eligible plain load.i32 -> sext.i64 -> iadd recurrence.
/// Eligibility has proved nonvolatile memory, one ordered read, no escaping values,
/// and the existing range/pointer guards. No source arithmetic changes its ring.
fn prefer_wide_plain_signed_sum(f: &Function, c: &mut Candidate) {
    let Output::Sum {
        accumulator,
        update,
        ..
    } = c.output
    else {
        return;
    };
    if c.shape != VectorType::I64x2
        || c.addresses.len() != 1
        || !c.extra_sums.is_empty()
        || !c.casts.is_empty()
        || c.vectors.len() != 3
        || c.widening_inputs.len() != 1
    {
        return;
    }
    let D::Binary { op: B::Iadd, args } = *f.inst_data(def(f, update).unwrap()) else {
        return;
    };
    let contribution = if f.resolve(args[0]) == accumulator {
        args[1]
    } else if f.resolve(args[1]) == accumulator {
        args[0]
    } else {
        return;
    };
    let contribution = f.resolve(contribution);
    let Some(&(input, ConvertOp::Sext)) = c.widening_inputs.get(&contribution) else {
        return;
    };
    if !def(f, input).is_some_and(
        |i| matches!(f.inst_data(i), D::Load { ty: Type::I32, flags, .. } if !flags.volatile),
    ) {
        return;
    }
    c.shape = VectorType::I64x4;
    c.widths.insert(contribution, VectorType::I64x4);
    // Source stays i32x4; reduction_load now reads exactly its four lanes.
}

fn run_candidates_with_context(
    f: &mut Function,
    context: crate::OptimizationContext,
    reductions: bool,
    fast: bool,
) -> bool {
    let target = context.target;
    let headers: Vec<_> = f.blocks().collect();
    let mut changed = false;
    let mut shared = Shared::default();
    let mut facts = region::Facts::default();
    for header in headers {
        if !f.is_block_inserted(header)
            || f.block_params(header).len() != if reductions { 2 } else { 1 }
        {
            continue;
        }
        if let Some(mut c) = analyze(
            f,
            header,
            target,
            &mut shared,
            AnalysisOptions {
                affine: !reductions,
                casts: false,
                multi: false,
                conditional: reductions && !fast,
            },
        ) {
            if fast && (c.addresses.len() != 1 || c.vectors.len() > 8) {
                continue;
            }
            // The recipe below loads as many elements as the sum has lanes.
            // `region` loads whole vectors of bytes and halfwords.
            if reductions
                && !fast
                && target == VectorTarget::Aarch64Neon
                && c.stream_bytes < 4
                && region::run_loop(f, &mut facts, header, target, false)
            {
                shared.invalidate();
                changed = true;
                continue;
            }
            if !fast
                && target == VectorTarget::X86Sse2
                && context.capabilities.prefer_wide_signed_i32_sum()
            {
                prefer_wide_plain_signed_sum(f, &mut c);
            }
            transform(f, c, context);
            shared.invalidate();
            facts.invalidate();
            changed = true;
        }
    }
    changed
}
fn run(f: &mut Function, context: crate::OptimizationContext) -> bool {
    // Every cycle has at least one edge that does not increase the block
    // number, regardless of where the blocks occur in the layout.
    if !f.blocks().any(|block| {
        f.block_insts(block).last().is_some_and(|&term| {
            f.inst_data(term)
                .branch_dests()
                .iter()
                .any(|dest| dest.block <= block)
        })
    }) {
        return false;
    }
    let mut changed = run_candidates_with_context(f, context, false, false);
    changed |= region::run(f, context.target, true);
    scan::run(f) || changed
}

fn run_extended(f: &mut Function, target: VectorTarget, casts: bool, multi: bool) -> bool {
    let headers: Vec<_> = f.blocks().collect();
    let mut changed = false;
    let mut shared = Shared::default();
    for header in headers {
        if !f.is_block_inserted(header)
            || !(2..=if multi { 5 } else { 2 }).contains(&f.block_params(header).len())
        {
            continue;
        }
        if let Some(c) = analyze(
            f,
            header,
            target,
            &mut shared,
            AnalysisOptions {
                affine: true,
                casts,
                multi,
                conditional: true,
            },
        ) {
            transform(f, c, target.into());
            shared.invalidate();
            changed = true;
        }
    }
    changed
}

/// Whether a reachable block has a successor at or before it in reverse
/// postorder, as every cycle of reachable blocks does.
fn reachable_cycle(f: &Function) -> bool {
    let analysis = crate::analysis::get(f);
    let rpo = analysis.dom.rpo();
    let mut position = vec![usize::MAX; f.num_blocks()];
    for (i, &block) in rpo.iter().enumerate() {
        position[keel_ir::EntityRef::index(block)] = i;
    }
    rpo.iter().enumerate().any(|(i, &block)| {
        analysis
            .cfg
            .succs(block)
            .iter()
            .any(|&s| position[keel_ir::EntityRef::index(s)] <= i)
    })
}

/// C conditional expressions initially have diamond CFGs. Normalize only a
/// bounded private trial and publish it only after a reduction vectorizes.
/// Rejected candidates do not leave extra selects or change unrelated layouts.
fn normalize_conditional_loop(f: &mut Function, target: VectorTarget, multi: bool) -> bool {
    if !at_most(f.layout_insts(), 256) || !at_most(f.blocks(), 16) {
        return false;
    }
    if !f
        .blocks()
        .any(|b| Some(b) != f.entry_block() && f.block_params(b).len() >= 2)
    {
        return false;
    }
    // A reduction needs a loop. The trial's cleanup only removes, bypasses
    // or splits edges, which never closes a cycle or reaches unreachable
    // code, so an acyclic function cannot gain one.
    if !reachable_cycle(f) {
        return false;
    }
    let mut trial = crate::analysis::TrialGuard::clone_of(f);
    crate::load_reuse::run(&mut trial);
    // A C ternary often skips one arm and enters the join directly. Give
    // that edge an empty block so the existing, guarded diamond converter
    // can validate and normalize it without speculating memory operations.
    for head in trial.blocks().collect::<Vec<_>>() {
        let Some(&term) = trial.block_insts(head).last() else {
            continue;
        };
        let D::Brif { cond, mut dests } = trial.inst_data(term).clone() else {
            continue;
        };
        for direct in 0..2 {
            let arm = dests[1 - direct].block;
            let Some(&last) = trial.block_insts(arm).last() else {
                continue;
            };
            if !matches!(trial.inst_data(last), D::Jump { dest } if dest.block == dests[direct].block)
            {
                continue;
            }
            let bridge = trial.create_block();
            trial.append_inst(
                bridge,
                D::Jump {
                    dest: dests[direct].clone(),
                },
            );
            dests[direct] = BlockCall {
                cold: false,
                block: bridge,
                args: vec![],
            };
            *trial.inst_data_mut(term) = D::Brif { cond, dests };
            break;
        }
    }
    let converted = crate::if_convert::run(&mut trial);
    crate::simplify_cfg::run(&mut trial);
    crate::phi_simplify::run(&mut trial);
    crate::dce::run(&mut trial);
    let normalized = multi && normalize_multi_recurrences(&mut trial);
    if !converted && !normalized {
        return false;
    }
    crate::phi_simplify::run(&mut trial);
    crate::dce::run(&mut trial);
    if !(if multi {
        run_extended(&mut trial, target, true, true)
    } else {
        run_candidates(&mut trial, target, true)
    }) {
        return false;
    }
    trial.commit(f);
    true
}

/// Canonicalize wrapping conditional sums and remove a unit counter whose only
/// observations are after the loop. This runs only inside a private trial.
fn normalize_multi_recurrences(f: &mut Function) -> bool {
    let mut changed = false;
    for header in f.blocks().collect::<Vec<_>>() {
        let params = f.block_params(header).to_vec();
        if !(3..=6).contains(&params.len()) {
            continue;
        }
        let mut analysis = None;
        let Some(CountedLoop {
            shape:
                TwoBlockLoop {
                    body,
                    pre,
                    body_edge: 0,
                    back,
                    entry,
                },
            iv,
            bound,
            signed: false,
            ..
        }) = CountedLoop::find(f, &mut analysis, header)
        else {
            continue;
        };
        let analysis = analysis.expect("CountedLoop::find computed the analyses");
        let [_, branch] = *f.block_insts(header) else {
            continue;
        };
        let D::Brif { ref dests, .. } = *f.inst_data(branch) else {
            unreachable!()
        };
        if dests.iter().any(|d| !d.args.is_empty()) {
            continue;
        }
        let D::Jump { dest: back_dest } = f.inst_data(back).clone() else {
            unreachable!()
        };
        let D::Jump { dest: entry_dest } = f.inst_data(entry).clone() else {
            unreachable!()
        };
        let unit = |f: &Function, value, accumulator| {
            def(f, value).is_some_and(|i| {
                matches!(*f.inst_data(i),
                D::Binary { op: B::Iadd, args } if
                (f.resolve(args[0]) == accumulator && int_const(f, args[1]) == Some(1)) ||
                (f.resolve(args[1]) == accumulator && int_const(f, args[0]) == Some(1)))
            })
        };
        for index in (1..params.len()).rev() {
            let accumulator = params[index];
            let ty = f.value_type(accumulator);
            if !matches!(ty, Type::I32 | Type::I64) {
                continue;
            }
            let update = f.resolve(back_dest.args[index]);
            let Some(root) = def(f, update) else {
                continue;
            };
            if f.inst_block(root) != body {
                continue;
            }
            // select(p, a+x, a) -> a + select(p, x, 0), in the same ring.
            if let D::Select {
                args: [cond, yes, no],
            } = *f.inst_data(root)
            {
                let args = [yes, no];
                for chosen in 0..2 {
                    if f.resolve(args[1 - chosen]) != accumulator {
                        continue;
                    }
                    let Some(add) = def(f, args[chosen]) else {
                        continue;
                    };
                    let D::Binary {
                        op: B::Iadd,
                        args: operands,
                    } = *f.inst_data(add)
                    else {
                        continue;
                    };
                    let value = if f.resolve(operands[0]) == accumulator {
                        operands[1]
                    } else if f.resolve(operands[1]) == accumulator {
                        operands[0]
                    } else {
                        continue;
                    };
                    let zero = f.insert_inst(keel_ir::InsertPoint::Before(root), D::iconst(ty, 0));
                    let mut arms = [f.first_result(zero); 2];
                    arms[chosen] = value;
                    let masked = f.insert_inst(
                        keel_ir::InsertPoint::Before(root),
                        D::Select {
                            args: [cond, arms[0], arms[1]],
                        },
                    );
                    *f.inst_data_mut(root) = D::Binary {
                        op: B::Iadd,
                        args: [accumulator, f.first_result(masked)],
                    };
                    changed = true;
                    break;
                }
            }
            if !unit(f, update, accumulator) || ty.bytes() > f.value_type(iv).bytes() {
                continue;
            }
            if back_dest
                .args
                .iter()
                .filter(|&&v| f.resolve(v) == update)
                .count()
                != 1
            {
                continue;
            }
            if f.layout_insts().any(|(_, i)| {
                i != back && {
                    let mut used = false;
                    f.inst_data(i)
                        .for_each_operand(|v| used |= f.resolve(v) == update);
                    used
                }
            }) {
                continue;
            }
            let initial = f.resolve(entry_dest.args[index]);
            let start = f.resolve(entry_dest.args[0]);
            if !invariant(f, &analysis.dom, pre, initial)
                || !invariant(f, &analysis.dom, pre, start)
                || !invariant(f, &analysis.dom, pre, bound)
            {
                continue;
            }
            let users: Vec<_> = f
                .layout_insts()
                .filter(|&(_, i)| {
                    let mut uses = false;
                    f.inst_data(i)
                        .for_each_operand(|v| uses |= f.resolve(v) == accumulator);
                    uses
                })
                .collect();
            if users.iter().any(|&(b, i)| {
                i != root && (b == body || b == header || !analysis.dom.dominates(header, b))
            }) {
                continue;
            }
            // Full-loop observations use max(bound-start, 0), not the live
            // induction variable, which vectorization replaces with a countdown.
            let anchor = entry;
            let difference = f.insert_inst(
                keel_ir::InsertPoint::Before(anchor),
                D::Binary {
                    op: B::Isub,
                    args: [bound, start],
                },
            );
            let mut delta = f.first_result(difference);
            if int_const(f, start) != Some(0) {
                let zero = f.insert_inst(
                    keel_ir::InsertPoint::Before(anchor),
                    D::iconst(f.value_type(iv), 0),
                );
                let nonempty = f.insert_inst(
                    keel_ir::InsertPoint::Before(anchor),
                    D::Icmp {
                        cond: IntCC::Ugt,
                        args: [bound, start],
                    },
                );
                let trips = f.insert_inst(
                    keel_ir::InsertPoint::Before(anchor),
                    D::Select {
                        args: [f.first_result(nonempty), delta, f.first_result(zero)],
                    },
                );
                delta = f.first_result(trips);
            }
            if f.value_type(delta) != ty {
                let narrow = f.insert_inst(
                    keel_ir::InsertPoint::Before(anchor),
                    D::Convert {
                        op: ConvertOp::Trunc,
                        ty,
                        arg: delta,
                    },
                );
                delta = f.first_result(narrow);
            }
            let sum = f.insert_inst(
                keel_ir::InsertPoint::Before(anchor),
                D::Binary {
                    op: B::Iadd,
                    args: [initial, delta],
                },
            );
            let replacement = f.first_result(sum);
            for (_, i) in users {
                if i == root {
                    continue;
                }
                let mut data = f.inst_data(i).clone();
                data.for_each_operand_mut(|v| {
                    if f.resolve(*v) == accumulator {
                        *v = replacement;
                    }
                });
                *f.inst_data_mut(i) = data;
            }
            // The counter update is now dead; remove the phi and both edge args.
            f.remove_inst(root);
            f.remove_block_param(header, index);
            for i in [entry, back] {
                f.inst_data_mut(i).branch_dests_mut()[0].args.remove(index);
            }
            changed = true;
        }
    }
    changed
}
