//! The typed syntax tree the parser builds. Every expression has its C
//! type, and the parser has made every implicit conversion an explicit
//! `Cast`: the integer promotions, the usual arithmetic conversions,
//! conversion on assignment, array and function decay (`Addr`). Code
//! generation only has to follow it.

use crate::arena::FrozenBodyArena;
use crate::types::{BitField, FuncTy, Sugar, Ty};
use crate::{Error, Loc};
use keel_ir::{Intrinsic, OverflowOp, RmwOp};

/// A switch interval after conversion to the promoted controlling type.
#[derive(Copy, Clone, Debug)]
pub struct SwitchCase {
    pub first: i64,
    pub last: i64,
    pub label: usize,
}

pub type LocalId = usize;

#[derive(Copy, Clone, Debug)]
pub struct Expr<'a> {
    pub kind: ExprKind<'a>,
    /// Qualifier/type shape retained through lvalues and pointer values.
    pub sugar: Sugar<'a>,
    pub ty: Ty<'a>,
    pub loc: Loc,
}

impl<'a> Expr<'a> {
    pub fn with_sugar(mut self, sugar: Sugar<'a>) -> Self {
        self.sugar = sugar;
        self
    }
}

/// A member access on a struct/union/complex operand, `offset` bytes in.
#[derive(Copy, Clone, Debug)]
pub struct MemberExpr<'a> {
    pub base: &'a Expr<'a>,
    pub offset: u64,
    pub bits: Option<BitField>,
    pub align: u64,
    pub nonstring: bool,
}

/// GNU's statement expression `({ ...; e; })`: the statements, in a block
/// scope, then the value of the last one if it is an expression.
#[derive(Copy, Clone, Debug)]
pub struct StmtExpr<'a> {
    pub scope: usize,
    pub stmts: &'a [Stmt<'a>],
    pub value: Option<&'a Expr<'a>>,
}

/// Converted case intervals and their label indices in a `switch` body.
#[derive(Copy, Clone, Debug)]
pub struct SwitchStmt<'a> {
    pub cond: &'a Expr<'a>,
    pub body: &'a Stmt<'a>,
    pub cases: &'a [SwitchCase],
    pub default: Option<usize>,
    pub labels: usize,
}

#[derive(Copy, Clone, Debug)]
pub enum ExprKind<'a> {
    /// An integer constant, as the bits of its type (sign-extended).
    Int(i64),
    Float(f64),
    /// A string literal (an array lvalue), by index in the string table.
    Str(usize),
    /// GNU's `&&label`: the label's number in its function's
    /// [`FuncDef::label_addrs`], from 1, as a `void *`.
    LabelAddr(usize),
    Local(LocalId),
    /// A function or an object with static storage, by index in the
    /// global table.
    Global(usize),
    Unary(UnOp, &'a Expr<'a>),
    /// Operands of one type (the result's, or for comparisons the type they
    /// are compared as); shifts convert the amount to the left's type.
    /// Mixed real/complex add/sub keeps each operand's domain, at the common
    /// component precision, to preserve untouched imaginary zero signs.
    Binary(BinOp, &'a Expr<'a>, &'a Expr<'a>),
    /// `ptr + index * size`, `index` a `long`.
    PtrAdd(&'a Expr<'a>, &'a Expr<'a>, u64),
    /// `(a - b) / size`, a `long`.
    PtrDiff(&'a Expr<'a>, &'a Expr<'a>, u64),
    LogAnd(&'a Expr<'a>, &'a Expr<'a>),
    LogOr(&'a Expr<'a>, &'a Expr<'a>),
    /// The right side is already converted to the left's type.
    Assign(&'a Expr<'a>, &'a Expr<'a>),
    /// `lhs op= rhs`: the left is converted to the right's type, combined
    /// with the right, and converted back.
    OpAssign {
        op: BinOp,
        lhs: &'a Expr<'a>,
        rhs: &'a Expr<'a>,
    },
    /// `p += n` / `p -= n` on a pointer: `n` is a `long`, already negated
    /// for `-=`; `size` is the element size.
    PtrOpAssign {
        lhs: &'a Expr<'a>,
        rhs: &'a Expr<'a>,
        size: u64,
    },
    /// `++` and `--`, prefix or postfix.
    IncDec {
        lhs: &'a Expr<'a>,
        inc: bool,
        prefix: bool,
    },
    Cond(&'a Expr<'a>, &'a Expr<'a>, &'a Expr<'a>),
    /// GNU's statement expression `({ ...; e; })`: the statements, in
    /// a block scope, then the value of the last one if it is an
    /// expression.
    StmtExpr(&'a StmtExpr<'a>),
    Comma(&'a Expr<'a>, &'a Expr<'a>),
    /// Calls a function pointer. Arguments are converted to the parameter
    /// types, and extra ones promoted.
    Call(&'a Expr<'a>, &'a [Expr<'a>]),
    /// Converts the operand to this expression's type.
    Cast(&'a Expr<'a>),
    /// GNU union construction: initialize the matching member once, yielding
    /// a union rvalue with its own storage. The member may be a bit-field.
    UnionCast(&'a Expr<'a>, Option<BitField>),
    VectorIndex(&'a Expr<'a>, &'a Expr<'a>),
    Deref(&'a Expr<'a>),
    Addr(&'a Expr<'a>),
    /// A member of a struct-typed operand, `offset` bytes in.
    Member(&'a MemberExpr<'a>),
    /// `va_start(ap)` and `va_arg(ap)` (of this expression's type), given
    /// the address of the `va_list` object. `va_copy` is an assignment, of
    /// the pointer on Apple arm64 and of the struct on SysV.
    VaStart(&'a Expr<'a>),
    VaArg(&'a Expr<'a>),
    Builtin(Builtin, &'a [Expr<'a>]),
    /// A compound literal in a function: a local initialized here.
    CompoundLit(LocalId, &'a Init<'a>),
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ExprUse {
    Value,
    Address,
    IndirectGoto,
}

impl<'a> ExprKind<'a> {
    /// Visit expression operands in order. Statement bodies and initializer
    /// lists have separate scope and traversal rules at the call sites.
    pub(crate) fn visit_operands<E>(
        &self,
        mut visit: impl FnMut(&Expr<'a>, ExprUse) -> Result<(), E>,
    ) -> Result<(), E> {
        match *self {
            Self::Unary(_, a)
            | Self::Cast(a)
            | Self::UnionCast(a, _)
            | Self::Deref(a)
            | Self::VaStart(a)
            | Self::VaArg(a)
            | Self::IncDec { lhs: a, .. } => visit(a, ExprUse::Value)?,
            Self::Addr(a) => visit(a, ExprUse::Address)?,
            Self::Member(m) => visit(m.base, ExprUse::Address)?,
            Self::VectorIndex(a, b)
            | Self::Binary(_, a, b)
            | Self::PtrAdd(a, b, _)
            | Self::PtrDiff(a, b, _)
            | Self::LogAnd(a, b)
            | Self::LogOr(a, b)
            | Self::Assign(a, b)
            | Self::Comma(a, b)
            | Self::OpAssign { lhs: a, rhs: b, .. }
            | Self::PtrOpAssign { lhs: a, rhs: b, .. } => {
                visit(a, ExprUse::Value)?;
                visit(b, ExprUse::Value)?;
            }
            Self::Cond(a, b, c) => {
                visit(a, ExprUse::Value)?;
                visit(b, ExprUse::Value)?;
                visit(c, ExprUse::Value)?;
            }
            Self::Call(callee, args) => {
                visit(callee, ExprUse::Value)?;
                for arg in args {
                    visit(arg, ExprUse::Value)?;
                }
            }
            Self::Builtin(_, args) => {
                for arg in args {
                    visit(arg, ExprUse::Value)?;
                }
            }
            Self::Int(_)
            | Self::Float(_)
            | Self::Str(_)
            | Self::LabelAddr(_)
            | Self::Local(_)
            | Self::Global(_)
            | Self::CompoundLit(..)
            | Self::StmtExpr(_) => {}
        }
        Ok(())
    }
}

#[derive(Copy, Clone, PartialEq, Debug)]
pub enum UnOp {
    Neg,
    BitNot,
    /// `!`: an `int` 0 or 1.
    Not,
}

#[derive(Copy, Clone, PartialEq, Debug)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Shl,
    Shr,
    And,
    Or,
    Xor,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl BinOp {
    pub fn is_comparison(self) -> bool {
        matches!(
            self,
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
        )
    }
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum GenericAtomicOp {
    Load,
    Store,
    Exchange,
    CompareExchange,
}

#[derive(Copy, Clone, PartialEq, Debug)]
pub enum Builtin {
    /// Two equal vector inputs followed by constant lane indices.
    VectorShuffle,
    /// Typed integer reduction using the portable IR reduction contract.
    VectorReduce(keel_ir::VectorReduceOp),
    Pclmulqdq(keel_ir::Intrinsic, u8),
    /// Checked legacy AES-NI builtin with canonical i64x2 operands.
    X86Aes(Intrinsic),
    /// Checked 128-bit SSE2 saturating integer binary operation.
    X86Saturating(Intrinsic),
    X86PackedShift(Intrinsic),
    /// Raw SSE2 conversion, retaining MXCSR effects and integer-indefinite results.
    X86PackedConversion(Intrinsic),
    /// Typed vendor bridge to an existing effectful FMA/F16C operation.
    X86Value(Intrinsic),
    /// Runtime capability with CPU-leaf and executable OS-state checks,
    /// indexed into [`crate::x86_cpu::FEATURES`].
    X86CpuSupports(u8),
    /// Direct runtime queries need no constructor or shared cache.
    X86CpuInit,
    /// Internal scalar broadcast after checked element conversion.
    VectorSplat,
    /// Quiet AVX comparison; the integer mask is bitcast back to the C float vector.
    VectorFloatCompare(keel_ir::FloatCC),
    /// Constructs a complex pair without arithmetic on either component.
    Complex,
    /// Explicit C memory builtin; three operands, or four for its checked
    /// runtime variant. Both return the destination pointer.
    Memory(Intrinsic),
    Bswap,
    Fabs,
    Sqrt,
    /// Copy the sign bit without floating-point arithmetic.
    Copysign,
    /// Signed integer absolute value; MIN retains its wrapped bit pattern.
    Abs,
    /// The sign bit of a float, as an `int`: 1 for -0.0 and negative NaNs
    /// too.
    Signbit,
    Clz,
    /// Leading bits equal to the sign bit, excluding the sign bit itself.
    Clrsb,
    Ctz,
    /// One-based least significant set bit; zero for a zero input.
    Ffs,
    Popcount,
    /// `(a, b, result_ptr)`: stores the wrapped result and returns `_Bool`.
    Overflow(OverflowOp),
    /// Mixed integer types, exact mathematical representability.
    GenericOverflow(OverflowOp),
    /// Evaluates its arguments once and returns the first value. Branch
    /// likelihood metadata is validated by the parser, then ignored.
    Hint,
    /// Plain `__builtin_expect`, including its fallthrough hint.
    Expect,
    /// A side-effect-free integer query resolved after required C inlining.
    ConstantQuery,
    /// Advisory prefetch with no emitted instruction; evaluates its address.
    Prefetch,
    /// Pointer alignment contract (`1 << shift`); optional offset remains a runtime operand.
    AssumeAligned(u8),
    Alloca,
    Trap,
    /// A resumable debugger breakpoint, unlike the terminating `Trap`.
    Debugtrap,
    /// A fresh read of the read-only x86 global RSP register variable.
    StackPointer,
    /// An asm GPR input's object representation, read from an aggregate value.
    AsmAggregateBits,
    /// `__builtin_return_address(depth)` on x86-64 Linux, bounded to 0..64.
    ReturnAddress(u8),
    /// Native `__builtin_frame_address(depth)`, bounded to 0..64.
    FrameAddress(u8),
    /// The atomic builtins (`__atomic_*`, `__sync_*`, `__c11_atomic_*`),
    /// with their arguments put in one shape, the C11 memory order last
    /// except compare-exchange (see below). Nonconstant orders use seq_cst.
    ///
    /// `(ptr, order)`: the value.
    AtomicLoad,
    /// GCC buffer interfaces; the object representation is an integer.
    AtomicGeneric {
        kind: GenericAtomicOp,
        size: u8,
    },
    /// `(ptr, value, order)`: arithmetic in the value's type, retried with a
    /// compare-and-swap of the object's representation.
    AtomicArithmetic {
        op: BinOp,
        new: bool,
    },
    /// `(ptr, value, order)`: the value stored, if the type is not void.
    AtomicStore,
    /// `(ptr, value, order)`: the old value, or with `new` the result.
    AtomicRmw {
        op: RmwOp,
        new: bool,
    },
    /// `(ptr, expected, desired, order)`: the old value.
    AtomicCas,
    /// `(ptr, expected, desired, order)`: whether it swapped.
    AtomicCasBool,
    /// `(ptr, expected_ptr, desired, success, failure[, weak])`: whether
    /// it swapped; only on failure does `*expected_ptr` get the value found.
    /// Weak is implemented as strong. Every argument is evaluated once.
    AtomicCompareExchange,
    /// `(order)`.
    Fence,
}

impl Builtin {
    pub(crate) fn atomic_order_indices(self, arg_count: usize) -> (usize, Option<usize>) {
        match self {
            Self::AtomicCompareExchange => (3, Some(4)),
            Self::AtomicGeneric {
                kind: GenericAtomicOp::CompareExchange,
                ..
            } => (4, Some(5)),
            _ => (arg_count - 1, None),
        }
    }
}

/// An initializer, flattened: the object is zero except for these items.
#[derive(Copy, Clone, Debug, Default)]
pub struct Init<'a> {
    pub items: &'a [InitItem<'a>],
}

impl<'a> Init<'a> {
    pub(crate) fn expressions(&self) -> impl Iterator<Item = &'a Expr<'a>> {
        self.items.iter().filter_map(|item| match *item {
            InitItem::Expr { expr, .. } => Some(expr),
            InitItem::Bytes { .. } => None,
        })
    }
}

#[derive(Copy, Clone, Debug)]
pub enum InitItem<'a> {
    /// A scalar (converted to the member's type) or a struct-typed
    /// expression to copy, at a byte offset.
    Expr {
        offset: u64,
        expr: &'a Expr<'a>,
        bits: Option<BitField>,
    },
    /// Encoded string units or a run of constant array elements.
    Bytes { offset: u64, bytes: &'a [u8] },
}

/// How an output contributes to the lowered assembly contract.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum AsmOutputKind {
    Register,
    /// An address input with no SSA result or writeback.
    Memory,
    /// A balanced hardware-RSP dependency, supplied as a snapshot input.
    StackPointer,
}

/// Checked GNU assembly; read/write register outputs supply implicit tied inputs.
#[derive(Copy, Clone, Debug)]
pub struct AsmStmt<'a> {
    pub template: &'a str,
    pub constraints: &'a str,
    pub outputs: &'a [(Expr<'a>, bool)],
    pub output_kinds: &'a [AsmOutputKind],
    pub inputs: &'a [Expr<'a>],
    /// C destinations selected by an asm-local restoration trampoline.
    pub goto_labels: &'a [&'a str],
    pub loc: Loc,
}

#[derive(Copy, Clone, Debug)]
pub enum Stmt<'a> {
    Expr(&'a Expr<'a>),
    Asm(&'a AsmStmt<'a>),
    /// A local's initialization, at its declaration.
    Init(LocalId, Init<'a>, Loc),
    /// A local declared without an initializer. Each time its declaration
    /// is reached it is a new object with an indeterminate value, so its
    /// old value (from the last trip round a loop) is not needed.
    Declare(LocalId),
    Block(&'a [Stmt<'a>]),
    /// Statements in a block scope (a compound statement or a `for`), by
    /// its index in the function's scopes.
    Scoped(usize, &'a [Stmt<'a>]),
    If(&'a Expr<'a>, &'a Stmt<'a>, Option<&'a Stmt<'a>>),
    While(&'a Expr<'a>, &'a Stmt<'a>),
    DoWhile(&'a Stmt<'a>, &'a Expr<'a>),
    /// Expressions are arena-referenced to keep statements (which blocks
    /// hold by value) small.
    For {
        init: Option<&'a Stmt<'a>>,
        cond: Option<&'a Expr<'a>>,
        step: Option<&'a Expr<'a>>,
        body: &'a Stmt<'a>,
    },
    /// Converted case intervals and their label indices in the body,
    /// and which label is `default`.
    Switch(&'a SwitchStmt<'a>),
    /// The label of a switch case, by index in its switch.
    Case(usize, Loc),
    Fallthrough,
    Break(Loc),
    Continue(Loc),
    Return(Option<&'a Expr<'a>>, Loc),
    Goto(&'a str, Loc),
    /// GNU's `goto *p`, to a label whose address was taken.
    GotoIndirect(&'a Expr<'a>),
    Label(&'a str),
}

const _: () = assert!(std::mem::size_of::<ExprKind<'_>>() <= 32);
const _: () = assert!(std::mem::size_of::<Expr<'_>>() <= 80);
const _: () = assert!(std::mem::size_of::<Stmt<'_>>() <= 40);

impl<'a> Stmt<'a> {
    /// The named labels of a statement with only such labels, and the
    /// statement.
    pub fn labeled(&self) -> Option<(&'a [Stmt<'a>], &'a Stmt<'a>)> {
        let Stmt::Block(items) = self else {
            return None;
        };
        let (next, labels) = items.split_last()?;
        (!labels.is_empty() && labels.iter().all(|s| matches!(s, Stmt::Label(_))))
            .then_some((labels, next))
    }
}

#[derive(Clone, Debug)]
pub struct Local<'a> {
    /// Fixed register used when this local is a direct extended-asm operand.
    pub asm_register: Option<keel_ir::PhysReg>,
    pub nonstring: bool,
    /// Zero this object when its declaration executes without an initializer.
    pub zero_init: bool,
    /// The source name; made-up ones, which are not identifiers, have a
    /// `.` (`compound literal.3`).
    pub name: &'a str,
    pub ty: Ty<'a>,
    /// Backing storage for a compound literal; validate only when evaluated.
    pub compound_literal: bool,
    pub sugar: Sugar<'a>,
    pub align: u64,
    /// The block scope it is declared in, `None` for the function's
    /// outermost one.
    pub scope: Option<usize>,
    /// Its address is taken (or it is an aggregate, or `volatile`), so it
    /// lives in memory rather than in an SSA variable.
    pub in_memory: bool,
    /// Checked cleanup callback, registered only when this declaration executes.
    pub cleanup: Option<(usize, Loc)>,
}

#[derive(Debug)]
pub struct FuncDef<'a> {
    /// Index in the global table.
    pub global: usize,
    pub ty: &'a FuncTy<'a>,
    /// Declared parameter objects in argument order. Their local types may be
    /// narrower than `ty.params`, which describes the incoming ABI values.
    pub params: Vec<LocalId>,
    pub locals: Vec<Local<'a>>,
    /// VM declarations can capture bounds without allocating a VLA object.
    pub has_vm: bool,
    pub has_cleanup: bool,
    pub label_depths: crate::parse::LabelDepths<'a>,
    /// Direct calls checked against final nonlocal-exit contracts, even in unused bodies.
    pub direct_calls: Vec<(usize, Loc)>,
    /// The parent of each block scope; `None` for the outermost.
    pub scopes: Vec<Option<usize>>,
    /// Its static locals, as globals, with the block scope of each.
    pub static_locals: Vec<(usize, Option<usize>)>,
    /// The labels whose address is taken (`&&label`), numbered from 1.
    pub label_addrs: Vec<&'a str>,
    /// The first x86 builtin call the function's features do not permit,
    /// reported only if the function is emitted.
    pub x86_feature_error: Option<Error>,
    pub body: &'a [Stmt<'a>],
    pub loc: Loc,
    /// Keeps the body's expressions and statements alive through lowering.
    pub nodes: FrozenBodyArena,
}

/// A file-scope name: a function or an object with static storage
/// (including `static` locals and file-scope compound literals).
#[derive(Clone, Debug)]
pub struct Global<'a> {
    /// GNU inline emission rules apply to this function's declarations.
    pub gnu_inline: bool,
    /// A GNU extern-inline body is available for inlining, never emitted.
    pub gnu_inline_only: bool,
    pub nonstring: bool,
    pub name: &'a str,
    /// The linker name (`__asm("_" "realpath" "$DARWIN_EXTSN")` renames).
    pub symbol: &'a str,
    pub ty: Ty<'a>,
    /// From the last declaration.
    pub sugar: Sugar<'a>,
    pub align: u64,
    /// `static`, or a C99 `inline` definition without `extern`.
    pub internal: bool,
    /// Defined in this file: a function body, an initializer, or a
    /// tentative definition (`int x;`).
    pub defined: bool,
    /// Backing storage for a file-scope compound literal.
    pub compound_literal: bool,
    pub init: Option<Init<'a>>,
    pub is_const: bool,
    pub thread_local: bool,
    pub returns_twice: bool,
    /// Retained across permissive ordinary redeclarations for cleanup ABI validation.
    pub incompatible_return: bool,
    /// Every declaration seen has the canonical library builtin prototype.
    pub library_builtin_compatible: bool,
    pub function_attrs: keel_ir::FunctionAttrs,
    /// Explicit `visibility(..)`, from any declaration. Without effect on
    /// internal symbols.
    pub visibility: Option<Visibility>,
    /// Where ordinary weak binding was first written, merged across all
    /// declarations (including declarations following definitions/references).
    pub weak: Option<Loc>,
    /// First executable lifecycle annotation, validated after all redeclarations.
    pub lifecycle: Option<Loc>,
    /// Compiler emission root; does not request linker retention.
    pub used: bool,
    pub retain: Option<Loc>,
    pub section: Option<keel_ir::SectionName>,
    /// Index in the function list, for a defined function.
    pub func: Option<usize>,
}

impl<'a> Global<'a> {
    pub(crate) fn new(name: &'a str, ty: Ty<'a>) -> Self {
        Self {
            gnu_inline: false,
            gnu_inline_only: false,
            nonstring: false,
            name,
            symbol: name,
            ty,
            sugar: Sugar::Plain,
            align: 1,
            internal: false,
            defined: false,
            compound_literal: false,
            init: None,
            is_const: false,
            thread_local: false,
            returns_twice: false,
            incompatible_return: false,
            library_builtin_compatible: false,
            function_attrs: keel_ir::FunctionAttrs::default(),
            visibility: None,
            weak: None,
            lifecycle: None,
            used: false,
            retain: None,
            section: None,
            func: None,
        }
    }

    /// Emitted hidden: an explicit hidden or internal visibility on a
    /// symbol with external linkage.
    pub fn hidden(&self) -> bool {
        !self.internal && self.visibility.is_some_and(Visibility::hidden)
    }
}

/// GNU symbol visibility. `protected` is not supported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Visibility {
    Default,
    Hidden,
    /// Hidden, and promised not to be called from outside the module; it is
    /// emitted as hidden, which makes no such assumption.
    Internal,
}

impl Visibility {
    pub fn hidden(self) -> bool {
        self != Visibility::Default
    }
}
