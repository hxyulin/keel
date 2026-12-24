//! Instruction formats.
//!
//! Each format is a variant of [`InstData`], so a malformed instruction (a
//! jump without a target, a load without a type) cannot be built. Generic
//! passes do not match on formats; they use [`InstData::for_each_operand`]
//! and friends.

use crate::{
    Block, DataRef, FuncRef, InlineAsm, Intrinsic, MemoryEffects, MemoryFlags, SigRef, StackSlot,
    Type, Value, VectorBinaryOp,
};

enum Effects<'a> {
    Pure,
    Vector,
    Pinned,
    Terminator,
    Trap,
    Fence,
    Barrier,
    BarrierTerminator,
    Variadic,
    Binary(&'a BinaryOp),
    Convert(&'a ConvertOp),
    Load(&'a MemoryFlags),
    Store(&'a MemoryFlags),
    InlineAsm(&'a InlineAsm),
    Intrinsic(&'a Intrinsic),
}

// Use the declaration's field order for operand traversal. A field role marks a
// value, a list of values, or an edge whose arguments are operands.
// Each format declares its effects or the field that determines them.
macro_rules! instruction_formats {
    (
        $(
            $(#[$variant_doc:meta])*
            $ownership:ident $variant:ident : $effect:ident $(($effect_input:ident))? $({
                $($(#[$field_doc:meta])* $field:ident: $ty:ty $(=> $role:ident)?,)*
            })?,
        )+
    ) => {
        #[derive(PartialEq, Eq, Hash, Debug)]
        pub enum InstData {
            $(
                $(#[$variant_doc])*
                $variant $({$($(#[$field_doc])* $field: $ty,)*})?,
            )+
        }

        const _: () = {
            const fn require_copy<T: Copy>() {}
            $(instruction_formats!(@check_copy require_copy $ownership $($($ty),*)?);)+
        };

        impl Clone for InstData {
            #[inline]
            fn clone(&self) -> Self {
                match self {
                    $(
                        Self::$variant $({
                            $($field: instruction_formats!(@clone_bind $ownership $field),)*
                        })? => instruction_formats!(@clone $ownership self $variant $({$($field),*})?),
                    )+
                }
            }
        }

        impl InstData {
            #[inline]
            fn effects(&self) -> Effects<'_> {
                match self {
                    $(Self::$variant { $($effect_input,)? .. } => Effects::$effect $(($effect_input))?,)+
                }
            }

            /// Visits every value operand, including block-call arguments.
            pub fn for_each_operand(&self, mut f: impl FnMut(Value)) {
                let mut visit = |value: &Value| f(*value);
                instruction_formats!(@walk self, visit, iter;
                    $($variant $({$($field $(=> $role)?,)*})?,)+
                );
            }

            pub fn for_each_operand_mut(&mut self, mut f: impl FnMut(&mut Value)) {
                instruction_formats!(@walk self, f, iter_mut;
                    $($variant $({$($field $(=> $role)?,)*})?,)+
                );
            }
        }
    };
    (@check_copy $check:ident owned $($ty:ty),*) => {};
    (@check_copy $check:ident copy $($ty:ty),*) => { $($check::<$ty>();)* };
    (@clone_bind copy $field:ident) => { _ };
    (@clone_bind owned $field:ident) => { $field };
    (@clone copy $this:ident $variant:ident $({$($field:ident),*})?) => {
        // SAFETY: the declaration checks that every field of this variant is Copy.
        unsafe { std::ptr::read($this) }
    };
    (@clone owned $this:ident $variant:ident {$($field:ident),*}) => {
        Self::$variant { $($field: Clone::clone($field)),* }
    };
    (@walk $inst:expr, $visit:ident, $iter:ident;
        $($variant:ident $({$($field:ident $(=> $role:ident)?,)*})?,)+) => {
        match $inst {
            $(
                Self::$variant $({
                    $($field: instruction_formats!(@visit_bind $field $(=> $role)?),)*
                })? => { $($(instruction_formats!(@field $visit, $iter, $field $(=> $role)?);)*)? },
            )+
        }
    };
    (@visit_bind $field:ident) => { _ };
    (@visit_bind $field:ident => $role:ident) => { $field };
    (@field $visit:ident, $iter:ident, $field:ident) => {};
    (@field $visit:ident, $iter:ident, $field:ident => value) => { $visit($field) };
    (@field $visit:ident, $iter:ident, $field:ident => values) => {
        $field.$iter().for_each(&mut $visit)
    };
    (@field $visit:ident, $iter:ident, $field:ident => edge) => {
        $field.args.$iter().for_each(&mut $visit)
    };
    (@field $visit:ident, $iter:ident, $field:ident => edges) => {
        $field.$iter().flat_map(|edge| edge.args.$iter()).for_each(&mut $visit)
    };
}

instruction_formats! {
    /// Integer constant. `imm` holds the value sign-extended from `ty`'s
    /// width ([`Type::canonical_imm`]), so `iconst.i8 255` is stored as -1;
    /// the verifier rejects any other form. Build one with
    /// [`InstData::iconst`] to get the canonical form.
    copy Iconst: Pure {
        ty: Type,
        imm: i64,
    },
    /// Float constant, as the bits of `ty` (`f32` uses the low 32), so the
    /// instruction stays hashable and NaN payloads survive.
    copy Fconst: Pure {
        ty: Type,
        bits: u64,
    },
    /// Raw x87 extended payload, without the six bytes of ABI padding.
    copy F80const: Pure {
        significand: u64,
        sign_exp: u16,
    },
    copy Unary: Pure {
        op: UnaryOp,
        arg: Value => value,
    },
    copy Binary: Binary(op) {
        op: BinaryOp,
        args: [Value; 2] => values,
    },
    /// Broadcast one scalar into every lane of `ty`.
    copy VectorSplat: Vector {
        ty: Type,
        arg: Value => value,
    },
    copy VectorUnary: Vector {
        op: UnaryOp,
        arg: Value => value,
    },
    /// Explicit ARM semantics with observable FPCR/FPSR effects. Pinned barrier.
    owned Neon: Barrier {
        op: crate::NeonIntrinsic,
        ty: Type,
        args: Vec<Value> => values,
    },
    copy VectorReduce: Vector {
        op: crate::VectorReduceOp,
        arg: Value => value,
    },
    copy VectorBinary: Vector {
        op: VectorBinaryOp,
        args: [Value; 2] => values,
    },
    /// Extract a scalar lane. Index is a checked compile-time immediate.
    copy VectorExtract: Vector {
        arg: Value => value,
        lane: u8,
    },
    /// Replace one lane; args are (vector, scalar).
    copy VectorInsert: Vector {
        args: [Value; 2] => values,
        lane: u8,
    },
    /// Concatenate two equal-shaped vectors, then choose one source lane per
    /// output lane. Every index must be in 0..2*lane_count; no undef lanes.
    owned VectorShuffle: Vector {
        args: [Value; 2] => values,
        lanes: Vec<u8>,
    },
    /// Comparison masks contain all ones for true, zero for false per lane.
    copy VectorIcmp: Vector {
        cond: IntCC,
        args: [Value; 2] => values,
    },
    copy VectorFcmp: Vector {
        cond: FloatCC,
        args: [Value; 2] => values,
    },
    /// Select an entire lane from `args[1]` if its integer mask lane is nonzero,
    /// otherwise `args[2]`. Mask has the same lane count and width as the arms.
    copy VectorSelect: Vector {
        args: [Value; 3] => values,
    },
    /// Integer arithmetic that also reports overflow: the wrapped result,
    /// and an `i8` that is 1 if the exact result does not fit the type
    /// (taken as unsigned or signed, by the operation).
    copy Overflow: Pure {
        op: OverflowOp,
        args: [Value; 2] => values,
    },
    /// `args[0] * args[1] + args[2]` with a single rounding.
    copy Fma: Pure {
        args: [Value; 3] => values,
    },
    /// `args[1]` if `args[0]` is non-zero, else `args[2]`. Does not branch.
    copy Select: Pure {
        args: [Value; 3] => values,
    },
    /// Conversion between types: integer widths, pointers and integers,
    /// floats and integers.
    copy Convert: Convert(op) {
        op: ConvertOp,
        ty: Type,
        arg: Value => value,
    },
    /// Produces `i8` 0 or 1.
    copy Icmp: Pure {
        cond: IntCC,
        args: [Value; 2] => values,
    },
    /// Produces `i8` 0 or 1.
    copy Fcmp: Pure {
        cond: FloatCC,
        args: [Value; 2] => values,
    },
    copy Load: Load(flags) {
        flags: MemoryFlags,
        ty: Type,
        addr: Value => value,
    },
    copy Store: Store(flags) {
        flags: MemoryFlags,
        value: Value => value,
        addr: Value => value,
    },
    /// Atomic accesses, each to naturally aligned memory, ordered as C11's
    /// `memory_order`s. Integers up to `i64` and `ptr`.
    copy AtomicLoad: Barrier {
        ty: Type,
        ordering: Ordering,
        addr: Value => value,
    },
    copy AtomicStore: Barrier {
        ordering: Ordering,
        value: Value => value,
        addr: Value => value,
    },
    /// Applies `op` to the memory at `args[0]` with `args[1]`, and gives
    /// the old value.
    copy AtomicRmw: Barrier {
        op: RmwOp,
        ordering: Ordering,
        args: [Value; 2] => values,
    },
    /// Compare and swap: if the memory at `args[0]` holds `args[1]`,
    /// replaces it with `args[2]`. Gives the old value and an `i8` flag, 1 if
    /// it stored. `success` orders the access when it stores and `failure`
    /// when it does not. A weak one may fail while the memory holds
    /// `args[1]`.
    copy AtomicCas: Barrier {
        success: Ordering,
        failure: Ordering,
        weak: bool,
        args: [Value; 3] => values,
    },
    copy Fence: Fence {
        ordering: Ordering,
    },
    /// Reads the next variadic argument, of type `ty` (`i32`, `i64`, `ptr`
    /// or `f64`; AArch64 Linux also supports `i128`), from the `va_list` at `list`, and advances it.
    copy VaArg: Variadic {
        ty: Type,
        list: Value => value,
        /// Explicit producer of this va_list; never inferred from the host.
        x86_vector_abi: Option<crate::X86VectorAbi>,
    },
    /// Materializes the next aggregate in an independent private frame home,
    /// returning its address. Overflow transport reads exactly layout.size() bytes.
    /// Register transport reads occupied ABI eightbytes at their object offsets;
    /// padding-only NO_CLASS eightbytes have no source and remain unspecified.
    /// Reads finish before advancing the va_list. The snapshot is writable and
    /// distinct from the register save area, overflow area, and other homes.
    /// The home is an explicit stack slot in this function activation. Re-executing
    /// this instruction, or a clone sharing its home, overwrites that storage;
    /// a pointer carried through a phi still aliases it. To retain an earlier
    /// value across re-execution, copy the object to explicit storage first.
    /// The address is valid until function return; contents are mutable.
    /// As a memory-access precondition, [home, home + layout.size()) must be
    /// disjoint from the va_list object and every register-save/overflow byte
    /// read by this extraction. Unknown external pointers carry this contract;
    /// the verifier rejects provable list/home overlap. Different extractions
    /// may intentionally share a home (for example, clones after loop rotation).
    owned AggregateVaArg: Variadic {
        layout: crate::Layout,
        list: Value => value,
        /// Explicit activation-local storage identity. Cloning an instruction
        /// preserves it; inlining remaps it like every other stack slot.
        home: StackSlot,
        x86_vector_abi: Option<crate::X86VectorAbi>,
    },
    /// Calls a function; results follow its signature.
    owned Call: Barrier {
        func: FuncRef,
        args: crate::CallArgs => values,
    },
    /// Calls the function at address `callee`, which must have signature
    /// `sig`.
    owned CallIndirect: Barrier {
        sig: SigRef,
        callee: Value => value,
        args: crate::CallArgs => values,
    },
    /// A call-like operation with known meaning; see [`Intrinsic`].
    owned Intrinsic: Intrinsic(id) {
        id: Intrinsic,
        args: Vec<Value> => values,
    },
    /// Owned full-width FLAGS raw CFG under the explicit terminal external
    /// monitor contract. Inputs are I64 images captured before ownership; all
    /// results are I64 observations published after normal image reapplication.
    /// Faults/traps produce no result, restoration, unwind or resumable ABI edge.
    owned X86RflagsRegion: Barrier {
        plan: Box<crate::rflags_region::Plan>,
        args: Vec<Value> => values,
    },
    /// Inline assembly: one result per output, one argument per input; see
    /// [`InlineAsm`]. Pinned and never removed, as the template may do
    /// anything.
    owned InlineAsm: InlineAsm(asm) {
        asm: Box<InlineAsm>,
        args: Vec<Value> => values,
    },
    /// Address of a stack slot.
    copy StackAddr: Pure {
        slot: StackSlot,
    },
    /// Address of a function or data object.
    copy SymbolAddr: Pure {
        symbol: Symbol,
    },
    owned Jump: Terminator {
        dest: BlockCall => edge,
    },
    /// Branch to `dests[0]` if `cond` is non-zero, else to `dests[1]`.
    owned Brif: Terminator {
        cond: Value => value,
        /// Boxed, like `invoke`'s, to keep [`InstData`] at 48 bytes.
        dests: Box<[BlockCall; 2]> => edges,
    },
    /// Branch to `dests[i + 1]` if `arg` equals `cases[i]`, else to
    /// `dests[0]`. Case values are bit patterns of `arg`'s type, written
    /// signed or unsigned, and distinct.
    owned Switch: Terminator {
        arg: Value => value,
        dests: Vec<BlockCall> => edges,
        /// Boxed to keep [`InstData`] at 48 bytes.
        cases: Box<Vec<i64>>,
    },
    owned Return: Terminator {
        args: Vec<Value> => values,
    },
    /// Calls a function and returns what it returns, in place of this
    /// function's frame: a guaranteed tail call. Its signature returns what
    /// this function's does.
    owned ReturnCall: BarrierTerminator {
        func: FuncRef,
        args: crate::CallArgs => values,
    },
    /// Calls a function that may throw: on return, continues to `dests[0]`
    /// with the results defined; on an exception, to the landing pad
    /// `dests[1]`. Either destination can take arguments, which are read
    /// when the call ends. Only `dests[0]` can take a result of this
    /// invoke. Needs a function with a personality.
    owned Invoke: BarrierTerminator {
        func: FuncRef,
        args: crate::CallArgs => values,
        dests: Box<[BlockCall; 2]> => edges,
    },
    /// The first instruction of a block an `invoke` unwinds to: gives the
    /// exception object (`ptr`) and the selector (`i32`), which says which
    /// clause matched: a catch clause's `eh_typeid`, or 0 for `cleanup`.
    owned LandingPad: Pinned {
        clauses: Vec<Clause>,
    },
    /// The selector a landing pad gives when `typeinfo`'s catch clause
    /// matches.
    copy EhTypeid: Pure {
        typeinfo: DataRef,
    },
    /// [`InstData::ReturnCall`] through a pointer.
    owned ReturnCallIndirect: BarrierTerminator {
        sig: SigRef,
        callee: Value => value,
        args: crate::CallArgs => values,
    },
    /// Stops the program. A terminator, since nothing after it runs.
    copy Trap: Trap,
}

// One per instruction ever created; see `InstNode`.
const _: () = assert!(std::mem::size_of::<InstData>() == 48);

/// Formats an `fconst` operand: the shortest decimal that reads back as the
/// same value, or the raw bits in hex for NaN, whose payload decimal cannot
/// show.
pub(crate) fn float_text(ty: Type, bits: u64) -> String {
    match ty {
        Type::F32 => {
            let x = f32::from_bits(bits as u32);
            // Bits above 32 are invalid; show them rather than drop them.
            if x.is_nan() || bits > u64::from(u32::MAX) {
                format!("{bits:#010x}")
            } else {
                format!("{x:?}")
            }
        }
        _ => {
            let x = f64::from_bits(bits);
            if x.is_nan() {
                format!("{bits:#018x}")
            } else {
                format!("{x:?}")
            }
        }
    }
}

/// A linker symbol an instruction refers to, through one of the function's
/// tables.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub enum Symbol {
    Func(FuncRef),
    Data(DataRef),
}

/// A branch target together with the arguments for its block parameters.
#[derive(Clone, Debug)]
pub struct BlockCall {
    pub block: Block,
    pub args: Vec<Value>,
    /// The source expects the branch to rarely take this edge. A hint for
    /// block placement: two calls that differ only here are equal.
    pub cold: bool,
}

impl PartialEq for BlockCall {
    fn eq(&self, other: &Self) -> bool {
        self.block == other.block && self.args == other.args
    }
}

impl Eq for BlockCall {}

impl std::hash::Hash for BlockCall {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.block.hash(state);
        self.args.hash(state);
    }
}

text_enum! {
    #[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
    pub enum BinaryOp {
        Iadd => "iadd",
        Isub => "isub",
        Imul => "imul",
        Udiv => "udiv",
        Sdiv => "sdiv",
        Urem => "urem",
        Srem => "srem",
        And => "and",
        Or => "or",
        Xor => "xor",
        Shl => "shl",
        Ushr => "ushr",
        Sshr => "sshr",
        /// Rotates; the amount is taken modulo the bit width, like shifts.
        Rotl => "rotl",
        Rotr => "rotr",
        /// High half of the double-width product.
        Umulhi => "umulhi",
        Smulhi => "smulhi",
        /// `ptr + i64` byte offset.
        Ptradd => "ptradd",
        /// Float arithmetic, IEEE 754 with round-to-nearest-even.
        Fadd => "fadd",
        Fsub => "fsub",
        Fmul => "fmul",
        Fdiv => "fdiv",
        /// IEEE 754-2019 `minimum`/`maximum`: a NaN operand gives NaN, and
        /// -0 is less than +0.
        Fmin => "fmin",
        Fmax => "fmax",
        /// The magnitude of `args[0]` with the sign of `args[1]`.
        Fcopysign => "fcopysign",
    }
}
/// A landing pad clause: what kind of exception it lands for. The
/// personality tries them in order.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub enum Clause {
    /// Exceptions matching a type, by its typeinfo object; `None` matches
    /// any exception.
    Catch(Option<DataRef>),
    /// Any exception, to run cleanups and resume unwinding. Only last.
    Cleanup,
}

text_enum! {
    /// The memory ordering of an atomic operation, as in C11.
    #[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
    pub enum Ordering {
        Relaxed => "relaxed",
        Acquire => "acquire",
        Release => "release",
        AcqRel => "acq_rel",
        SeqCst => "seq_cst",
    }
}
impl Ordering {
    /// One ordering for a compare-and-swap's two: the weakest that is at
    /// least as strong as either, as LLVM merges them. A lowering whose
    /// failure path runs only the load uses this for both paths.
    pub fn merge(success: Ordering, failure: Ordering) -> Ordering {
        use Ordering::*;
        if success == SeqCst || failure == SeqCst {
            return SeqCst;
        }
        let acquires = matches!(success, Acquire | AcqRel) || failure == Acquire;
        let releases = matches!(success, Release | AcqRel);
        match (acquires, releases) {
            (true, true) => AcqRel,
            (true, false) => Acquire,
            (false, true) => Release,
            (false, false) => Relaxed,
        }
    }

    /// The strongest failure ordering C allows with this success ordering:
    /// the success ordering without its release half.
    pub fn cas_failure(self) -> Ordering {
        match self {
            Ordering::Release => Ordering::Relaxed,
            Ordering::AcqRel => Ordering::Acquire,
            other => other,
        }
    }
}

text_enum! {
    /// The operation of an `atomic_rmw`.
    #[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
    pub enum RmwOp {
        Add => "add",
        Sub => "sub",
        And => "and",
        Or => "or",
        Xor => "xor",
        /// Stores the operand.
        Xchg => "xchg",
        Umin => "umin",
        Umax => "umax",
        Smin => "smin",
        Smax => "smax",
    }
}
text_enum! {
    #[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
    pub enum OverflowOp {
        Uadd => "uadd_overflow",
        Sadd => "sadd_overflow",
        Usub => "usub_overflow",
        Ssub => "ssub_overflow",
        Umul => "umul_overflow",
        Smul => "smul_overflow",
    }
}
text_enum! {
    #[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
    pub enum UnaryOp {
        Ineg => "ineg",
        Bnot => "bnot",
        /// Leading zeros; the bit width for 0.
        Clz => "clz",
        /// Trailing zeros; the bit width for 0.
        Ctz => "ctz",
        Popcnt => "popcnt",
        /// Byte swap. Needs at least `i16`.
        Bswap => "bswap",
        Fneg => "fneg",
        Fabs => "fabs",
        Fsqrt => "fsqrt",
        /// Rounding to an integral float: up, down, toward zero, and to the
        /// nearest with ties to even.
        Fceil => "fceil",
        Ffloor => "ffloor",
        Ftrunc => "ftrunc",
        Fnearest => "fnearest",
    }
}
text_enum! {
    #[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
    pub enum ConvertOp {
        /// Extend the lowest destination-lane-count integer lanes of a 128-bit
        /// vector into wider integer lanes. Upper source lanes are ignored.
        /// Unlike scalar sext/uext, the result always remains 128 bits.
        SwidenLow => "swiden_low",
        UwidenLow => "uwiden_low",
        /// Extend the highest destination-lane-count input lanes.
        SwidenHigh => "swiden_high",
        UwidenHigh => "uwiden_high",
        /// Truncate every input lane into the low output lanes; remaining lanes zero.
        NarrowLow => "narrow_low",
        /// Add adjacent signed/unsigned input lanes in double-width output lanes.
        SpairwiseAddLong => "spairwise_add_long",
        UpairwiseAddLong => "upairwise_add_long",
        /// Clamp each input lane to the signed/unsigned destination range, then
        /// narrow into low lanes, with all remaining lanes zero. No FPSR.QC effect.
        SnarrowSatLow => "snarrow_sat_low",
        UnarrowSatLow => "unarrow_sat_low",
        SunarrowSatLow => "sunarrow_sat_low",
        Sext => "sext",
        Uext => "uext",
        Trunc => "trunc",
        /// `ptr` to `i64`: the address as a number.
        PtrToInt => "ptrtoint",
        /// `i64` to `ptr`.
        IntToPtr => "inttoptr",
        /// `f32` to `f64`, exactly.
        Fpext => "fpext",
        /// `f64` to `f32`, rounding to nearest.
        Fptrunc => "fptrunc",
        /// Float to `i32`/`i64`, rounding toward zero. Out-of-range values
        /// saturate and NaN gives 0, as on aarch64 (and Rust's `as`).
        Fptosi => "fptosi",
        Fptoui => "fptoui",
        /// Integer to float, rounding to nearest.
        Sitofp => "sitofp",
        Uitofp => "uitofp",
        /// Reinterprets equal-size bits between vectors (or vector/i128),
        /// or between a scalar integer and float.
        Bitcast => "bitcast",
    }
}
text_enum! {
    #[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
    pub enum IntCC {
        Eq => "eq",
        Ne => "ne",
        Slt => "slt",
        Sle => "sle",
        Sgt => "sgt",
        Sge => "sge",
        Ult => "ult",
        Ule => "ule",
        Ugt => "ugt",
        Uge => "uge",
    }
}

impl IntCC {
    /// The predicate for comparing the same operands in the opposite order.
    pub const fn swapped(self) -> Self {
        match self {
            Self::Eq | Self::Ne => self,
            Self::Slt => Self::Sgt,
            Self::Sle => Self::Sge,
            Self::Sgt => Self::Slt,
            Self::Sge => Self::Sle,
            Self::Ult => Self::Ugt,
            Self::Ule => Self::Uge,
            Self::Ugt => Self::Ult,
            Self::Uge => Self::Ule,
        }
    }

    /// The predicate that is true exactly when this predicate is false.
    pub const fn inverted(self) -> Self {
        match self {
            Self::Eq => Self::Ne,
            Self::Ne => Self::Eq,
            Self::Slt => Self::Sge,
            Self::Sle => Self::Sgt,
            Self::Sgt => Self::Sle,
            Self::Sge => Self::Slt,
            Self::Ult => Self::Uge,
            Self::Ule => Self::Ugt,
            Self::Ugt => Self::Ule,
            Self::Uge => Self::Ult,
        }
    }
}

text_enum! {
    /// Float comparisons. All but `ne` and `uno` are false if either operand is
    /// NaN; `ne` is true then, like C's `!=`.
    #[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
    pub enum FloatCC {
        Eq => "eq",
        Ne => "ne",
        Lt => "lt",
        Le => "le",
        Gt => "gt",
        Ge => "ge",
        /// Neither operand is NaN.
        Ord => "ord",
        /// At least one operand is NaN.
        Uno => "uno",
    }
}
impl BinaryOp {
    #[inline]
    pub fn is_float(self) -> bool {
        matches!(
            self,
            BinaryOp::Fadd
                | BinaryOp::Fsub
                | BinaryOp::Fmul
                | BinaryOp::Fdiv
                | BinaryOp::Fmin
                | BinaryOp::Fmax
                | BinaryOp::Fcopysign
        )
    }

    /// Division and remainder trap on a zero divisor (and `sdiv` on overflow).
    #[inline]
    pub fn can_trap(self) -> bool {
        matches!(
            self,
            BinaryOp::Udiv | BinaryOp::Sdiv | BinaryOp::Urem | BinaryOp::Srem
        )
    }
}

impl UnaryOp {
    #[inline]
    pub fn is_float(self) -> bool {
        matches!(
            self,
            UnaryOp::Fneg
                | UnaryOp::Fabs
                | UnaryOp::Fsqrt
                | UnaryOp::Fceil
                | UnaryOp::Ffloor
                | UnaryOp::Ftrunc
                | UnaryOp::Fnearest
        )
    }
}

/// A call instruction's target declaration or indirect signature.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum CallTarget {
    Direct(FuncRef),
    Indirect(SigRef),
}

/// High-level semantic classification of an instruction for cloning, inlining,
/// and region-outlining eligibility.
///
/// Exhaustive over all [`InstData`] variants so any newly added instruction
/// format must be explicitly classified here instead of slipping past a
/// wildcard `_ =>` arm.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum InstCloneClass<'a> {
    /// Ordinary value, memory, vector, address, or intra-function control flow.
    Ordinary,
    /// Direct non-tail, non-throwing call.
    DirectCall(FuncRef),
    /// Indirect non-tail call.
    IndirectCall(SigRef),
    /// Guaranteed tail call (`return_call`, `return_call_indirect`).
    TailCall,
    /// Throwing call (`invoke`).
    Invoke,
    /// Exception-handling instruction (`landingpad`, `eh_typeid`).
    Exception,
    /// Variadic argument extraction (`va_arg`, `va_arg_aggregate`).
    VaArg,
    /// Owned x86 RFLAGS region.
    X86RflagsRegion,
    /// Compiler or target intrinsic.
    Intrinsic(Intrinsic),
    /// Inline assembly.
    InlineAsm(&'a InlineAsm),
}

impl InstData {
    /// An `iconst` of `ty` holding `imm` in canonical form: `imm` is taken
    /// as bits of `ty` and sign-extended.
    #[inline]
    pub fn iconst(ty: Type, imm: i64) -> Self {
        Self::Iconst {
            ty,
            imm: ty.canonical_imm(imm),
        }
    }

    /// A compile-time object-lifetime boundary with no machine operand uses.
    #[inline]
    pub fn is_lifetime_marker(&self) -> bool {
        matches!(
            self,
            Self::Intrinsic {
                id: Intrinsic::LifetimeStart | Intrinsic::LifetimeEnd,
                ..
            }
        )
    }

    /// Whether this instruction can produce a pointer into the current
    /// activation's stack frame.
    ///
    /// Exhaustive over all [`InstData`] variants.
    #[inline]
    pub fn produces_frame_pointer(&self) -> bool {
        match self {
            Self::StackAddr { .. } | Self::AggregateVaArg { .. } => true,
            Self::Intrinsic { id, .. } => matches!(
                id,
                Intrinsic::StackAlloc | Intrinsic::StackSave | Intrinsic::FrameAddress
            ),
            Self::Iconst { .. }
            | Self::Fconst { .. }
            | Self::F80const { .. }
            | Self::Unary { .. }
            | Self::Binary { .. }
            | Self::VectorSplat { .. }
            | Self::VectorUnary { .. }
            | Self::Neon { .. }
            | Self::VectorReduce { .. }
            | Self::VectorBinary { .. }
            | Self::VectorExtract { .. }
            | Self::VectorInsert { .. }
            | Self::VectorShuffle { .. }
            | Self::VectorIcmp { .. }
            | Self::VectorFcmp { .. }
            | Self::VectorSelect { .. }
            | Self::Overflow { .. }
            | Self::Fma { .. }
            | Self::Select { .. }
            | Self::Convert { .. }
            | Self::Icmp { .. }
            | Self::Fcmp { .. }
            | Self::Load { .. }
            | Self::Store { .. }
            | Self::AtomicLoad { .. }
            | Self::AtomicStore { .. }
            | Self::AtomicRmw { .. }
            | Self::AtomicCas { .. }
            | Self::Fence { .. }
            | Self::VaArg { .. }
            | Self::Call { .. }
            | Self::CallIndirect { .. }
            | Self::X86RflagsRegion { .. }
            | Self::InlineAsm { .. }
            | Self::SymbolAddr { .. }
            | Self::Jump { .. }
            | Self::Brif { .. }
            | Self::Switch { .. }
            | Self::Return { .. }
            | Self::ReturnCall { .. }
            | Self::Invoke { .. }
            | Self::LandingPad { .. }
            | Self::EhTypeid { .. }
            | Self::ReturnCallIndirect { .. }
            | Self::Trap => false,
        }
    }

    /// Whether this instruction may expose, read, mutate, or depend on the
    /// current activation's stack frame or unwind state (excluding call
    /// `returns_twice` checks, which depend on the callee signature).
    ///
    /// Exhaustive over all [`InstData`] variants.
    #[inline]
    pub fn may_observe_caller_frame(&self) -> bool {
        match self {
            Self::StackAddr { .. }
            | Self::AggregateVaArg { .. }
            | Self::InlineAsm { .. }
            | Self::X86RflagsRegion { .. }
            | Self::Invoke { .. }
            | Self::LandingPad { .. }
            | Self::EhTypeid { .. } => true,
            Self::Intrinsic { id, .. } => matches!(
                id,
                Intrinsic::VaStart
                    | Intrinsic::StackAlloc
                    | Intrinsic::StackSave
                    | Intrinsic::StackRestore
                    | Intrinsic::FrameAddress
            ),
            Self::Iconst { .. }
            | Self::Fconst { .. }
            | Self::F80const { .. }
            | Self::Unary { .. }
            | Self::Binary { .. }
            | Self::VectorSplat { .. }
            | Self::VectorUnary { .. }
            | Self::Neon { .. }
            | Self::VectorReduce { .. }
            | Self::VectorBinary { .. }
            | Self::VectorExtract { .. }
            | Self::VectorInsert { .. }
            | Self::VectorShuffle { .. }
            | Self::VectorIcmp { .. }
            | Self::VectorFcmp { .. }
            | Self::VectorSelect { .. }
            | Self::Overflow { .. }
            | Self::Fma { .. }
            | Self::Select { .. }
            | Self::Convert { .. }
            | Self::Icmp { .. }
            | Self::Fcmp { .. }
            | Self::Load { .. }
            | Self::Store { .. }
            | Self::AtomicLoad { .. }
            | Self::AtomicStore { .. }
            | Self::AtomicRmw { .. }
            | Self::AtomicCas { .. }
            | Self::Fence { .. }
            | Self::VaArg { .. }
            | Self::Call { .. }
            | Self::CallIndirect { .. }
            | Self::SymbolAddr { .. }
            | Self::Jump { .. }
            | Self::Brif { .. }
            | Self::Switch { .. }
            | Self::Return { .. }
            | Self::ReturnCall { .. }
            | Self::ReturnCallIndirect { .. }
            | Self::Trap => false,
        }
    }

    /// Whether this instruction carries an explicit x86 vector ABI tag.
    ///
    /// Exhaustive over all [`InstData`] variants.
    #[inline]
    pub fn x86_vector_abi_op(&self) -> bool {
        match self {
            Self::VaArg { x86_vector_abi, .. } | Self::AggregateVaArg { x86_vector_abi, .. } => {
                x86_vector_abi.is_some()
            }
            Self::Iconst { .. }
            | Self::Fconst { .. }
            | Self::F80const { .. }
            | Self::Unary { .. }
            | Self::Binary { .. }
            | Self::VectorSplat { .. }
            | Self::VectorUnary { .. }
            | Self::Neon { .. }
            | Self::VectorReduce { .. }
            | Self::VectorBinary { .. }
            | Self::VectorExtract { .. }
            | Self::VectorInsert { .. }
            | Self::VectorShuffle { .. }
            | Self::VectorIcmp { .. }
            | Self::VectorFcmp { .. }
            | Self::VectorSelect { .. }
            | Self::Overflow { .. }
            | Self::Fma { .. }
            | Self::Select { .. }
            | Self::Convert { .. }
            | Self::Icmp { .. }
            | Self::Fcmp { .. }
            | Self::Load { .. }
            | Self::Store { .. }
            | Self::AtomicLoad { .. }
            | Self::AtomicStore { .. }
            | Self::AtomicRmw { .. }
            | Self::AtomicCas { .. }
            | Self::Fence { .. }
            | Self::Call { .. }
            | Self::CallIndirect { .. }
            | Self::Intrinsic { .. }
            | Self::X86RflagsRegion { .. }
            | Self::InlineAsm { .. }
            | Self::StackAddr { .. }
            | Self::SymbolAddr { .. }
            | Self::Jump { .. }
            | Self::Brif { .. }
            | Self::Switch { .. }
            | Self::Return { .. }
            | Self::ReturnCall { .. }
            | Self::Invoke { .. }
            | Self::LandingPad { .. }
            | Self::EhTypeid { .. }
            | Self::ReturnCallIndirect { .. }
            | Self::Trap => false,
        }
    }

    /// The direct or indirect call target of any call-form instruction.
    ///
    /// Exhaustive over all [`InstData`] variants.
    #[inline]
    pub fn call_target(&self) -> Option<CallTarget> {
        match self {
            Self::Call { func, .. } | Self::ReturnCall { func, .. } | Self::Invoke { func, .. } => {
                Some(CallTarget::Direct(*func))
            }
            Self::CallIndirect { sig, .. } | Self::ReturnCallIndirect { sig, .. } => {
                Some(CallTarget::Indirect(*sig))
            }
            Self::Iconst { .. }
            | Self::Fconst { .. }
            | Self::F80const { .. }
            | Self::Unary { .. }
            | Self::Binary { .. }
            | Self::VectorSplat { .. }
            | Self::VectorUnary { .. }
            | Self::Neon { .. }
            | Self::VectorReduce { .. }
            | Self::VectorBinary { .. }
            | Self::VectorExtract { .. }
            | Self::VectorInsert { .. }
            | Self::VectorShuffle { .. }
            | Self::VectorIcmp { .. }
            | Self::VectorFcmp { .. }
            | Self::VectorSelect { .. }
            | Self::Overflow { .. }
            | Self::Fma { .. }
            | Self::Select { .. }
            | Self::Convert { .. }
            | Self::Icmp { .. }
            | Self::Fcmp { .. }
            | Self::Load { .. }
            | Self::Store { .. }
            | Self::AtomicLoad { .. }
            | Self::AtomicStore { .. }
            | Self::AtomicRmw { .. }
            | Self::AtomicCas { .. }
            | Self::Fence { .. }
            | Self::VaArg { .. }
            | Self::AggregateVaArg { .. }
            | Self::Intrinsic { .. }
            | Self::X86RflagsRegion { .. }
            | Self::InlineAsm { .. }
            | Self::StackAddr { .. }
            | Self::SymbolAddr { .. }
            | Self::Jump { .. }
            | Self::Brif { .. }
            | Self::Switch { .. }
            | Self::Return { .. }
            | Self::LandingPad { .. }
            | Self::EhTypeid { .. }
            | Self::Trap => None,
        }
    }

    /// Exhaustive semantic classification for cloning and inlining eligibility.
    #[inline]
    pub fn clone_class(&self) -> InstCloneClass<'_> {
        match self {
            Self::Call { func, .. } => InstCloneClass::DirectCall(*func),
            Self::CallIndirect { sig, .. } => InstCloneClass::IndirectCall(*sig),
            Self::ReturnCall { .. } | Self::ReturnCallIndirect { .. } => InstCloneClass::TailCall,
            Self::Invoke { .. } => InstCloneClass::Invoke,
            Self::LandingPad { .. } | Self::EhTypeid { .. } => InstCloneClass::Exception,
            Self::VaArg { .. } | Self::AggregateVaArg { .. } => InstCloneClass::VaArg,
            Self::X86RflagsRegion { .. } => InstCloneClass::X86RflagsRegion,
            Self::Intrinsic { id, .. } => InstCloneClass::Intrinsic(*id),
            Self::InlineAsm { asm, .. } => InstCloneClass::InlineAsm(asm),
            Self::Iconst { .. }
            | Self::Fconst { .. }
            | Self::F80const { .. }
            | Self::Unary { .. }
            | Self::Binary { .. }
            | Self::VectorSplat { .. }
            | Self::VectorUnary { .. }
            | Self::Neon { .. }
            | Self::VectorReduce { .. }
            | Self::VectorBinary { .. }
            | Self::VectorExtract { .. }
            | Self::VectorInsert { .. }
            | Self::VectorShuffle { .. }
            | Self::VectorIcmp { .. }
            | Self::VectorFcmp { .. }
            | Self::VectorSelect { .. }
            | Self::Overflow { .. }
            | Self::Fma { .. }
            | Self::Select { .. }
            | Self::Convert { .. }
            | Self::Icmp { .. }
            | Self::Fcmp { .. }
            | Self::Load { .. }
            | Self::Store { .. }
            | Self::AtomicLoad { .. }
            | Self::AtomicStore { .. }
            | Self::AtomicRmw { .. }
            | Self::AtomicCas { .. }
            | Self::Fence { .. }
            | Self::StackAddr { .. }
            | Self::SymbolAddr { .. }
            | Self::Jump { .. }
            | Self::Brif { .. }
            | Self::Switch { .. }
            | Self::Return { .. }
            | Self::Trap => InstCloneClass::Ordinary,
        }
    }

    /// Whether this instruction cannot trap, write memory, act as a memory
    /// barrier, or transfer control.
    ///
    /// Covers every effect category generated from [`InstData`].
    #[inline]
    pub fn is_readonly_non_trapping(&self) -> bool {
        match self.effects() {
            Effects::Pure | Effects::Vector | Effects::Convert(_) => true,
            Effects::Binary(op) => !op.can_trap(),
            Effects::Load(flags) => !flags.volatile && flags.notrap,
            Effects::Intrinsic(id) => !id.may_trap() && !id.memory_effects().may_write(),
            Effects::Pinned
            | Effects::Terminator
            | Effects::Trap
            | Effects::Fence
            | Effects::Barrier
            | Effects::BarrierTerminator
            | Effects::Variadic
            | Effects::Store(_)
            | Effects::InlineAsm(_) => false,
        }
    }

    #[inline]
    pub fn is_vector_instruction(&self) -> bool {
        match self.effects() {
            Effects::Vector => true,
            Effects::Convert(op) => matches!(
                op,
                ConvertOp::SwidenLow
                    | ConvertOp::UwidenLow
                    | ConvertOp::SwidenHigh
                    | ConvertOp::UwidenHigh
                    | ConvertOp::NarrowLow
                    | ConvertOp::SpairwiseAddLong
                    | ConvertOp::UpairwiseAddLong
                    | ConvertOp::SnarrowSatLow
                    | ConvertOp::UnarrowSatLow
                    | ConvertOp::SunarrowSatLow
            ),
            Effects::Pure
            | Effects::Pinned
            | Effects::Terminator
            | Effects::Trap
            | Effects::Fence
            | Effects::Barrier
            | Effects::BarrierTerminator
            | Effects::Variadic
            | Effects::Binary(_)
            | Effects::Load(_)
            | Effects::Store(_)
            | Effects::InlineAsm(_)
            | Effects::Intrinsic(_) => false,
        }
    }

    /// Pinned instructions keep their position; the rest are pure and float,
    /// placed only by the scheduler.
    #[inline]
    pub fn is_pinned(&self) -> bool {
        match self.effects() {
            Effects::Pure | Effects::Vector | Effects::Convert(_) => false,
            Effects::Binary(op) => op.can_trap(),
            Effects::Intrinsic(id) => !id.info().pure,
            Effects::Pinned
            | Effects::Terminator
            | Effects::Trap
            | Effects::Fence
            | Effects::Barrier
            | Effects::BarrierTerminator
            | Effects::Variadic
            | Effects::Load(_)
            | Effects::Store(_)
            | Effects::InlineAsm(_) => true,
        }
    }

    /// Memory effects are distinct from scheduling: even a non-trapping,
    /// ordinary load remains pinned until a memory-aware pass proves a move.
    #[inline]
    pub fn memory_effects(&self) -> MemoryEffects {
        use MemoryEffects::*;
        match self.effects() {
            Effects::Load(flags) if !flags.volatile => Read,
            Effects::Store(flags) if !flags.volatile => Write,
            Effects::Load(_)
            | Effects::Store(_)
            | Effects::Barrier
            | Effects::BarrierTerminator
            | Effects::Fence => Barrier,
            Effects::InlineAsm(asm) => {
                use crate::{AsmClobber, AsmOperand};
                if asm.clobbers.contains(&AsmClobber::Memory) {
                    return Barrier;
                }
                let (mut read, mut write) = (false, false);
                for operand in &asm.inputs {
                    match operand {
                        AsmOperand::StackPointer => return Barrier,
                        AsmOperand::Mem => read = true,
                        AsmOperand::MemWrite => write = true,
                        AsmOperand::MemReadWrite => (read, write) = (true, true),
                        _ => {}
                    }
                }
                match (read, write) {
                    (false, false) => None,
                    (true, false) => Read,
                    (false, true) => Write,
                    (true, true) => ReadWrite,
                }
            }
            Effects::Variadic => ReadWrite,
            Effects::Intrinsic(id) => id.memory_effects(),
            Effects::Pure
            | Effects::Vector
            | Effects::Pinned
            | Effects::Terminator
            | Effects::Trap
            | Effects::Binary(_)
            | Effects::Convert(_) => None,
        }
    }

    /// Conservative possibility of a fault, trap, or exceptional exit.
    /// `false` alone permits neither deletion of side effects nor motion
    /// across memory writes, barriers, or lifetime changes.
    #[inline]
    pub fn may_trap(&self) -> bool {
        match self.effects() {
            Effects::Binary(op) => op.can_trap(),
            Effects::Load(flags) | Effects::Store(flags) => !flags.notrap,
            Effects::Barrier
            | Effects::BarrierTerminator
            | Effects::Variadic
            | Effects::InlineAsm(_)
            | Effects::Trap => true,
            Effects::Intrinsic(id) => id.may_trap(),
            Effects::Pure
            | Effects::Vector
            | Effects::Pinned
            | Effects::Terminator
            | Effects::Fence
            | Effects::Convert(_) => false,
        }
    }

    #[inline]
    pub fn is_terminator(&self) -> bool {
        matches!(
            self.effects(),
            Effects::Terminator | Effects::BarrierTerminator | Effects::Trap
        )
    }

    #[inline]
    pub fn branch_dests(&self) -> &[BlockCall] {
        match self {
            InstData::Jump { dest } => std::slice::from_ref(dest),
            InstData::Brif { dests, .. } | InstData::Invoke { dests, .. } => &dests[..],
            InstData::Switch { dests, .. } => dests,
            _ => &[],
        }
    }

    #[inline]
    pub fn branch_dests_mut(&mut self) -> &mut [BlockCall] {
        match self {
            InstData::Jump { dest } => std::slice::from_mut(dest),
            InstData::Brif { dests, .. } | InstData::Invoke { dests, .. } => &mut dests[..],
            InstData::Switch { dests, .. } => dests,
            _ => &mut [],
        }
    }

    /// Types hidden behind ABI pointers, in addition to ordinary SSA types.
    /// A type may be visited more than once, and an array's element types
    /// are visited once rather than once per element.
    /// Capability checks must visit these even when every SSA value is ptr.
    pub fn for_each_abi_type(&self, visit: impl FnMut(Type)) {
        self.for_each_abi_type_filtered(visit, |_, _| true);
    }

    /// Like for_each_abi_type, with a target-proved filter for layouts that use
    /// byte copies rather than SIMD values. Call operand indices remain exact;
    /// None identifies the AggregateVaArg layout. Ordinary SSA types are always
    /// visited. The default visitor above includes every layout unchanged.
    pub fn for_each_abi_type_filtered(
        &self,
        mut visit: impl FnMut(Type),
        mut include: impl FnMut(&crate::Layout, Option<usize>) -> bool,
    ) {
        if let Some(args) = self.call_args() {
            for i in 0..args.len() {
                if let Some(p) = args.abi(i) {
                    visit(p.ty);
                    if let Some(layout) = p.layout()
                        && include(layout, Some(i))
                    {
                        layout.for_each_leaf_type(&mut visit);
                    }
                }
            }
        }
        if let Self::AggregateVaArg { layout, .. } = self
            && include(layout, None)
        {
            layout.for_each_leaf_type(&mut visit);
        }
    }

    /// The declaration a direct call names or a symbol address takes.
    pub fn func_ref(&self) -> Option<FuncRef> {
        match self {
            Self::Call { func, .. }
            | Self::Invoke { func, .. }
            | Self::ReturnCall { func, .. }
            | Self::SymbolAddr {
                symbol: Symbol::Func(func),
            } => Some(*func),
            _ => None,
        }
    }

    /// ABI-bearing operands for all call forms, including guaranteed tails.
    pub fn call_args(&self) -> Option<&crate::CallArgs> {
        match self {
            Self::Call { args, .. }
            | Self::CallIndirect { args, .. }
            | Self::Invoke { args, .. }
            | Self::ReturnCall { args, .. }
            | Self::ReturnCallIndirect { args, .. } => Some(args),
            _ => None,
        }
    }
}
