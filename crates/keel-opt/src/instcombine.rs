//! Local instruction combining using the IR's wrapping integer semantics.
//!
//! No reassociation of IEEE floating-point operations is permitted. Division
//! identities require a known nonzero divisor; x/x and 0/x may still trap.
//! A use worklist revisits consumers after substitutions, including when
//! layout order differs from definition order across blocks.
//!
//! Width-aware rules look at most `DEPTH` producers deep for bits that may be
//! set (masks, shifts, extensions, comparisons, counts). They remove masks
//! and shifts that cannot change a value, decide integer comparisons against
//! constants, and turn tests adjacent to a range bound into equality. Shift
//! amounts are reduced modulo the width, as the IR defines. These rules and
//! single-use constant grouping (`iadd`/`isub`/`ptradd`, ...) run only in the
//! worklist; the bounded Fast visit also handles literal extension masks.

mod byte_access;
pub(crate) mod conditions;
mod constant_division;
mod vector;

use crate::const_fold::{self, constant_ref as constant};
use crate::ir_match::int_bits;
use crate::scratch::Scratch;
use keel_ir::{
    BinaryOp, ConvertOp, EntityRef, FloatCC, Function, InsertPoint, Inst, InstData, IntCC, Type,
    UnaryOp, Value, ValueDef,
};
use std::cell::Cell;

/// Declares `Rule` and its report names in one list.
macro_rules! rules {
    ($($rule:ident = $name:literal,)*) => {
        /// The simplification rules, named for the optimization report. A
        /// rule is counted when its rewrite is applied; the report lists each
        /// invocation's nonzero counts in this order.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Rule {
            $($rule,)*
        }
        const RULE_NAMES: [&str; [$($name,)*].len()] = [$($name,)*];
    };
}

rules! {
    Vector = "vector",
    ByteLoads = "byte-loads",
    ByteStores = "byte-stores",
    OverflowConstants = "overflow-constants",
    Select = "select",
    ConstantFold = "constant-fold",
    CompareRange = "compare-range",
    IdentityZero = "identity-zero",
    SelfCancel = "self-cancel",
    Idempotent = "idempotent",
    MultiplyOne = "multiply-one",
    AnnihilateZero = "annihilate-zero",
    AllOnes = "all-ones",
    DivideOne = "divide-one",
    RemainderUnit = "remainder-unit",
    ShiftByWidth = "shift-by-width",
    MaskOfZeroExtend = "mask-of-zero-extend",
    Boolean = "boolean",
    KnownBits = "known-bits",
    Algebra = "algebra",
    PowerOfTwo = "power-of-two",
    ConstantDivision = "constant-division",
    Involution = "involution",
    NonnegativeSignExtend = "nonnegative-sign-extend",
    SameWidthConvert = "same-width-convert",
    TruncateBitwise = "truncate-bitwise",
    ConstantAddress = "constant-address",
    PointerRoundTrip = "pointer-round-trip",
    ExtensionChain = "extension-chain",
    BoundedRoundTrip = "bounded-round-trip",
    CompareSelf = "compare-self",
    CompareNarrowZero = "compare-narrow-zero",
    CompareOfCompare = "compare-of-compare",
    CompareExtensions = "compare-extensions",
    CompareField = "compare-field",
    Canonicalize = "canonicalize",
    BranchCondition = "branch-condition",
    QuotientReuse = "quotient-reuse",
    ComplementIndex = "complement-index",
    NarrowAnd = "narrow-and",
    NarrowField = "narrow-field",
    ExtendFirst = "extend-first",
    HighMultiply = "high-multiply",
}

impl Rule {
    fn hit(self) {
        HITS.with(|hits| {
            let count = &hits[self as usize];
            count.set(count.get() + 1);
        });
    }
}

thread_local! {
    static HITS: [Cell<u64>; RULE_NAMES.len()] =
        const { [const { Cell::new(0) }; RULE_NAMES.len()] };
}

/// Rule hits on this thread since the last call or [`clear_hits`], the
/// nonzero ones in rule order. Clears the counts.
pub(crate) fn take_hits() -> Vec<(&'static str, u64)> {
    HITS.with(|hits| {
        hits.iter()
            .zip(RULE_NAMES)
            .filter_map(|(count, name)| {
                let n = count.replace(0);
                (n != 0).then_some((name, n))
            })
            .collect()
    })
}

pub(crate) fn clear_hits() {
    HITS.with(|hits| hits.iter().for_each(|count| count.set(0)));
}

enum Fold {
    Value(Value),
    Data(InstData),
    Multi([InstData; 2]),
}

fn mask(ty: Type) -> u128 {
    u128::MAX >> (128 - 8 * ty.bytes().unwrap())
}

fn zero(ty: Type) -> Fold {
    Fold::Data(InstData::iconst(ty, 0))
}

fn binary(func: &Function, value: Value) -> Option<(BinaryOp, [Value; 2])> {
    let ValueDef::Result(inst, 0) = func.value_def(func.resolve(value)) else {
        return None;
    };
    let InstData::Binary { op, args } = *func.inst_data(inst) else {
        return None;
    };
    Some((op, args.map(|v| func.resolve(v))))
}

fn converted_arg(f: &Function, v: Value, expected: ConvertOp) -> Option<Value> {
    let InstData::Convert { op, arg, .. } = *f.inst_data(crate::ir_match::def(f, v)?) else {
        return None;
    };
    (op == expected).then(|| f.resolve(arg))
}

/// Use information for profitability gates only. User lists can overcount
/// (stale or removed users) but never undercount, so a shared value is never
/// mistaken for an unshared one. Only the worklist (`Users`) enables the
/// recursive known-bit rules: in Fast they cost about 3% more optimizer
/// instructions on the 44-file C corpus for a 0.2% object-size reduction
/// (2026-10-19).
#[derive(Clone, Copy)]
enum Uses<'a> {
    /// The worklist's user lists. Also enables reciprocal division expansion.
    Users(&'a LazyUsers),
    /// Fast keeps no use information: every value may be shared.
    Unknown,
}

impl Uses<'_> {
    fn single(self, func: &Function, value: Value) -> bool {
        match self {
            Uses::Users(users) => users
                .counts(func)
                .get(value.index())
                .is_some_and(|&n| n == 1),
            Uses::Unknown => false,
        }
    }

    /// Whether the only use of `value` compares it with zero for equality.
    fn only_tests_zero(self, func: &Function, value: Value) -> bool {
        let Uses::Users(users) = self else {
            return false;
        };
        if !self.single(func, value) {
            return false;
        }
        users.get(func).lists.last(value).is_some_and(|user| {
            matches!(
                *func.inst_data(user),
                InstData::Icmp { cond: IntCC::Eq | IntCC::Ne, args }
                    if args.iter().any(|&v| func.resolve(v) == value)
                        && args.iter().any(|&v| int_bits(func, v) == Some(0))
            )
        })
    }
}

/// The worklist's user lists, built on first need. A use count alone answers
/// `single` until the lists exist, and is cheaper to build. Every newly
/// inserted instruction is registered so user counts never undercount.
struct LazyUsers {
    users: std::cell::OnceCell<Users>,
    counts: std::cell::OnceCell<Scratch<u32>>,
}

impl LazyUsers {
    fn new(_func: &Function) -> Self {
        Self {
            users: std::cell::OnceCell::new(),
            counts: std::cell::OnceCell::new(),
        }
    }

    fn get(&self, func: &Function) -> &Users {
        self.users.get_or_init(|| {
            let values = func.num_values();
            let mut users = Users {
                lists: crate::user_lists::UserLists::new(values, 0),
                len: Scratch::filled(values, 0),
                tracked_insts: func.num_insts(),
            };
            for (_, inst) in func.layout_insts() {
                func.inst_data(inst)
                    .for_each_operand(|v| users.push(func.resolve(v), inst));
            }
            users
        })
    }

    /// Each value's use count: `Users::len`, from the lists once built.
    fn counts(&self, func: &Function) -> &[u32] {
        if let Some(users) = self.users.get() {
            return &users.len;
        }
        self.counts.get_or_init(|| {
            let mut counts = Scratch::filled(func.num_values(), 0u32);
            for (_, inst) in func.layout_insts() {
                func.inst_data(inst)
                    .for_each_operand(|v| counts[func.resolve(v).index()] += 1);
            }
            counts
        })
    }

    /// Call before the worklist changes the function.
    fn get_mut(&mut self, func: &Function) -> &mut Users {
        self.get(func);
        self.users.get_mut().expect("built")
    }

    /// Ensures instructions inserted after `insts` are accounted for even when
    /// no fold took place.
    fn record_new(&mut self, func: &Function, insts: usize) {
        if func.num_insts() <= insts {
            return;
        }
        if let Some(users) = self.users.get_mut() {
            users.register_new(func, insts);
        } else {
            self.counts.take();
        }
    }
}

struct Users {
    lists: crate::user_lists::UserLists<Inst>,
    len: Scratch<u32>,
    tracked_insts: usize,
}

impl Users {
    fn resize(&mut self, values: usize) {
        self.lists.resize(values);
        self.len.resize(values, 0);
    }

    fn register_new(&mut self, func: &Function, insts: usize) {
        self.resize(func.num_values());
        let start = insts.max(self.tracked_insts);
        for inst in (start..func.num_insts()).map(Inst::new) {
            if !func.is_removed(inst) {
                func.inst_data(inst)
                    .for_each_operand(|v| self.push(func.resolve(v), inst));
            }
        }
        self.tracked_insts = self.tracked_insts.max(func.num_insts());
    }

    fn push(&mut self, value: Value, user: Inst) {
        self.lists.push(value, user);
        self.len[value.index()] += 1;
    }

    fn remove(&mut self, value: Value, user: Inst) {
        self.len[value.index()] -= self.lists.remove(value, user);
    }

    fn replace(&mut self, from: Value, to: Value) {
        self.lists.move_list(from, to);
        let moved = std::mem::take(&mut self.len[from.index()]);
        self.len[to.index()] += moved;
    }
}

/// A literal before `inst`, or None if an i128 value is not representable as
/// the IR's sign-extended i64 immediate.
fn literal(func: &mut Function, inst: Inst, ty: Type, bits: u128) -> Option<Value> {
    let bits = bits & mask(ty);
    let imm = bits as i64;
    if imm as i128 as u128 & mask(ty) != bits {
        return None;
    }
    let c = func.insert_inst(InsertPoint::Before(inst), InstData::iconst(ty, imm));
    func.set_inst_loc(c, func.inst_loc(inst));
    Some(func.first_result(c))
}

/// Producers examined by `possible`: at most 15 for binary trees of this depth.
const DEPTH: u32 = 3;

/// A constant shift or rotate amount, reduced modulo the operated width.
fn count(func: &Function, value: Value, width: u32) -> Option<u32> {
    int_bits(func, value).map(|n| (n % u128::from(width)) as u32)
}

/// Conservative mask of bits that may be set, using the same bounded
/// producer walk as instruction combining.
pub(crate) fn possible_bits(func: &Function, value: Value) -> u128 {
    possible(func, value, DEPTH)
}

/// Bits that may be one in integer `value`, looking through at most `depth`
/// producers. Unknown producers and parameters give the full width.
fn possible(func: &Function, value: Value, depth: u32) -> u128 {
    let value = func.resolve(value);
    let ty = func.value_type(value);
    if !ty.is_int() {
        return u128::MAX;
    }
    let full = mask(ty);
    let ValueDef::Result(inst, index) = func.value_def(value) else {
        return full;
    };
    let data = func.inst_data(inst);
    if index != 0 {
        return if matches!(data, InstData::Overflow { .. }) {
            1
        } else {
            full
        };
    }
    let width = 8 * ty.bytes().unwrap();
    let next = |v| possible(func, v, depth - 1);
    match *data {
        InstData::Iconst { imm, .. } => imm as i128 as u128 & full,
        InstData::Icmp { .. } | InstData::Fcmp { .. } => 1,
        _ if depth == 0 => full,
        // Counts are at most the width, which is a power of two.
        InstData::Unary {
            op: UnaryOp::Clz | UnaryOp::Ctz | UnaryOp::Popcnt,
            ..
        } => (u128::MAX >> (127 - width.ilog2())) & full,
        InstData::Convert {
            op: ConvertOp::Uext,
            arg,
            ..
        } => next(arg),
        InstData::Convert {
            op: ConvertOp::Sext,
            arg,
            ..
        } => {
            let from = mask(func.value_type(arg));
            let bits = next(arg);
            if bits & (from ^ (from >> 1)) == 0 {
                bits
            } else {
                bits | (full & !from)
            }
        }
        InstData::Convert {
            op: ConvertOp::Trunc,
            arg,
            ..
        } => next(arg) & full,
        InstData::Binary { op, args: [a, b] } => match op {
            BinaryOp::And => next(a) & next(b),
            BinaryOp::Or | BinaryOp::Xor => next(a) | next(b),
            BinaryOp::Shl | BinaryOp::Ushr => match count(func, b, width) {
                Some(n) if op == BinaryOp::Shl => (next(a) << n) & full,
                Some(n) => next(a) >> n,
                None => full,
            },
            // Bounded i32 pilot: arithmetic shift has the unsigned possible
            // bits only when the existing source query proves a zero sign.
            // Unknown signs keep the full mask, including sign-fill bits.
            BinaryOp::Sshr if ty == Type::I32 => match count(func, b, width) {
                Some(n) => {
                    let source = next(a);
                    if source & (full ^ (full >> 1)) == 0 {
                        source >> n
                    } else {
                        full
                    }
                }
                None => full,
            },
            _ => full,
        },
        InstData::Select { args: [_, a, b] } => next(a) | next(b),
        _ => full,
    }
}

/// Removes masks and shifts using bits that cannot be set, and combines
/// constant shift pairs. Shift amounts are reduced modulo the width first.
fn bits_and_shifts(
    func: &mut Function,
    inst: Inst,
    op: BinaryOp,
    a: Value,
    b: Value,
    ty: Type,
) -> Option<Fold> {
    if !ty.is_int() {
        return None;
    }
    let full = mask(ty);
    let width = 8 * ty.bytes().unwrap();
    match op {
        BinaryOp::And => {
            let set = possible_bits(func, a);
            if set & possible_bits(func, b) == 0 {
                return Some(zero(ty));
            }
            let c = int_bits(func, b)?;
            (set & !c == 0).then_some(Fold::Value(a))
        }
        BinaryOp::Or => {
            let c = int_bits(func, b)?;
            (possible_bits(func, a) & !c == 0).then_some(Fold::Value(b))
        }
        BinaryOp::Shl | BinaryOp::Ushr | BinaryOp::Sshr => {
            let n = count(func, b, width)?;
            let set = possible_bits(func, a);
            let shifted = if op == BinaryOp::Shl {
                (set << n) & full
            } else {
                set >> n
            };
            if shifted == 0 {
                return Some(zero(ty));
            }
            let (inner, [x, k]) = binary(func, a)?;
            let m = count(func, k, width)?;
            let count_ty = func.value_type(b);
            let combined = |func: &mut Function, op, total: u32| {
                let total = literal(func, inst, count_ty, u128::from(total))?;
                Some(Fold::Data(InstData::Binary {
                    op,
                    args: [x, total],
                }))
            };
            match (inner, op) {
                // Clearing high or low bits is one mask operation.
                (BinaryOp::Shl, BinaryOp::Ushr)
                | (BinaryOp::Ushr | BinaryOp::Sshr, BinaryOp::Shl)
                    if m == n =>
                {
                    let keep = if op == BinaryOp::Ushr {
                        full >> n
                    } else {
                        (full << n) & full
                    };
                    let keep = literal(func, inst, ty, keep)?;
                    Some(Fold::Data(InstData::Binary {
                        op: BinaryOp::And,
                        args: [x, keep],
                    }))
                }
                (BinaryOp::Shl, BinaryOp::Shl) | (BinaryOp::Ushr, BinaryOp::Ushr) => {
                    if m + n >= width {
                        Some(zero(ty))
                    } else {
                        combined(func, op, m + n)
                    }
                }
                (BinaryOp::Sshr, BinaryOp::Sshr) => combined(func, op, (m + n).min(width - 1)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// An unsigned comparison of `x` with a value computed from it.
///
/// `x - c` wraps exactly when `x <u c`, and is then above `x`. `x + c` wraps
/// exactly when `x >=u -c` for a nonzero `c`, and is then below `x`. Masking
/// a value, shifting it right or dividing it never makes it larger.
fn compare_with_derived(
    func: &mut Function,
    inst: Inst,
    cond: IntCC,
    a: Value,
    b: Value,
) -> Option<Fold> {
    // `above`: the comparison holds when `x` is above the other value, else
    // when it is below. `strict`: it does not hold for equal values.
    for (x, other, cond) in [(a, b, cond), (b, a, cond.swapped())] {
        let (above, strict) = match cond {
            IntCC::Ugt => (true, true),
            IntCC::Uge => (true, false),
            IntCC::Ult => (false, true),
            IntCC::Ule => (false, false),
            _ => return None,
        };
        let Some((op, [p, q])) = binary(func, other) else {
            continue;
        };
        let ty = func.value_type(x);
        let icmp = |cond, bound| {
            Some(Fold::Data(InstData::Icmp {
                cond,
                args: [x, bound],
            }))
        };
        match op {
            BinaryOp::Isub if p == x => {
                // `x <u x - c` is `x <u c` for every `c`. The other strictness
                // also holds for equal values, which needs `c` nonzero.
                if above == strict && int_bits(func, q).is_none_or(|c| c == 0) {
                    return None;
                }
                return icmp(if above { IntCC::Uge } else { IntCC::Ult }, q);
            }
            BinaryOp::Iadd if p == x => {
                let c = int_bits(func, q).filter(|&c| c != 0)?;
                let bound = literal(func, inst, ty, c.wrapping_neg())?;
                return icmp(if above { IntCC::Uge } else { IntCC::Ult }, bound);
            }
            BinaryOp::And if p == x || q == x => {}
            BinaryOp::Udiv | BinaryOp::Urem if p == x => {}
            BinaryOp::Ushr if p == x => {
                // Only zero equals itself shifted right.
                let width = 8 * ty.bytes().unwrap();
                if above == strict && count(func, q, width).is_some_and(|n| n != 0) {
                    let zero = literal(func, inst, ty, 0)?;
                    return icmp(if above { IntCC::Ne } else { IntCC::Eq }, zero);
                }
            }
            _ => continue,
        }
        // The other value is at most `x`.
        return (above != strict).then(|| truth(above));
    }
    None
}

/// Integer comparisons decided by the operand's possible bits, the type's
/// bounds, or an invertible operation; adjacent ordered tests become equality.
fn compare(func: &mut Function, inst: Inst, cond: IntCC, a: Value, b: Value) -> Option<Fold> {
    let ty = func.value_type(a);
    if !ty.is_int() {
        return None;
    }
    if let Some(fold) = compare_with_derived(func, inst, cond, a, b) {
        return Some(fold);
    }
    let full = mask(ty);
    let k = int_bits(func, b);
    if matches!(cond, IntCC::Eq | IntCC::Ne)
        && let Some((op, [x, y])) = binary(func, a)
    {
        // x - y and x ^ y are zero exactly when x == y.
        if k == Some(0) && matches!(op, BinaryOp::Isub | BinaryOp::Xor) {
            let mut data = InstData::Icmp { cond, args: [x, y] };
            crate::canonicalize::normalize(func, &mut data);
            return Some(Fold::Data(data));
        }
        let target = match (op, k, int_bits(func, y)) {
            (BinaryOp::Iadd, Some(k), Some(c)) => Some(k.wrapping_sub(c)),
            (BinaryOp::Isub, Some(k), Some(c)) => Some(k.wrapping_add(c)),
            (BinaryOp::Xor, Some(k), Some(c)) => Some(k ^ c),
            _ => None,
        };
        if let Some(target) = target.and_then(|t| literal(func, inst, ty, t)) {
            return Some(Fold::Data(InstData::Icmp {
                cond,
                args: [x, target],
            }));
        }
    }
    // An unsigned remainder is below its divisor, and a division by zero traps.
    let below = match cond {
        IntCC::Ult => Some((a, b, true)),
        IntCC::Uge => Some((a, b, false)),
        IntCC::Ugt => Some((b, a, true)),
        IntCC::Ule => Some((b, a, false)),
        _ => None,
    };
    if let Some((remainder, bound, holds)) = below
        && let Some((BinaryOp::Urem, [_, divisor])) = binary(func, remainder)
        && (divisor == func.resolve(bound)
            || int_bits(func, divisor)
                .zip(int_bits(func, bound))
                .is_some_and(|(divisor, bound)| divisor != 0 && divisor <= bound))
    {
        return Some(truth(holds));
    }
    let k = k?;
    let set = possible_bits(func, a);
    if cond == IntCC::Eq || cond == IntCC::Ne {
        if k & !set != 0 {
            return Some(truth(cond == IntCC::Ne));
        }
        // A value that is 0 or 1 is 1 when it is not 0.
        return (k == 1 && set == 1)
            .then(|| literal(func, inst, ty, 0))
            .flatten()
            .map(|zero| {
                Fold::Data(InstData::Icmp {
                    cond: cond.inverted(),
                    args: [a, zero],
                })
            });
    }
    // Compare in an unsigned key space; signed order is unsigned order with
    // the sign bit flipped. [lo, hi] bounds every value of `a`.
    let signed = matches!(cond, IntCC::Slt | IntCC::Sle | IntCC::Sgt | IntCC::Sge);
    let sign = full ^ (full >> 1);
    let (key, lo, hi) = if !signed {
        (k, 0, set)
    } else if set & sign == 0 {
        (k ^ sign, sign, sign | set)
    } else {
        (k ^ sign, 0, full)
    };
    let decided = match cond {
        IntCC::Slt | IntCC::Ult => (hi < key).then_some(true).or((lo >= key).then_some(false)),
        IntCC::Sle | IntCC::Ule => (hi <= key).then_some(true).or((lo > key).then_some(false)),
        IntCC::Sgt | IntCC::Ugt => (lo > key).then_some(true).or((hi <= key).then_some(false)),
        _ => (lo >= key).then_some(true).or((hi < key).then_some(false)),
    };
    if let Some(value) = decided {
        return Some(truth(value));
    }
    // Undecided: lo < key <= hi for < and >=, lo <= key < hi for <= and >.
    let (cond, bound) = match cond {
        IntCC::Slt | IntCC::Ult if key == lo + 1 => (IntCC::Eq, lo),
        IntCC::Slt | IntCC::Ult if key == hi => (IntCC::Ne, hi),
        IntCC::Sle | IntCC::Ule if key == lo => (IntCC::Eq, lo),
        IntCC::Sle | IntCC::Ule if key + 1 == hi => (IntCC::Ne, hi),
        IntCC::Sgt | IntCC::Ugt if key == lo => (IntCC::Ne, lo),
        IntCC::Sgt | IntCC::Ugt if key + 1 == hi => (IntCC::Eq, hi),
        IntCC::Sge | IntCC::Uge if key == lo + 1 => (IntCC::Ne, lo),
        IntCC::Sge | IntCC::Uge if key == hi => (IntCC::Eq, hi),
        _ => return None,
    };
    let bound = if signed { bound ^ sign } else { bound };
    let bound = if bound == k {
        b
    } else {
        literal(func, inst, ty, bound)?
    };
    Some(Fold::Data(InstData::Icmp {
        cond,
        args: [a, bound],
    }))
}

fn truth(value: bool) -> Fold {
    Fold::Data(InstData::iconst(Type::I8, i64::from(value)))
}

fn boolean(func: &Function, op: BinaryOp, a: Value, b: Value, ty: Type) -> Option<Fold> {
    if !matches!(op, BinaryOp::And | BinaryOp::Or | BinaryOp::Xor) {
        return None;
    }
    for (a, b) in [(a, b), (b, a)] {
        if let ValueDef::Result(inst, 0) = func.value_def(b)
            && let InstData::Unary {
                op: UnaryOp::Bnot,
                arg,
            } = *func.inst_data(inst)
            && func.resolve(arg) == a
        {
            return Some(if op == BinaryOp::And {
                zero(ty)
            } else {
                Fold::Data(InstData::iconst(ty, -1))
            });
        }
        if let Some((inner, args)) = binary(func, b) {
            let other = if args[0] == a {
                Some(args[1])
            } else if args[1] == a {
                Some(args[0])
            } else {
                None
            };
            if let Some(other) = other {
                match (op, inner) {
                    (BinaryOp::And, BinaryOp::Or) | (BinaryOp::Or, BinaryOp::And) => {
                        return Some(Fold::Value(a));
                    }
                    (BinaryOp::Xor, BinaryOp::Xor) => return Some(Fold::Value(other)),
                    (BinaryOp::And, BinaryOp::And) | (BinaryOp::Or, BinaryOp::Or) => {
                        return Some(Fold::Value(b));
                    }
                    _ => {}
                }
            }
        }
    }
    None
}

/// The scalar comparison that holds exactly when `data` does not. Ordered
/// float comparisons are false for NaN, and have no opposite of their own.
fn opposite(func: &Function, data: &InstData) -> Option<InstData> {
    Some(match *data {
        InstData::Icmp { cond, args } => InstData::Icmp {
            cond: cond.inverted(),
            args: args.map(|v| func.resolve(v)),
        },
        InstData::Fcmp { cond, args } => InstData::Fcmp {
            cond: match cond {
                FloatCC::Eq => FloatCC::Ne,
                FloatCC::Ne => FloatCC::Eq,
                FloatCC::Ord => FloatCC::Uno,
                FloatCC::Uno => FloatCC::Ord,
                _ => return None,
            },
            args: args.map(|v| func.resolve(v)),
        },
        _ => return None,
    })
}

/// Match the same unordered operands of an AND/OR pair. Their wrapping sum
/// equals the sum of the operands, at every integer width.
fn and_or_sum(func: &Function, a: Value, b: Value) -> Option<[Value; 2]> {
    let (left_op, left) = binary(func, a)?;
    let (right_op, right) = binary(func, b)?;
    if matches!(
        (left_op, right_op),
        (BinaryOp::And, BinaryOp::Or) | (BinaryOp::Or, BinaryOp::And)
    ) && (left == right || left == [right[1], right[0]])
    {
        Some(left)
    } else {
        None
    }
}

/// Look through one single-use add to catch a separated AND/OR pair without
/// expanding shared computations or scanning an unbounded expression tree.
fn bitwise_sum(func: &mut Function, inst: Inst, a: Value, b: Value, uses: Uses) -> Option<Fold> {
    if let Some(args) = and_or_sum(func, a, b) {
        return Some(Fold::Data(InstData::Binary {
            op: BinaryOp::Iadd,
            args,
        }));
    }
    for (inner, other) in [(a, b), (b, a)] {
        if let Some((BinaryOp::Iadd, terms)) = binary(func, inner) {
            for i in 0..2 {
                if let Some(args) = and_or_sum(func, terms[i], other)
                    && uses.single(func, inner)
                    && uses.single(func, terms[i])
                    && uses.single(func, other)
                {
                    let sum = func.insert_inst(
                        InsertPoint::Before(inst),
                        InstData::Binary {
                            op: BinaryOp::Iadd,
                            args,
                        },
                    );
                    func.set_inst_loc(sum, func.inst_loc(inst));
                    return Some(Fold::Data(InstData::Binary {
                        op: BinaryOp::Iadd,
                        args: [func.inst_results(sum)[0], terms[1 - i]],
                    }));
                }
            }
        }
    }
    None
}

fn algebra(
    func: &mut Function,
    inst: Inst,
    op: BinaryOp,
    a: Value,
    b: Value,
    ty: Type,
    uses: Uses,
) -> Option<Fold> {
    if op == BinaryOp::Ptradd {
        return offsets(func, inst, op, a, b, uses);
    }
    if !matches!(
        op,
        BinaryOp::Iadd
            | BinaryOp::Isub
            | BinaryOp::Imul
            | BinaryOp::And
            | BinaryOp::Or
            | BinaryOp::Xor
    ) {
        return None;
    }
    if op == BinaryOp::Isub {
        if let Some((BinaryOp::Iadd, args)) = binary(func, a) {
            if args[0] == b {
                return Some(Fold::Value(args[1]));
            }
            if args[1] == b {
                return Some(Fold::Value(args[0]));
            }
        }
        if let Some((BinaryOp::Isub, [left, right])) = binary(func, b)
            && a == left
        {
            return Some(Fold::Value(right));
        }
        if let (Some((BinaryOp::Iadd, left)), Some((BinaryOp::Iadd, right))) =
            (binary(func, a), binary(func, b))
        {
            for i in 0..2 {
                for j in 0..2 {
                    if left[i] == right[j] {
                        return Some(Fold::Data(InstData::Binary {
                            op: BinaryOp::Isub,
                            args: [left[1 - i], right[1 - j]],
                        }));
                    }
                }
            }
        }
    }
    if op == BinaryOp::Iadd {
        if let Some(fold) = bitwise_sum(func, inst, a, b, uses) {
            return Some(fold);
        }
        for (a, b) in [(a, b), (b, a)] {
            if let Some((BinaryOp::Isub, [left, right])) = binary(func, a)
                && b == right
            {
                return Some(Fold::Value(left));
            }
            if let ValueDef::Result(inner, 0) = func.value_def(b)
                && let InstData::Unary {
                    op: UnaryOp::Ineg,
                    arg,
                } = *func.inst_data(inner)
                && func.resolve(arg) == a
            {
                return Some(zero(ty));
            }
        }
    }
    if matches!(op, BinaryOp::Iadd | BinaryOp::Isub) {
        return offsets(func, inst, op, a, b, uses);
    }
    // A third field can separate the two masks after inlining.
    if op == BinaryOp::Or {
        for (part, pair) in [(a, b), (b, a)] {
            if let Some((BinaryOp::And, [x, m])) = binary(func, part)
                && let Some(m) = int_bits(func, m)
                && let Some((BinaryOp::Or, [u, v])) = binary(func, pair)
                && uses.single(func, pair)
            {
                for (other, rest) in [(u, v), (v, u)] {
                    if let Some((BinaryOp::And, [y, n])) = binary(func, other)
                        && x == y
                        && let Some(n) = int_bits(func, n)
                        && uses.single(func, other)
                    {
                        let both = literal(func, inst, ty, m | n)?;
                        let masked = func.insert_inst(
                            InsertPoint::Before(inst),
                            InstData::Binary {
                                op: BinaryOp::And,
                                args: [x, both],
                            },
                        );
                        return Some(Fold::Data(InstData::Binary {
                            op,
                            args: [func.first_result(masked), rest],
                        }));
                    }
                }
            }
        }
    }
    // Two masked parts of one value are the value under both masks.
    if op == BinaryOp::Or
        && let (Some((BinaryOp::And, [x, m])), Some((BinaryOp::And, [y, n]))) =
            (binary(func, a), binary(func, b))
        && x == y
        && let (Some(m), Some(n)) = (int_bits(func, m), int_bits(func, n))
    {
        if m | n == mask(ty) {
            return Some(Fold::Value(x));
        }
        let both = literal(func, inst, ty, m | n)?;
        return Some(Fold::Data(InstData::Binary {
            op: BinaryOp::And,
            args: [x, both],
        }));
    }
    // Reassociation must remove the inner operation, rather than duplicate a
    // shared computation or merely move constants between live expressions.
    // The use count is consulted last, once the shape matches.
    if let Some((inner_op, args)) = binary(func, a)
        && inner_op == op
        && let (Some(c1), Some(c2)) = (int_bits(func, args[1]), int_bits(func, b))
        && uses.single(func, a)
    {
        let combined = match op {
            BinaryOp::Imul => c1.wrapping_mul(c2),
            BinaryOp::And => c1 & c2,
            BinaryOp::Or => c1 | c2,
            BinaryOp::Xor => c1 ^ c2,
            _ => unreachable!(),
        };
        let c = literal(func, inst, ty, combined)?;
        return Some(Fold::Data(InstData::Binary {
            op,
            args: [args[0], c],
        }));
    }
    None
}

/// Groups constant integer offsets (`iadd`/`isub`) or constant pointer
/// offsets (`ptradd`) into one, wrapping at the offset's width, under the
/// same single-use gate as other reassociation.
fn offsets(
    func: &mut Function,
    inst: Inst,
    op: BinaryOp,
    a: Value,
    b: Value,
    uses: Uses,
) -> Option<Fold> {
    let offset = |op, c: u128| match op {
        BinaryOp::Iadd | BinaryOp::Ptradd => Some(c),
        BinaryOp::Isub => Some(c.wrapping_neg()),
        _ => None,
    };
    let outer = offset(op, int_bits(func, b)?)?;
    // The use count is consulted last, once the shape matches.
    let (inner_op, [x, k]) = binary(func, a)?;
    if (inner_op == BinaryOp::Ptradd) != (op == BinaryOp::Ptradd) {
        return None;
    }
    let inner = offset(inner_op, int_bits(func, k)?)?;
    if !uses.single(func, a) {
        return None;
    }
    let ty = func.value_type(b);
    let m = mask(ty);
    let total = inner.wrapping_add(outer) & m;
    if total == 0 {
        return Some(Fold::Value(x));
    }
    // Integer offsets keep a positive literal, as frontends write them.
    let (op, total) = match op {
        BinaryOp::Ptradd => (op, total),
        _ if total & (m ^ (m >> 1)) != 0 => (BinaryOp::Isub, total.wrapping_neg() & m),
        _ => (BinaryOp::Iadd, total),
    };
    let total = literal(func, inst, ty, total)?;
    Some(Fold::Data(InstData::Binary {
        op,
        args: [x, total],
    }))
}

// Extensions preserve zero/nonzero only when they strictly widen integers.
// Resolve both the producer and its operand: aliases need not be in layout order.
fn widening_source(func: &Function, value: Value) -> Option<Value> {
    let value = func.resolve(value);
    let ValueDef::Result(inst, 0) = func.value_def(value) else {
        return None;
    };
    let InstData::Convert {
        op: ConvertOp::Uext | ConvertOp::Sext,
        ty,
        arg,
    } = *func.inst_data(inst)
    else {
        return None;
    };
    let arg = func.resolve(arg);
    let from = func.value_type(arg);
    (from.is_int() && ty.is_int() && func.value_type(value) == ty && from.bytes() < ty.bytes())
        .then_some(arg)
}

/// A bit field read out of `source`: `(source << up) >> down` for constant
/// shifts, or `(source >> down) & ones`.
struct FieldRead {
    source: Value,
    /// The source bits that reach the result.
    mask: u128,
    /// How far the result is below the field, for an unsigned field that does
    /// more than shift.
    down: Option<u32>,
}

fn field_read(func: &Function, value: Value) -> Option<FieldRead> {
    let (op, [a, b]) = binary(func, value)?;
    let ty = func.value_type(value);
    if !matches!(ty, Type::I8 | Type::I16 | Type::I32 | Type::I64) {
        return None;
    }
    let width = 8 * ty.bytes().unwrap();
    let field = match op {
        BinaryOp::Ushr | BinaryOp::Sshr => {
            let down = count(func, b, width)?;
            let (source, up) = match binary(func, a) {
                Some((BinaryOp::Shl, [source, up])) => (source, count(func, up, width)?),
                _ => (a, 0),
            };
            let moved = op == BinaryOp::Ushr && 0 < up && up <= down;
            FieldRead {
                source,
                mask: (mask(ty) << down & mask(ty)) >> up,
                down: moved.then(|| down - up),
            }
        }
        BinaryOp::And => {
            let ones = int_bits(func, b)?;
            let (BinaryOp::Ushr, [source, down]) = binary(func, a)? else {
                return None;
            };
            let down = count(func, down, width)?;
            FieldRead {
                source,
                mask: ones << down & mask(ty),
                down: Some(down),
            }
        }
        _ => return None,
    };
    // A wider mask would need its own constant, which the shifts do not.
    let imm = field.mask as i64;
    (ty != Type::I64 || imm == i64::from(imm as i32)).then_some(field)
}

/// `source & mask` before `inst`.
fn masked(func: &mut Function, inst: Inst, source: Value, mask: u128) -> Option<Value> {
    let ty = func.value_type(source);
    let mask = literal(func, inst, ty, mask)?;
    let and = func.insert_inst(
        InsertPoint::Before(inst),
        InstData::Binary {
            op: BinaryOp::And,
            args: [source, mask],
        },
    );
    func.set_inst_loc(and, func.inst_loc(inst));
    Some(func.first_result(and))
}

/// A narrow `(x << up) >> down` as `(x >> (down - up)) & ones`.
fn narrow_field(func: &mut Function, inst: Inst) -> Option<Fold> {
    let FieldRead {
        source,
        mask: bits,
        down: Some(down),
    } = field_read(func, func.first_result(inst))?
    else {
        return None;
    };
    let ty = func.value_type(source);
    let ones = literal(func, inst, ty, bits >> down)?;
    if down == 0 {
        return Some(Fold::Data(InstData::Binary {
            op: BinaryOp::And,
            args: [source, ones],
        }));
    }
    let amount = literal(func, inst, ty, u128::from(down))?;
    let shift = func.insert_inst(
        InsertPoint::Before(inst),
        InstData::Binary {
            op: BinaryOp::Ushr,
            args: [source, amount],
        },
    );
    func.set_inst_loc(shift, func.inst_loc(inst));
    Some(Fold::Data(InstData::Binary {
        op: BinaryOp::And,
        args: [func.first_result(shift), ones],
    }))
}

/// `uext (x op literal)` as `(uext x) op literal` for a narrow mask or right
/// shift. Loads extend for free, and neither operation then needs its result
/// extended again.
fn extend_first(func: &mut Function, inst: Inst, ty: Type, arg: Value) -> Option<Fold> {
    let (op @ (BinaryOp::And | BinaryOp::Ushr), [x, literal_arg]) = binary(func, arg)? else {
        return None;
    };
    let from = func.value_type(arg);
    if !matches!(from, Type::I8 | Type::I16) || !matches!(ty, Type::I32 | Type::I64) {
        return None;
    }
    let bits = match op {
        BinaryOp::And => int_bits(func, literal_arg)?,
        _ => u128::from(count(func, literal_arg, 8 * from.bytes().unwrap())?),
    };
    let bits = literal(func, inst, ty, bits)?;
    let wide = func.insert_inst(
        InsertPoint::Before(inst),
        InstData::Convert {
            op: ConvertOp::Uext,
            ty,
            arg: x,
        },
    );
    func.set_inst_loc(wide, func.inst_loc(inst));
    Some(Fold::Data(InstData::Binary {
        op,
        args: [func.first_result(wide), bits],
    }))
}

/// A comparison that reads a bit field, or only the sign of a narrow value,
/// as a comparison of the bits in place. The caller has checked that nothing
/// else uses `a`.
fn compare_field(
    func: &mut Function,
    inst: Inst,
    cond: IntCC,
    a: Value,
    k: u128,
) -> Option<InstData> {
    let (source, keep, cond, k) = match cond {
        IntCC::Eq | IntCC::Ne => {
            let field = field_read(func, a)?;
            // A lone shift already compares with `k` as well as a mask does.
            let placed = if k == 0 { 0 } else { k << field.down? };
            // The known-bit rules decide a constant that cannot match.
            if placed & !field.mask != 0 {
                return None;
            }
            (field.source, field.mask, cond, placed)
        }
        IntCC::Slt | IntCC::Sge if k == 0 => {
            let mut value = a;
            loop {
                if let Some((BinaryOp::Sshr, [x, n])) = binary(func, value)
                    && int_bits(func, n).is_some()
                {
                    value = x;
                } else if let Some(x) = converted_arg(func, value, ConvertOp::Sext) {
                    value = x;
                } else {
                    break;
                }
            }
            let ty = func.value_type(value);
            let width = 8 * ty.bytes().filter(|&n| n <= 8)?;
            let (source, up) = match binary(func, value) {
                Some((BinaryOp::Shl, [x, n])) => (x, count(func, n, width)?),
                _ => (value, 0),
            };
            let bit = width - 1 - up;
            // The sign of a whole value is already one test.
            if bit >= 31 || value == a {
                return None;
            }
            let cond = if cond == IntCC::Slt {
                IntCC::Ne
            } else {
                IntCC::Eq
            };
            (source, 1 << bit, cond, 0)
        }
        _ => return None,
    };
    let bits = masked(func, inst, source, keep)?;
    let ty = func.value_type(source);
    let k = literal(func, inst, ty, k)?;
    Some(InstData::Icmp {
        cond,
        args: [bits, k],
    })
}

/// Another value that is nonzero exactly when `value` is, or is zero exactly
/// then if the flag is set.
fn truth_source(
    func: &mut Function,
    uses: Uses,
    inst: Inst,
    value: Value,
) -> Option<(Value, bool)> {
    if let Some(found) = conditions::direct(func, inst, value) {
        return Some(found);
    }
    if uses.single(func, func.resolve(value))
        && let Some(field) = field_read(func, value)
    {
        return Some((masked(func, inst, field.source, field.mask)?, false));
    }
    // A choice between zero and another constant only passes its condition on.
    if let ValueDef::Result(select, 0) = func.value_def(func.resolve(value))
        && let InstData::Select { args } = *func.inst_data(select)
        && let (Some(a), Some(b)) = (int_bits(func, args[1]), int_bits(func, args[2]))
        && (a == 0) != (b == 0)
    {
        return Some((func.resolve(args[0]), a == 0));
    }
    let (BinaryOp::Xor, [x, y]) = binary(func, value)? else {
        return None;
    };
    let k = int_bits(func, y).filter(|&k| k != 0)?;
    if k == 1 && possible_bits(func, x) == 1 {
        return Some((x, true));
    }
    if !matches!(
        func.value_type(x),
        Type::I8 | Type::I16 | Type::I32 | Type::I64
    ) {
        return None;
    }
    let test = func.insert_inst(
        InsertPoint::Before(inst),
        InstData::Icmp {
            cond: IntCC::Ne,
            args: [x, y],
        },
    );
    func.set_inst_loc(test, func.inst_loc(inst));
    Some((func.first_result(test), false))
}

fn simplify_branch(func: &mut Function, uses: Uses, inst: Inst) -> Option<InstData> {
    let &InstData::Brif { cond, .. } = func.inst_data(inst) else {
        return None;
    };
    if let Some((source, opposite)) = truth_source(func, uses, inst, cond) {
        let mut data = func.inst_data(inst).clone();
        if let InstData::Brif { cond, dests } = &mut data {
            *cond = source;
            if opposite {
                dests.swap(0, 1);
            }
        }
        return Some(data);
    }
    let mut source = widening_source(func, cond)?;
    while let Some(narrower) = widening_source(func, source) {
        source = narrower;
    }
    let mut data = func.inst_data(inst).clone();
    if let InstData::Brif { cond, .. } = &mut data {
        *cond = source;
    }
    crate::canonicalize::normalize(func, &mut data);
    Some(data)
}

fn select(
    func: &mut Function,
    inst: Inst,
    [cond, a, b]: [Value; 3],
    ty: Type,
    uses: Uses,
) -> Option<Fold> {
    if a == b {
        return Some(Fold::Value(a));
    }
    if let Some(c) = int_bits(func, cond) {
        return Some(Fold::Value(if c == 0 { b } else { a }));
    }
    if !matches!(uses, Uses::Users(_)) {
        return None;
    }
    // The outer arm determines the inner choice when the tests are the
    // same or exact opposites. Keep the inner select for its other users.
    for (index, value) in [(1, a), (2, b)] {
        if let ValueDef::Result(inner, 0) = func.value_def(value)
            && let InstData::Select { args } = *func.inst_data(inner)
        {
            let test = func.resolve(args[0]);
            let choice = if test == cond {
                index
            } else if let ValueDef::Result(x, 0) = func.value_def(cond)
                && let ValueDef::Result(y, 0) = func.value_def(test)
                && opposite(func, func.inst_data(x)).as_ref() == Some(func.inst_data(y))
            {
                3 - index
            } else {
                continue;
            };
            let mut outer = [cond, a, b];
            outer[index] = func.resolve(args[choice]);
            return Some(Fold::Data(InstData::Select { args: outer }));
        }
    }
    if let Some((source, opposite)) = truth_source(func, uses, inst, cond) {
        let args = if opposite {
            [source, b, a]
        } else {
            [source, a, b]
        };
        return Some(Fold::Data(InstData::Select { args }));
    }
    // The selection already tests nonzero; an equality with zero only
    // decides the arm order. i128 conditions stay compared.
    if let ValueDef::Result(test, 0) = func.value_def(cond)
        && let InstData::Icmp {
            cond: cc @ (IntCC::Eq | IntCC::Ne),
            args: [x, zero],
        } = *func.inst_data(test)
        && int_bits(func, zero) == Some(0)
        && func.value_type(x).bytes().is_some_and(|n| n <= 8)
        && func.value_type(x).is_int()
    {
        let x = func.resolve(x);
        let args = if cc == IntCC::Ne {
            [x, a, b]
        } else {
            [x, b, a]
        };
        return Some(Fold::Data(InstData::Select { args }));
    }
    // Selecting the tested bit in its original position just masks the input.
    if let Some(bit) = int_bits(func, a)
        && bit.is_power_of_two()
        && int_bits(func, b) == Some(0)
        && let Some((BinaryOp::And, [shifted, one])) = binary(func, cond)
        && int_bits(func, one) == Some(1)
        && let Some((BinaryOp::Ushr, [source, shift])) = binary(func, shifted)
        && func.value_type(source) == ty
        && count(func, shift, 8 * ty.bytes()?) == Some(bit.trailing_zeros())
    {
        return Some(Fold::Data(InstData::Binary {
            op: BinaryOp::And,
            args: [source, a],
        }));
    }
    if let Some(arm) = covering_arm(func, [cond, a, b]) {
        return Some(Fold::Value(arm));
    }
    if let Some(data) = boolean_select(func, inst, [cond, a, b], ty) {
        return Some(Fold::Data(data));
    }
    // A 0/1 condition selecting 1 or 0 is the condition at the result width.
    let from = func.value_type(cond);
    if ty.is_int()
        && (int_bits(func, a), int_bits(func, b)) == (Some(1), Some(0))
        && possible_bits(func, cond) & !1 == 0
    {
        return Some(match ty.bytes().cmp(&from.bytes()) {
            std::cmp::Ordering::Equal => Fold::Value(cond),
            std::cmp::Ordering::Greater => Fold::Data(InstData::Convert {
                op: ConvertOp::Uext,
                ty,
                arg: cond,
            }),
            std::cmp::Ordering::Less => Fold::Data(InstData::Convert {
                op: ConvertOp::Trunc,
                ty,
                arg: cond,
            }),
        });
    }
    None
}

/// The arm that a choice on `cond` always equals: `x + k` in
/// `x != 0 ? x + k : k`, because it is `k` when `x` is zero, and `x` in
/// `x == y ? y : x`.
pub(crate) fn covering_arm(func: &Function, [cond, a, b]: [Value; 3]) -> Option<Value> {
    let (mut x, mut a, mut b) = (cond, a, b);
    if let ValueDef::Result(test, 0) = func.value_def(func.resolve(cond))
        && let InstData::Icmp {
            cond: cc @ (IntCC::Eq | IntCC::Ne),
            args,
        } = *func.inst_data(test)
    {
        if int_bits(func, args[1]) != Some(0) {
            let [p, q] = args.map(|v| func.resolve(v));
            let (a, b) = (func.resolve(a), func.resolve(b));
            // Equal pointers may still point into different objects.
            return (func.value_type(p).is_int() && [[p, q], [q, p]].contains(&[a, b]))
                .then_some(if cc == IntCC::Eq { b } else { a });
        }
        x = args[0];
        if cc == IntCC::Eq {
            (a, b) = (b, a);
        }
    }
    let (x, a, b) = (func.resolve(x), func.resolve(a), func.resolve(b));
    let (op, [p, q]) = binary(func, a)?;
    // What `a` is when `x` is zero.
    let rest = match op {
        BinaryOp::Iadd | BinaryOp::Or | BinaryOp::Xor if p == x && q != x => q,
        BinaryOp::Iadd
        | BinaryOp::Or
        | BinaryOp::Xor
        | BinaryOp::Isub
        | BinaryOp::Ptradd
        | BinaryOp::Shl
        | BinaryOp::Ushr
        | BinaryOp::Sshr
        | BinaryOp::Rotl
        | BinaryOp::Rotr
            if q == x && p != x =>
        {
            p
        }
        _ => return None,
    };
    let same = rest == b
        || func.value_type(rest) == func.value_type(b)
            && int_bits(func, rest).is_some_and(|k| int_bits(func, b) == Some(k));
    same.then_some(a)
}

/// A choice between a 0/1 value and a constant 0 or 1 is AND or OR.
fn boolean_select(func: &mut Function, inst: Inst, args: [Value; 3], ty: Type) -> Option<InstData> {
    if ty != Type::I8 {
        return None;
    }
    let choice = FlagChoice::find(func, args)?;
    let (op, other) = choice.join?;
    let cond = choice.condition(func, inst, args[0]);
    let mut data = InstData::Binary {
        op,
        args: [cond, other],
    };
    crate::canonicalize::normalize(func, &mut data);
    Some(data)
}

/// The `i8` value that is 0 or 1 and of which `value` is a zero extension, or
/// `value` itself.
fn flag(func: &Function, value: Value) -> Option<Value> {
    let mut source = func.resolve(value);
    if func.value_type(source) != Type::I8
        && let ValueDef::Result(inst, 0) = func.value_def(source)
        && let InstData::Convert {
            op: ConvertOp::Uext,
            arg,
            ..
        } = *func.inst_data(inst)
    {
        source = func.resolve(arg);
    }
    (func.value_type(source) == Type::I8 && possible_bits(func, source) == 1).then_some(source)
}

/// A choice on a 0/1 condition between two values that are 0 or 1 and of which
/// at least one is constant.
pub(crate) struct FlagChoice {
    /// The opposite of the condition decides. It is a comparison then.
    opposed: bool,
    /// How the condition joins the value that is not constant.
    join: Option<(BinaryOp, Value)>,
}

impl FlagChoice {
    pub(crate) fn find(func: &Function, [cond, a, b]: [Value; 3]) -> Option<Self> {
        if func.value_type(cond) != Type::I8 {
            return None;
        }
        // Which arm is constant decides whether the condition or its opposite
        // joins.
        let (opposed, join) = match (int_bits(func, a), int_bits(func, b)) {
            (Some(1), Some(0)) => (false, None),
            (Some(0), Some(1)) => (true, None),
            (Some(1), None) => (false, Some((BinaryOp::Or, flag(func, b)?))),
            (None, Some(0)) => (false, Some((BinaryOp::And, flag(func, a)?))),
            (Some(0), None) => (true, Some((BinaryOp::And, flag(func, b)?))),
            (None, Some(1)) => (true, Some((BinaryOp::Or, flag(func, a)?))),
            _ => return None,
        };
        if possible_bits(func, cond) != 1 {
            return None;
        }
        if opposed {
            let ValueDef::Result(test, 0) = func.value_def(func.resolve(cond)) else {
                return None;
            };
            opposite(func, func.inst_data(test))?;
        }
        Some(Self { opposed, join })
    }

    /// The condition, or its opposite computed before `at`.
    fn condition(&self, func: &mut Function, at: Inst, cond: Value) -> Value {
        let cond = func.resolve(cond);
        if !self.opposed {
            return cond;
        }
        let ValueDef::Result(test, 0) = func.value_def(cond) else {
            unreachable!("the opposite of a comparison")
        };
        let data = opposite(func, func.inst_data(test)).expect("the opposite of a comparison");
        let test = func.insert_inst(InsertPoint::Before(at), data);
        func.set_inst_loc(test, func.inst_loc(at));
        func.first_result(test)
    }

    /// Compute the chosen value of type `ty` before `at`, without a `select`.
    pub(crate) fn emit(self, func: &mut Function, at: Inst, cond: Value, ty: Type) -> Value {
        let mut chosen = self.condition(func, at, cond);
        if let Some((op, other)) = self.join {
            chosen = func.ins(InsertPoint::Before(at)).binary(op, chosen, other);
        }
        if ty == Type::I8 {
            chosen
        } else {
            func.ins(InsertPoint::Before(at)).uext(ty, chosen)
        }
    }
}

/// Narrow the high half of a single-use unsigned product, optionally
/// rounded by adding a word before shifting. Only the carry of the low
/// addition contributes to the high word.
fn high_product(func: &mut Function, inst: Inst, value: Value, uses: Uses) -> Option<Value> {
    if func.value_type(value) != Type::I128 || !uses.single(func, value) {
        return None;
    }
    let (BinaryOp::Ushr, [input, shift]) = binary(func, value)? else {
        return None;
    };
    let shift = count(func, shift, 128)?.checked_sub(64)?;
    if !uses.single(func, input) {
        return None;
    }
    let (product, addend) = match binary(func, input)? {
        (BinaryOp::Iadd, [a, b]) if matches!(binary(func, b), Some((BinaryOp::Imul, _))) => {
            (b, Some(a))
        }
        (BinaryOp::Iadd, [a, b]) => (a, Some(b)),
        (BinaryOp::Imul, _) => (input, None),
        _ => return None,
    };
    let (BinaryOp::Imul, factors) = binary(func, product)? else {
        return None;
    };
    if addend.is_some() && !uses.single(func, product) {
        return None;
    }
    // Check every operand before inserting any instructions.
    enum Word {
        Reg(Value),
        Imm(i64),
    }
    let word = |v: Value| {
        let data = func.inst_data(crate::ir_match::def(func, v)?);
        match *data {
            InstData::Convert {
                op: ConvertOp::Uext,
                arg,
                ..
            } if func.value_type(func.resolve(arg)) == Type::I64 => {
                Some(Word::Reg(func.resolve(arg)))
            }
            InstData::Iconst { imm, .. } if imm >= 0 => Some(Word::Imm(imm)),
            _ => None,
        }
    };
    let [Some(a), Some(b)] = factors.map(word) else {
        return None;
    };
    let addend = match addend {
        Some(v) => Some(word(v)?),
        None => None,
    };
    let at = InsertPoint::Before(inst);
    let loc = func.inst_loc(inst);
    let emit = |func: &mut Function, operand| match operand {
        Word::Reg(v) => v,
        Word::Imm(n) => func.ins(at).loc(loc).iconst(Type::I64, n),
    };
    let a = emit(func, a);
    let b = emit(func, b);
    let mut high = func.ins(at).loc(loc).umulhi(a, b);
    if let Some(addend) = addend {
        let c = emit(func, addend);
        let low = func.ins(at).loc(loc).imul(a, b);
        let (_, carry) = func
            .ins(at)
            .loc(loc)
            .overflow(keel_ir::OverflowOp::Uadd, low, c);
        let carry = func.ins(at).loc(loc).uext(Type::I64, carry);
        high = func.ins(at).loc(loc).iadd(high, carry);
    }
    if shift != 0 {
        let amount = func.ins(at).loc(loc).iconst(Type::I64, i64::from(shift));
        high = func.ins(at).loc(loc).ushr(high, amount);
    }
    let ty = func.value_type(func.first_result(inst));
    Some(if ty == Type::I64 {
        high
    } else {
        func.ins(at).loc(loc).trunc(ty, high)
    })
}

/// Whether `simplify` has rules for the opcode of `data`, or `simplify_branch`
/// for a terminator's.
fn has_rules(data: &InstData) -> bool {
    matches!(
        data,
        InstData::Binary { .. }
            | InstData::Unary { .. }
            | InstData::Convert { .. }
            | InstData::Icmp { .. }
            | InstData::Fcmp { .. }
            | InstData::Fma { .. }
            | InstData::Select { .. }
            | InstData::Overflow { .. }
            | InstData::Brif { .. }
            | InstData::VectorSplat { .. }
            | InstData::VectorExtract { .. }
            | InstData::VectorInsert { .. }
            | InstData::VectorShuffle { .. }
            | InstData::VectorSelect { .. }
            | InstData::VectorBinary { .. }
    )
}

/// `canonical` promises that `inst` is in canonical form, which spares the
/// normalization check.
fn simplify(func: &mut Function, inst: Inst, uses: Uses, canonical: bool) -> Option<(Rule, Fold)> {
    // Other opcodes have no rules here; at most canonicalization changes them.
    // The opcode decides that before results are read.
    let data = func.inst_data(inst);
    debug_assert!(!canonical || !crate::canonicalize::needs_normalize(func, data));
    let normalize = !canonical && crate::canonicalize::needs_normalize(func, data);
    if !normalize && !has_rules(data) {
        return None;
    }
    let result = *func.inst_results(inst).first()?;
    // A stale layout instruction can remain after its result was aliased.
    // Never let a later fold overwrite that existing replacement.
    if func.inst_results(inst).len() == 1
        && !matches!(func.value_def(result), ValueDef::Result(owner, 0) if owner == inst)
    {
        return None;
    }
    let mut data = func.inst_data(inst).clone();
    let canonicalized = normalize && {
        crate::canonicalize::normalize(func, &mut data);
        data != *func.inst_data(inst)
    };

    if let Some(fold) = vector::simplify(func, &data, uses) {
        return Some((Rule::Vector, fold));
    }
    if let Some(constants) = const_fold::fold_overflow(&data, |v| constant(func, v)) {
        return Some((Rule::OverflowConstants, Fold::Multi(constants)));
    }
    let ty = func.value_type(result);
    // Recursive known-bit rules, reassociation and division expansion are
    // measured costs (see `Uses`); Fast keeps only the local rules.
    let full = matches!(uses, Uses::Users(_));
    if let InstData::Select { args } = data
        && let Some(fold) = select(func, inst, args, ty, uses)
    {
        return Some((Rule::Select, fold));
    }
    if !matches!(data, InstData::Iconst { .. } | InstData::Fconst { .. })
        && func.inst_results(inst).len() == 1
        && let Some(folded) = const_fold::fold(&data, |v| constant(func, v))
    {
        return Some((Rule::ConstantFold, Fold::Data(folded)));
    }
    if let InstData::Icmp {
        cond: cond @ (IntCC::Eq | IntCC::Ne),
        args: [a, b],
    } = data
        && full
        && let Some((op @ (BinaryOp::Urem | BinaryOp::Srem), [dividend, divisor])) = binary(func, a)
        && let Some(divisor) = int_bits(func, divisor)
        && uses.only_tests_zero(func, a)
        && int_bits(func, b) == Some(0)
        && let Some(data) = constant_division::divisible(func, inst, op, cond, dividend, divisor)
    {
        // Nothing reads the remainder any more, but dead code elimination
        // keeps divisions, which can trap.
        if let ValueDef::Result(remainder, 0) = func.value_def(a) {
            *func.inst_data_mut(remainder) = InstData::iconst(func.value_type(a), 0);
        }
        return Some((Rule::ConstantDivision, Fold::Data(data)));
    }
    if full
        && matches!(data, InstData::Icmp { .. })
        && let Some(data) = conditions::compare(func, inst)
    {
        return Some((Rule::CompareOfCompare, Fold::Data(data)));
    }
    if let InstData::Icmp { cond, args: [a, b] } = data
        && uses.single(func, a)
        && let Some(k) = int_bits(func, b)
        && let Some(data) = compare_field(func, inst, cond, a, k)
    {
        return Some((Rule::CompareField, Fold::Data(data)));
    }
    if let InstData::Icmp { cond, args: [a, b] } = data
        && full
        && a != b
        && let Some(fold) = compare(func, inst, cond, a, b)
    {
        return Some((Rule::CompareRange, fold));
    }
    match data {
        InstData::Binary { op, args: [a, b] } if !op.is_float() => {
            let (x, y) = (int_bits(func, a), int_bits(func, b));
            let identity = match op {
                BinaryOp::Iadd | BinaryOp::Or | BinaryOp::Xor if y == Some(0) => {
                    Some((Rule::IdentityZero, Fold::Value(a)))
                }
                BinaryOp::Iadd | BinaryOp::Or | BinaryOp::Xor if x == Some(0) => {
                    Some((Rule::IdentityZero, Fold::Value(b)))
                }
                BinaryOp::Isub if y == Some(0) => Some((Rule::IdentityZero, Fold::Value(a))),
                BinaryOp::Isub | BinaryOp::Xor if a == b => Some((Rule::SelfCancel, zero(ty))),
                BinaryOp::And | BinaryOp::Or if a == b => Some((Rule::Idempotent, Fold::Value(a))),
                BinaryOp::Imul if y == Some(1) => Some((Rule::MultiplyOne, Fold::Value(a))),
                BinaryOp::Imul if x == Some(1) => Some((Rule::MultiplyOne, Fold::Value(b))),
                BinaryOp::Imul | BinaryOp::And if x == Some(0) || y == Some(0) => {
                    Some((Rule::AnnihilateZero, zero(ty)))
                }
                BinaryOp::And if x == Some(mask(ty)) => Some((Rule::AllOnes, Fold::Value(b))),
                BinaryOp::And if y == Some(mask(ty)) => Some((Rule::AllOnes, Fold::Value(a))),
                BinaryOp::Or if x == Some(mask(ty)) || y == Some(mask(ty)) => {
                    Some((Rule::AllOnes, Fold::Data(InstData::iconst(ty, -1))))
                }
                BinaryOp::Udiv | BinaryOp::Sdiv if y == Some(1) => {
                    Some((Rule::DivideOne, Fold::Value(a)))
                }
                BinaryOp::Urem | BinaryOp::Srem if y == Some(1) => {
                    Some((Rule::RemainderUnit, zero(ty)))
                }
                // Unlike signed division, MIN % -1 is defined and equals zero.
                BinaryOp::Srem if y == Some(mask(ty)) => Some((Rule::RemainderUnit, zero(ty))),
                BinaryOp::Shl
                | BinaryOp::Ushr
                | BinaryOp::Sshr
                | BinaryOp::Rotl
                | BinaryOp::Rotr
                    if y.is_some_and(|n| n % (8 * ty.bytes().unwrap()) as u128 == 0) =>
                {
                    Some((Rule::ShiftByWidth, Fold::Value(a)))
                }
                BinaryOp::Ptradd if y == Some(0) => Some((Rule::IdentityZero, Fold::Value(a))),
                _ => None,
            };
            if identity.is_some() {
                return identity;
            }
            if full && matches!(ty, Type::I32 | Type::I64) {
                if op == BinaryOp::Isub
                    && y == Some(1)
                    && let ValueDef::Result(def, 0) = func.value_def(func.resolve(a))
                    && let InstData::Unary {
                        op: UnaryOp::Ineg,
                        arg,
                    } = *func.inst_data(def)
                {
                    return Some((
                        Rule::ComplementIndex,
                        Fold::Data(InstData::Unary {
                            op: UnaryOp::Bnot,
                            arg,
                        }),
                    ));
                }
                if op == BinaryOp::And && ty == Type::I64 {
                    let word = |v| {
                        let ValueDef::Result(def, 0) = func.value_def(func.resolve(v)) else {
                            return None;
                        };
                        match *func.inst_data(def) {
                            InstData::Convert {
                                op: ConvertOp::Uext,
                                arg,
                                ..
                            } if func.value_type(arg) == Type::I32 => Some(arg),
                            _ => None,
                        }
                    };
                    if let (Some(lhs), Some(rhs)) = (word(a), word(b))
                        && uses.single(func, a)
                        && uses.single(func, b)
                    {
                        let narrowed = func.insert_inst(
                            InsertPoint::Before(inst),
                            InstData::Binary {
                                op: BinaryOp::And,
                                args: [lhs, rhs],
                            },
                        );
                        func.set_inst_loc(narrowed, func.inst_loc(inst));
                        return Some((
                            Rule::NarrowAnd,
                            Fold::Data(InstData::Convert {
                                op: ConvertOp::Uext,
                                ty,
                                arg: func.first_result(narrowed),
                            }),
                        ));
                    }
                }
            }
            // A widening zero extension has no possible bits above its source
            // width. The literal's upper bits do not matter to this identity.
            if op == BinaryOp::And && ty.is_int() {
                for (extended, literal) in [(a, b), (b, a)] {
                    if let Some(source) = widening_source(func, extended)
                        && let ValueDef::Result(def, 0) = func.value_def(func.resolve(extended))
                        && matches!(
                            func.inst_data(def),
                            InstData::Convert {
                                op: ConvertOp::Uext,
                                ..
                            }
                        )
                        && func.value_type(extended) == ty
                        && func.value_type(literal) == ty
                        && int_bits(func, literal).is_some_and(|m| {
                            let source_mask = mask(func.value_type(source));
                            m & source_mask == source_mask
                        })
                    {
                        return Some((Rule::MaskOfZeroExtend, Fold::Value(extended)));
                    }
                }
            }
            if let Some(fold) = boolean(func, op, a, b, ty) {
                return Some((Rule::Boolean, fold));
            }
            // Flipping a comparison's 0 or 1 is the opposite comparison.
            if op == BinaryOp::Xor
                && y == Some(1)
                && let ValueDef::Result(inner, 0) = func.value_def(a)
                && let Some(data) = opposite(func, func.inst_data(inner))
            {
                return Some((Rule::CompareOfCompare, Fold::Data(data)));
            }
            // Narrow shifts need the value extended first, so a narrow field
            // is one shift and a mask.
            if op == BinaryOp::Ushr
                && matches!(ty, Type::I8 | Type::I16)
                && uses.single(func, a)
                && let Some(fold) = narrow_field(func, inst)
            {
                return Some((Rule::NarrowField, fold));
            }
            if full && let Some(fold) = bits_and_shifts(func, inst, op, a, b, ty) {
                return Some((Rule::KnownBits, fold));
            }
            if full && let Some(fold) = algebra(func, inst, op, a, b, ty, uses) {
                return Some((Rule::Algebra, fold));
            }
            let power = match op {
                BinaryOp::Imul => y.or(x),
                BinaryOp::Udiv | BinaryOp::Urem => y,
                _ => None,
            };
            if let Some(power) = power.filter(|n| n.is_power_of_two()) {
                let shift = power.trailing_zeros();
                let operand = if op == BinaryOp::Imul && y.is_none() {
                    b
                } else {
                    a
                };
                let new_op = match op {
                    BinaryOp::Imul => BinaryOp::Shl,
                    BinaryOp::Udiv => BinaryOp::Ushr,
                    BinaryOp::Urem => {
                        // Remainder by a power of two is a mask; use a
                        // same-width constant and retain the result handle.
                        let c = literal(func, inst, ty, power - 1)?;
                        return Some((
                            Rule::PowerOfTwo,
                            Fold::Data(InstData::Binary {
                                op: BinaryOp::And,
                                args: [a, c],
                            }),
                        ));
                    }
                    _ => return None,
                };
                let c = func.insert_inst(
                    InsertPoint::Before(inst),
                    InstData::iconst(Type::I64, shift as i64),
                );
                func.set_inst_loc(c, func.inst_loc(inst));
                return Some((
                    Rule::PowerOfTwo,
                    Fold::Data(InstData::Binary {
                        op: new_op,
                        args: [operand, func.first_result(c)],
                    }),
                ));
            }
            if matches!(op, BinaryOp::Udiv | BinaryOp::Urem)
                && full
                && let Some(divisor) = y
                && !(op == BinaryOp::Urem && uses.only_tests_zero(func, func.first_result(inst)))
                && let Some(data) = constant_division::reduce(func, inst, op, a, b, ty, divisor)
            {
                return Some((Rule::ConstantDivision, Fold::Data(data)));
            }
        }
        InstData::Unary {
            op: UnaryOp::Ineg | UnaryOp::Bnot,
            arg,
        } => {
            let ValueDef::Result(inner, _) = func.value_def(arg) else {
                return None;
            };
            if let InstData::Unary {
                op: inner_op,
                arg: original,
            } = *func.inst_data(inner)
                && let InstData::Unary { op, .. } = data
                && inner_op == op
            {
                return Some((Rule::Involution, Fold::Value(original)));
            }
        }
        InstData::Convert { op, ty, arg } => {
            let from = func.value_type(arg);
            if op == ConvertOp::Sext
                && from.is_int()
                && ty.is_int()
                && from.bytes() < ty.bytes()
                && let Some((BinaryOp::And, args)) = binary(func, arg)
            {
                // Test the sign bit at the AND's width, before widening. No
                // literal is constructed (including for an i128 destination).
                let sign = 1u128 << (8 * from.bytes().unwrap() - 1);
                if args.into_iter().any(|literal| {
                    func.value_type(literal) == from
                        && int_bits(func, literal).is_some_and(|m| m & sign == 0)
                }) {
                    return Some((
                        Rule::NonnegativeSignExtend,
                        Fold::Data(InstData::Convert {
                            op: ConvertOp::Uext,
                            ty,
                            arg,
                        }),
                    ));
                }
            }
            if matches!(op, ConvertOp::Sext | ConvertOp::Uext | ConvertOp::Trunc)
                && ty == func.value_type(arg)
            {
                return Some((Rule::SameWidthConvert, Fold::Value(arg)));
            }
            if op == ConvertOp::Uext
                && uses.single(func, arg)
                && let Some(fold) = extend_first(func, inst, ty, arg)
            {
                return Some((Rule::ExtendFirst, fold));
            }
            // Truncation ignores an operation that cannot change its low bits.
            if op == ConvertOp::Trunc
                && full
                && let Some((inner, [x, y])) = binary(func, arg)
                && let Some(c) = int_bits(func, y)
                && match inner {
                    BinaryOp::And => c & mask(ty) == mask(ty),
                    BinaryOp::Or | BinaryOp::Xor => c & mask(ty) == 0,
                    _ => false,
                }
            {
                return Some((
                    Rule::TruncateBitwise,
                    Fold::Data(InstData::Convert { op, ty, arg: x }),
                ));
            }
            if op == ConvertOp::Trunc
                && matches!(ty, Type::I8 | Type::I16 | Type::I32 | Type::I64)
                && full
                && let Some(data) = high_product(func, inst, arg, uses)
            {
                return Some((Rule::HighMultiply, Fold::Value(data)));
            }
            if op == ConvertOp::PtrToInt
                && let Some((BinaryOp::Ptradd, [base, offset])) = binary(func, arg)
                && let ValueDef::Result(base_inst, _) = func.value_def(base)
                && let InstData::Convert {
                    op: ConvertOp::IntToPtr,
                    arg: number,
                    ..
                } = *func.inst_data(base_inst)
                && let (Some(number), Some(offset)) =
                    (int_bits(func, number), int_bits(func, offset))
            {
                return Some((
                    Rule::ConstantAddress,
                    Fold::Data(InstData::iconst(
                        Type::I64,
                        number.wrapping_add(offset) as u64 as i64,
                    )),
                ));
            }
            let ValueDef::Result(inner, _) = func.value_def(arg) else {
                return None;
            };
            // Native IR uses 64-bit addresses. The Wasm32 optimizer has a
            // separate pass allowlist and does not run native instcombine.
            // Selecting p when its address is nonzero and null otherwise
            // preserves the address. Keep any pointer users of the select.
            if op == ConvertOp::PtrToInt
                && let InstData::Select {
                    args: [address, ptr, fallback],
                } = *func.inst_data(inner)
                && converted_arg(func, address, ConvertOp::PtrToInt) == Some(func.resolve(ptr))
                && let Some(bits) = converted_arg(func, fallback, ConvertOp::IntToPtr)
                && int_bits(func, bits) == Some(0)
            {
                return Some((Rule::PointerRoundTrip, Fold::Value(address)));
            }
            if let InstData::Convert {
                op: inner_op,
                arg: original,
                ..
            } = *func.inst_data(inner)
                && matches!(
                    (op, inner_op),
                    (ConvertOp::PtrToInt, ConvertOp::IntToPtr)
                        | (ConvertOp::IntToPtr, ConvertOp::PtrToInt)
                )
            {
                return Some((Rule::PointerRoundTrip, Fold::Value(original)));
            }
            if let InstData::Convert {
                op: inner_op,
                arg: original,
                ..
            } = *func.inst_data(inner)
                && matches!(op, ConvertOp::Trunc | ConvertOp::Uext | ConvertOp::Sext)
                && matches!(
                    inner_op,
                    ConvertOp::Trunc | ConvertOp::Uext | ConvertOp::Sext
                )
            {
                let original = func.resolve(original);
                let from = func.value_type(original);
                // A truncation followed by extension is lossless when all
                // possible source bits fit below the retained sign bit (or
                // below the full retained width for zero extension).
                if full
                    && inner_op == ConvertOp::Trunc
                    && matches!(op, ConvertOp::Sext | ConvertOp::Uext)
                    && from == ty
                {
                    let retained = if op == ConvertOp::Sext {
                        mask(func.value_type(arg)) >> 1
                    } else {
                        mask(func.value_type(arg))
                    };
                    if possible_bits(func, original) & !retained == 0 {
                        return Some((Rule::BoundedRoundTrip, Fold::Value(original)));
                    }
                }
                let combined = match (op, inner_op) {
                    (ConvertOp::Trunc, _) if ty == from => {
                        return Some((Rule::ExtensionChain, Fold::Value(original)));
                    }
                    (ConvertOp::Trunc, _) if ty.bytes() < from.bytes() => Some(ConvertOp::Trunc),
                    (ConvertOp::Trunc, ConvertOp::Uext | ConvertOp::Sext) => Some(inner_op),
                    (ConvertOp::Uext | ConvertOp::Sext, ConvertOp::Uext) => Some(ConvertOp::Uext),
                    (ConvertOp::Sext, ConvertOp::Sext) => Some(ConvertOp::Sext),
                    // Zero-extending a sign extension preserves the intermediate
                    // width's sign bits, not those of the final width.
                    _ => None,
                };
                if let Some(op) = combined {
                    return Some((
                        Rule::ExtensionChain,
                        Fold::Data(InstData::Convert {
                            op,
                            ty,
                            arg: original,
                        }),
                    ));
                }
            }
        }
        InstData::Icmp { cond, args: [a, b] } if a == b => {
            let truth = matches!(
                cond,
                IntCC::Eq | IntCC::Sle | IntCC::Sge | IntCC::Ule | IntCC::Uge
            );
            return Some((
                Rule::CompareSelf,
                Fold::Data(InstData::iconst(Type::I8, i64::from(truth))),
            ));
        }
        InstData::Icmp { cond, args: [a, b] } if matches!(cond, IntCC::Eq | IntCC::Ne) => {
            if int_bits(func, b) == Some(0) {
                if let Some(source) = widening_source(func, a) {
                    let zero = func.insert_inst(
                        InsertPoint::Before(inst),
                        InstData::iconst(func.value_type(source), 0),
                    );
                    func.set_inst_loc(zero, func.inst_loc(inst));
                    return Some((
                        Rule::CompareNarrowZero,
                        Fold::Data(InstData::Icmp {
                            cond,
                            args: [source, func.first_result(zero)],
                        }),
                    ));
                }
                if func.value_type(a) == Type::I8
                    && let ValueDef::Result(inner, 0) = func.value_def(a)
                    && let InstData::Icmp {
                        cond: inner_cond,
                        args,
                    } = *func.inst_data(inner)
                {
                    // Integer comparisons are canonical i8 0/1. Copying their
                    // payload preserves this result's identity and location,
                    // without changing any other use of the inner comparison.
                    return Some((
                        Rule::CompareOfCompare,
                        Fold::Data(InstData::Icmp {
                            cond: if cond == IntCC::Eq {
                                inner_cond.inverted()
                            } else {
                                inner_cond
                            },
                            args: args.map(|v| func.resolve(v)),
                        }),
                    ));
                }
            }
            if let ValueDef::Result(left, 0) = func.value_def(a)
                && let ValueDef::Result(right, 0) = func.value_def(b)
                && let InstData::Convert { op, ty, arg: x } = *func.inst_data(left)
                && matches!(op, ConvertOp::Sext | ConvertOp::Uext)
                && let InstData::Convert {
                    op: right_op,
                    ty: right_ty,
                    arg: y,
                } = *func.inst_data(right)
                && op == right_op
                && ty == right_ty
            {
                let (x, y) = (func.resolve(x), func.resolve(y));
                let from = func.value_type(x);
                // Matching widening extensions are injective. Truncation and
                // mixed sign/zero extensions do not preserve equality this way.
                if from.is_int()
                    && ty.is_int()
                    && from == func.value_type(y)
                    && from.bytes() < ty.bytes()
                {
                    return Some((
                        Rule::CompareExtensions,
                        Fold::Data(InstData::Icmp { cond, args: [x, y] }),
                    ));
                }
            }
        }
        _ => {}
    }
    canonicalized.then_some((Rule::Canonicalize, Fold::Data(data)))
}

/// Reuse only a quotient already executed earlier in this block. Keeping that
/// division preserves zero-divisor traps and signed MIN/-1 overflow traps;
/// introducing a signed division for a standalone remainder would not.
fn reuse_quotients(func: &mut Function) -> bool {
    // Only a remainder can be rewritten; most functions have none.
    let remainder = func.layout_insts().any(|(_, inst)| {
        matches!(
            func.inst_data(inst),
            InstData::Binary {
                op: BinaryOp::Srem | BinaryOp::Urem,
                ..
            }
        )
    });
    if !remainder {
        return false;
    }
    let mut quotients = keel_ir::fxhash::FxHashMap::default();
    let mut changed = false;
    for block in func.blocks().collect::<Vec<_>>() {
        quotients.clear();
        for inst in func.block_insts(block).to_vec() {
            changed |= reuse_quotient(func, inst, &mut quotients);
        }
    }
    changed
}

pub(crate) type Quotients = keel_ir::fxhash::FxHashMap<(BinaryOp, [Value; 2]), Value>;

/// The caller clears this table at every block boundary and may cap its size.
/// Only an earlier quotient can guard the remainder's zero/overflow behavior.
pub(crate) fn reuse_quotient(func: &mut Function, inst: Inst, quotients: &mut Quotients) -> bool {
    let InstData::Binary { op, args } = *func.inst_data(inst) else {
        return false;
    };
    let args = args.map(|v| func.resolve(v));
    let division = match op {
        BinaryOp::Sdiv | BinaryOp::Udiv => {
            quotients.insert((op, args), func.first_result(inst));
            return false;
        }
        BinaryOp::Srem => BinaryOp::Sdiv,
        BinaryOp::Urem => BinaryOp::Udiv,
        _ => return false,
    };
    let Some(&quotient) = quotients.get(&(division, args)) else {
        return false;
    };
    let product = func.insert_inst(
        InsertPoint::Before(inst),
        InstData::Binary {
            op: BinaryOp::Imul,
            args: [quotient, args[1]],
        },
    );
    func.set_inst_loc(product, func.inst_loc(inst));
    *func.inst_data_mut(inst) = InstData::Binary {
        op: BinaryOp::Isub,
        args: [args[0], func.first_result(product)],
    };
    Rule::QuotientReuse.hit();
    true
}

pub fn run(func: &mut Function) -> bool {
    run_from(func, false)
}

/// `run` on a function whose every instruction is in canonical form, as the
/// pass manager guarantees on entry.
pub(crate) fn run_canonical(func: &mut Function) -> bool {
    run_from(func, true)
}

fn run_from(func: &mut Function, canonical: bool) -> bool {
    let combined_bytes = byte_access::run(func);
    let reused_quotients = reuse_quotients(func);
    // Until the function first changes, every instruction is still canonical.
    let mut canonical = canonical && !reused_quotients && !combined_bytes;
    let mut lazy = LazyUsers::new(func);
    let layout: usize = func.layout_insts().count();
    let mut work: Scratch<Inst> = Scratch::new();
    work.reserve(layout);
    for block in func.blocks() {
        work.extend_from_slice(func.block_insts(block));
    }
    // Start with definitions first within the usual layout; dependency
    // notifications make the final result independent of layout order.
    work.reverse();
    let mut queued: Option<Scratch<bool>> = None;
    let mut changed = reused_quotients || combined_bytes;
    let mut waiting: Scratch<Inst> = Scratch::new();
    let mut kept: Vec<Value> = Vec::new();
    while let Some(inst) = work.pop() {
        if let Some(queued) = &mut queued {
            queued[inst.index()] = false;
        }
        if func.is_removed(inst) {
            continue;
        }
        // Canonical instructions without rules here stay as they are; the
        // opcode alone says so, without reading results or their values.
        if canonical && !has_rules(func.inst_data(inst)) {
            continue;
        }
        let insts = func.num_insts();
        if func.inst_results(inst).is_empty() {
            if let Some(data) = simplify_branch(func, Uses::Users(&lazy), inst) {
                let users = lazy.get_mut(func);
                users.resize(func.num_values());
                let queued = queued.get_or_insert_with(|| queue_membership(func, &work));
                queue_new(func, insts, users, queued, &mut work);
                // A terminator has no result users to notify, but its new
                // condition must notify it if that producer changes later.
                func.inst_data(inst)
                    .for_each_operand(|v| users.remove(func.resolve(v), inst));
                *func.inst_data_mut(inst) = data;
                func.inst_data(inst)
                    .for_each_operand(|v| users.push(func.resolve(v), inst));
                Rule::BranchCondition.hit();
                changed = true;
                canonical = false;
            } else {
                lazy.record_new(func, insts);
            }
            continue;
        }
        let fold = simplify(func, inst, Uses::Users(&lazy), canonical);
        // New instructions need not be canonical, even without a fold.
        canonical &= fold.is_none() && func.num_insts() == insts;
        let Some((rule, fold)) = fold else {
            lazy.record_new(func, insts);
            continue;
        };
        let queued = queued.get_or_insert_with(|| queue_membership(func, &work));
        let users = lazy.get_mut(func);
        let result = func.first_result(inst);
        waiting.clear();
        for &result in func.inst_results(inst) {
            waiting.extend(users.lists.get(result));
        }
        match fold {
            Fold::Multi(constants) => {
                queue_new(func, insts, users, queued, &mut work);
                const_fold::replace_with_constants(func, inst, &constants);
                users.resize(func.num_values());
                users.tracked_insts = users.tracked_insts.max(func.num_insts());
                queued.resize(func.num_insts(), false);
            }
            Fold::Value(value) => {
                queue_new(func, insts, users, queued, &mut work);
                let value = func.resolve(value);
                if value == result {
                    continue;
                }
                func.replace_all_uses(result, value);
                func.remove_inst(inst);
                users.replace(result, value);
            }
            Fold::Data(data) => {
                // Strength reduction can create constants and helper ops with fresh values.
                queue_new(func, insts, users, queued, &mut work);
                if *func.inst_data(inst) == data {
                    continue;
                }
                // An operand that stays is already registered.
                kept.clear();
                func.inst_data(inst)
                    .for_each_operand(|v| kept.push(func.resolve(v)));
                *func.inst_data_mut(inst) = data;
                func.inst_data(inst).for_each_operand(|v| {
                    let v = func.resolve(v);
                    if let Some(at) = kept.iter().position(|&k| k == v) {
                        kept.swap_remove(at);
                    } else {
                        users.push(v, inst);
                    }
                });
                // Revisit the rewritten instruction (e.g. shift by zero).
                queued[inst.index()] = true;
                work.push(inst);
            }
        }
        for &user in &waiting {
            if !queued[user.index()] {
                queued[user.index()] = true;
                work.push(user);
            }
        }
        rule.hit();
        changed = true;
    }
    changed
}

/// Membership is needed once rules start adding to the initial worklist.
fn queue_membership(func: &Function, work: &[Inst]) -> Scratch<bool> {
    let mut queued = Scratch::filled(func.num_insts(), false);
    for &inst in work {
        queued[inst.index()] = true;
    }
    queued
}

/// Registers every instruction inserted after `insts` in `users` so use counts
/// never undercount, and queues newly inserted comparisons for simplification.
fn queue_new(
    func: &Function,
    insts: usize,
    users: &mut Users,
    queued: &mut Scratch<bool>,
    work: &mut Scratch<Inst>,
) {
    users.register_new(func, insts);
    queued.resize(func.num_insts(), false);
    for inst in (insts..func.num_insts()).map(Inst::new) {
        if !func.is_removed(inst)
            && matches!(
                func.inst_data(inst),
                InstData::Icmp { .. } | InstData::Fcmp { .. }
            )
        {
            queued[inst.index()] = true;
            work.push(inst);
        }
    }
}

/// One visit, with no user graph, reassociation, reciprocal division expansion,
/// recursive known-bit rules, or consumer requeue. Used by the bounded Fast
/// pipeline. An instruction replaced by another value joins `removed`, and the
/// caller takes it out of its block.
pub(crate) fn simplify_once(func: &mut Function, inst: Inst, removed: &mut Vec<Inst>) -> bool {
    if func.inst_results(inst).is_empty() {
        return false;
    }
    let Some((rule, fold)) = simplify(func, inst, Uses::Unknown, false) else {
        return false;
    };
    match fold {
        Fold::Value(value) => {
            let value = func.resolve(value);
            let result = func.first_result(inst);
            if value == result {
                return false;
            }
            func.replace_all_uses(result, value);
            removed.push(inst);
        }
        Fold::Data(data) => {
            if *func.inst_data(inst) == data {
                return false;
            }
            *func.inst_data_mut(inst) = data;
        }
        Fold::Multi(constants) => const_fold::replace_with_constants(func, inst, &constants),
    }
    rule.hit();
    true
}

#[cfg(test)]
mod signed_shift_possible_tests {
    use super::*;

    #[test]
    fn i32_sign_proof_is_bounded_and_resolves_aliases() {
        let mut m = keel_ir::parse(
            "func @f(i32, i32, i32) -> i32 {\nblock0(v0: i32, v1: i32, v2: i32):\n v3 = iconst.i32 2147483647\n v4 = and v0, v3\n v5 = iconst.i64 -27\n v6 = sshr v1, v5\n v7 = or v6, v2\n v8 = iconst.i32 7\n v9 = and v7, v8\n return v9\n}",
        ).unwrap();
        let f = &mut m.functions[0];
        // Simulate a stale raw operand after a prior replacement.
        f.replace_all_uses(Value::new(1), Value::new(4));
        assert_eq!(possible(f, Value::new(6), 2), 0x03ff_ffff);
        assert_eq!(possible(f, Value::new(6), 1), 0xffff_ffff);
        assert_eq!(possible(f, Value::new(6), 0), 0xffff_ffff);
        assert_eq!(possible(f, Value::new(7), DEPTH), 0xffff_ffff);
        // A mask omitting possible source bits cannot cover the shift.
        assert_ne!(possible(f, Value::new(6), DEPTH) & !7, 0);
        // Unknown-sign aliases must never be treated as nonnegative.
        f.replace_all_uses(Value::new(4), Value::new(0));
        assert_eq!(possible(f, Value::new(6), DEPTH), 0xffff_ffff);
    }

    #[test]
    fn only_i32_constant_shifts_admit_the_pilot() {
        for ty in ["i8", "i16", "i32", "i64", "i128"] {
            let source = format!(
                "func @f({ty}, i64) -> {ty} {{\nblock0(v0: {ty}, v1: i64):\n v2 = iconst.{ty} 127\n v3 = and v0, v2\n v4 = iconst.i64 5\n v5 = sshr v3, v4\n v6 = sshr v3, v1\n return v5\n}}"
            );
            let m = keel_ir::parse(&source).unwrap();
            let f = &m.functions[0];
            let full = mask(f.value_type(Value::new(5)));
            assert_eq!(
                possible(f, Value::new(5), DEPTH),
                if ty == "i32" { 3 } else { full }
            );
            assert_eq!(possible(f, Value::new(6), DEPTH), full);
        }
    }

    #[test]
    fn lazy_users_and_queue_new_never_undercount_inserted_instructions() {
        let mut m = keel_ir::parse(
            "func @f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iadd v0, v1
    return v2
}",
        )
        .unwrap();
        let f = &mut m.functions[0];
        let v0 = Value::new(0);
        let v1 = Value::new(1);
        let ret = f.block_insts(f.entry_block().unwrap())[1];
        let mut lazy = LazyUsers::new(f);
        let before = f.num_insts();
        // Insert a non-comparison instruction before LazyUsers is initialized.
        let extra = f.insert_inst(
            InsertPoint::Before(ret),
            InstData::Binary {
                op: BinaryOp::Xor,
                args: [v0, v1],
            },
        );
        // Uninitialized counts() and get() must include `extra`.
        assert_eq!(lazy.counts(f)[v0.index()], 2);
        let users = lazy.get_mut(f);
        assert_eq!(users.len[v0.index()], 2);
        let mut queued = Scratch::filled(f.num_insts(), false);
        let mut work = Scratch::new();
        // queue_new must not double-count `extra` already scanned by get_mut,
        // and must count a second newly inserted non-comparison instruction.
        queue_new(f, before, users, &mut queued, &mut work);
        assert_eq!(users.len[v0.index()], 2);
        let before2 = f.num_insts();
        let _extra2 = f.insert_inst(
            InsertPoint::Before(extra),
            InstData::Binary {
                op: BinaryOp::And,
                args: [v0, v1],
            },
        );
        queue_new(f, before2, users, &mut queued, &mut work);
        assert_eq!(users.len[v0.index()], 3);
    }
}
