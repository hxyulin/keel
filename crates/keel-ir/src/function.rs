//! A function: arenas of blocks, instructions and values, plus block order.
//!
//! All mutation goes through methods so invariants (result values, aliases)
//! stay in one place.
//!
//! Removing an instruction or block takes it out of the layout but leaves
//! its arena entry (handles stay valid, and nothing is renumbered). Values
//! it defined still exist; using one is an error the verifier reports.
//! [`Function::compact`] later drops removed instructions and renumbers the
//! rest, keeping their printed names. Blocks store their instructions as an
//! array (in one pool shared by all blocks), so inserting or removing in the
//! middle of a block shifts the rest of it; each instruction remembers its
//! position, so finding it there is usually immediate.

use crate::entity::{KeyIndex, ListPool, ListRange};
use crate::inst::{BlockCall, Clause, InstData, Symbol};
use crate::layout::Layout;
use crate::{
    Arena, Block, DataRef, EntityRef, FuncRef, Inst, SigRef, SourceFile, StackSlot, Type, Value,
};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub enum CallConv {
    /// The target's C calling convention.
    C,
    /// Keel's private direct-call convention. Version 1 reuses target C
    /// placements/preservation, but narrow values need no C ABI extension.
    /// Its machine contract may evolve together with every contained caller.
    Fast,
}

/// How a narrow integer is widened when it crosses a call. C passes and
/// returns `char` and `short` extended to 32 bits by their signedness on
/// Apple arm64, which the type alone does not say.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub enum ArgExt {
    None,
    Sext,
    Uext,
}

/// What a `ptr` parameter stands for, when it is a C struct passed or
/// returned by value. The IR only ever handles the struct's address; the
/// calling convention copies the bytes.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Purpose {
    /// An ordinary value.
    Normal,
    /// The caller passes the address of a struct; the callee receives the
    /// address of its own copy, which it may change. The bytes are read at
    /// the call instruction. A frontend requiring an earlier value snapshot
    /// must copy them before intervening memory effects during evaluation.
    ByVal(Layout),
    /// The caller passes the address of memory for the struct result, which
    /// the callee fills in. Only as the first parameter of a function that
    /// returns nothing.
    Sret(Layout),
}

/// A parameter or return value of a signature: its type and how the ABI
/// treats it.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct AbiParam {
    pub ty: Type,
    /// Only for `i8` and `i16`.
    pub ext: ArgExt,
    pub purpose: Purpose,
}

impl AbiParam {
    pub fn new(ty: Type) -> Self {
        Self {
            ty,
            ext: ArgExt::None,
            purpose: Purpose::Normal,
        }
    }

    /// The layout of the struct a `byval` or `sret` parameter points to.
    #[inline]
    pub fn layout(&self) -> Option<&Layout> {
        match &self.purpose {
            Purpose::Normal => None,
            Purpose::ByVal(layout) | Purpose::Sret(layout) => Some(layout),
        }
    }
}

impl fmt::Display for AbiParam {
    /// `i8 sext`, `ptr byval {i32, f64}`
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.ty)?;
        match self.ext {
            ArgExt::None => {}
            ArgExt::Sext => f.write_str(" sext")?,
            ArgExt::Uext => f.write_str(" uext")?,
        }
        match &self.purpose {
            Purpose::Normal => Ok(()),
            Purpose::ByVal(layout) => write!(f, " byval {layout}"),
            Purpose::Sret(layout) => write!(f, " sret {layout}"),
        }
    }
}

/// Call operands with ABI contracts attached to operand positions. Value rewrites
/// can mutate the fixed-length slice but cannot change descriptor association.
/// Missing descriptors retain the declared named ABI / legacy scalar varargs.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
pub struct CallArgs {
    values: Vec<Value>,
    /// Descriptors by operand position, or `None` when no operand has one,
    /// so that ordinary calls allocate nothing for them. Boxing the vector
    /// keeps the pointer thin and `CallArgs` at 32 bytes.
    #[allow(clippy::box_collection)]
    abi: Option<Box<Vec<Option<AbiParam>>>>,
}

impl CallArgs {
    pub fn with_abi(args: impl IntoIterator<Item = (Value, AbiParam)>) -> Self {
        Self::from_optional(args.into_iter().map(|(v, p)| (v, Some(p))))
    }

    pub fn from_optional(args: impl IntoIterator<Item = (Value, Option<AbiParam>)>) -> Self {
        let (values, abi): (Vec<Value>, Vec<Option<AbiParam>>) = args.into_iter().unzip();
        let abi = abi.iter().any(Option::is_some).then(|| Box::new(abi));
        Self { values, abi }
    }

    pub fn abi(&self, index: usize) -> Option<&AbiParam> {
        self.abi.as_ref()?.get(index)?.as_ref()
    }

    pub fn has_explicit_abi(&self) -> bool {
        self.abi.is_some()
    }
}

impl From<Vec<Value>> for CallArgs {
    fn from(values: Vec<Value>) -> Self {
        Self { values, abi: None }
    }
}

impl std::ops::Deref for CallArgs {
    type Target = [Value];
    fn deref(&self) -> &[Value] {
        &self.values
    }
}
impl std::ops::DerefMut for CallArgs {
    fn deref_mut(&mut self) -> &mut [Value] {
        &mut self.values
    }
}
impl<'a> IntoIterator for &'a CallArgs {
    type Item = &'a Value;
    type IntoIter = std::slice::Iter<'a, Value>;
    fn into_iter(self) -> Self::IntoIter {
        self.values.iter()
    }
}
impl<'a> IntoIterator for &'a mut CallArgs {
    type Item = &'a mut Value;
    type IntoIter = std::slice::IterMut<'a, Value>;
    fn into_iter(self) -> Self::IntoIter {
        self.values.iter_mut()
    }
}

/// Explicit producer extension ABI for x86 SysV short-vector boundaries.
/// Untagged C signatures retain the common target ABI and reject ambiguous
/// extension types. This policy is independent of CPU features and `cc(fast)`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum X86VectorAbi {
    Gnu,
    Clang,
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Signature {
    pub params: Vec<AbiParam>,
    pub returns: Vec<AbiParam>,
    pub cc: CallConv,
    pub x86_vector_abi: Option<X86VectorAbi>,
    /// Takes more arguments after `params`, like C's `...`. A call passes
    /// `params` and then any number of `i32`, `i64`, `ptr` or `f64`: the
    /// types C's default argument promotions leave. Explicit call operand
    /// ABI contracts can also pass aggregate objects through ByVal pointers.
    pub variadic: bool,
    /// May return more than once, like `setjmp`: after a `longjmp`, the
    /// call returns again with the registers it saved. Written
    /// `returns_twice`.
    pub returns_twice: bool,
}

impl fmt::Display for Signature {
    /// `(i32, ptr) -> i64 cc(c)`, or `(ptr, ...) -> i32 cc(c)`
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("(")?;
        write_list(f, &self.params)?;
        if self.variadic {
            f.write_str(if self.params.is_empty() {
                "..."
            } else {
                ", ..."
            })?;
        }
        f.write_str(")")?;
        match self.returns.as_slice() {
            [] => {}
            [ty] => write!(f, " -> {ty}")?,
            tys => {
                f.write_str(" -> (")?;
                write_list(f, tys)?;
                f.write_str(")")?;
            }
        }
        match self.cc {
            CallConv::C => f.write_str(" cc(c)")?,
            CallConv::Fast => f.write_str(" cc(fast)")?,
        }
        if let Some(abi) = self.x86_vector_abi {
            write!(
                f,
                " x86_vector_abi({})",
                match abi {
                    X86VectorAbi::Gnu => "gnu",
                    X86VectorAbi::Clang => "clang",
                }
            )?;
        }
        if self.returns_twice {
            f.write_str(" returns_twice")?;
        }
        Ok(())
    }
}

impl Signature {
    /// A C-convention signature with plain parameters and returns.
    pub fn new(params: &[Type], returns: &[Type]) -> Self {
        Self {
            params: params.iter().map(|&ty| AbiParam::new(ty)).collect(),
            returns: returns.iter().map(|&ty| AbiParam::new(ty)).collect(),
            cc: CallConv::C,
            x86_vector_abi: None,
            variadic: false,
            returns_twice: false,
        }
    }

    pub fn param_types(&self) -> Vec<Type> {
        self.params.iter().map(|p| p.ty).collect()
    }

    pub fn return_types(&self) -> Vec<Type> {
        self.returns.iter().map(|p| p.ty).collect()
    }
}

/// Function symbol binding, promises and optimization policy, separate from ABI types.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct FunctionAttrs {
    /// Permit finite-only floating algebra, reassociation, contraction and approximations.
    /// NaNs, infinities, signed zero and floating exception state are not preserved.
    pub fast_math: bool,
    /// Ordered x86 ISA permission edits, independent of optimization policy.
    pub target_features: crate::X86TargetFeatures,
    /// Scoped semantic promises, independent of the ABI signature.
    pub contract: crate::CallContract,
    /// Ordinary weak symbol binding (definition or optional external reference).
    /// This never permits substituting a local body for a call.
    pub weak: bool,
    /// Default-priority executable lifecycle registration; requires void(void).
    pub constructor: bool,
    /// Default-priority executable shutdown registration; requires void(void).
    pub destructor: bool,
    /// Compiler emission root only; does not request linker retention.
    pub used: bool,
    /// Compiler emission and linker garbage-collection root.
    pub retain: bool,
    pub section: Option<crate::SectionName>,
    /// Minimum function entry alignment in bytes. A power of two up to MAX_DATA_ALIGN.
    pub align: Option<u32>,
    /// Producer promises that direct references cannot resolve to a different
    /// definition, even though the symbol may remain externally visible.
    /// This does not change linkage, visibility, ABI, or linker options.
    pub noninterposable: bool,
    /// A replacement of this definition must preserve its semantics and effects.
    /// Allows body substitution at direct calls, without promising symbol identity,
    /// local relocations, or binding for function addresses and unexpanded calls.
    pub no_semantic_interposition: bool,
    pub inlinehint: bool,
    pub alwaysinline: bool,
    pub noinline: bool,
    pub noreturn: bool,
    pub nounwind: bool,
    /// Unlikely execution hint; defaults to size optimization and cold ELF placement.
    pub cold: bool,
    /// Frequent execution hint for inlining profitability and hot ELF placement.
    pub hot: bool,
    /// Function-local optimization arguments, retained in source order.
    pub optimize: crate::FunctionOptimization,
    /// Disable optional IR transformations and native instruction selection.
    pub optnone: bool,
    /// Request bounded nested inlining of calls within this function.
    pub flatten: bool,
    /// Suppress function-entry instrumentation; no instrumentation is currently emitted.
    pub no_instrument_function: bool,
    /// Suppress profile instrumentation; no profile instrumentation is currently emitted.
    pub no_profile_instrument_function: bool,
    /// Retain a frame pointer in the native prologue.
    pub frame_pointer: bool,
    /// Suppress optional conversion of ordinary calls to tail calls.
    pub no_sibling_calls: bool,
    /// Preserve faulting behavior of accesses when expanding memory operations.
    pub preserve_memory_faults: bool,
    /// Apply a tighter stack-growth budget to optional inlining.
    pub conserve_stack: bool,
    /// Keep compiler-generated x86 code off SIMD registers.
    pub x86_no_sse: bool,
    /// Disallow x87 floating-point values in x86 code generation.
    pub x86_no_x87: bool,
    /// Skip the SysV variadic vector-register count for integer-only calls.
    pub x86_skip_rax_setup: bool,
    /// Use byte alignment for x86 loop headers.
    pub x86_no_loop_alignment: bool,
    /// Requires a producer-owned prologue/epilogue; executable consumers reject it.
    pub naked: bool,
    /// Requires interrupt register/frame preservation and return; consumers reject it.
    pub interrupt: bool,
}

// A flag has the spelling of its field. The list follows the textual output order.
macro_rules! function_flags {
    ($($flag:ident $(=> $policy:ident)?,)+) => {
        impl FunctionAttrs {
            pub(crate) fn flag_mut(&mut self, name: &str) -> Option<&mut bool> {
                match name {
                    $(stringify!($flag) => Some(&mut self.$flag),)+
                    _ => None,
                }
            }

            fn write_flags(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                $(if self.$flag { f.write_str(concat!(" ", stringify!($flag)))?; })+
                Ok(())
            }

            fn merge_flags(&mut self, other: &Self) {
                $(function_flags!(@merge self, other, $flag $(=> $policy)?);)+
            }
        }
    };
    (@merge $dst:ident, $src:ident, $flag:ident) => { $dst.$flag |= $src.$flag };
    (@merge $dst:ident, $src:ident, $flag:ident => keep) => {};
}

function_flags! {
    weak,
    constructor,
    used,
    retain,
    destructor,
    noninterposable,
    no_semantic_interposition,
    inlinehint,
    alwaysinline,
    noinline,
    fast_math => keep,
    noreturn,
    nounwind,
    cold,
    hot,
    optnone,
    flatten,
    no_instrument_function,
    no_profile_instrument_function,
    naked,
    frame_pointer,
    no_sibling_calls,
    preserve_memory_faults,
    conserve_stack,
    x86_no_sse,
    x86_no_x87,
    x86_skip_rax_setup,
    x86_no_loop_alignment,
    interrupt,
}

impl FunctionAttrs {
    /// Merge declaration promises while preserving the destination body's math mode.
    pub fn merge(&mut self, other: Self) {
        self.target_features.append(&other.target_features);
        self.contract = self.contract.intersect(&other.contract);
        self.section = self.section.or(other.section);
        self.align = self.align.into_iter().chain(other.align).max();
        self.optimize.append(&other.optimize);
        self.merge_flags(&other);
    }

    pub fn validate(&self, returns_twice: bool) -> Result<(), &'static str> {
        if self
            .align
            .is_some_and(|a| !a.is_power_of_two() || a > crate::MAX_DATA_ALIGN)
        {
            return Err("function alignment must be a power of two up to 65536");
        }
        if self.cold && self.hot {
            return Err("cold conflicts with hot");
        }
        if self.naked && self.interrupt {
            return Err("naked conflicts with interrupt");
        }
        if (self.naked || self.interrupt) && self.alwaysinline {
            return Err("special entry contracts conflict with alwaysinline");
        }
        if !self.optimize.is_valid() {
            return Err("optimization options require printable ASCII strings");
        }
        if self.optnone && self.alwaysinline {
            return Err("optnone conflicts with alwaysinline");
        }
        if self.alwaysinline && self.noinline {
            return Err("alwaysinline conflicts with noinline");
        }
        if self.noreturn && returns_twice {
            return Err("noreturn conflicts with returns_twice");
        }
        Ok(())
    }
}

impl fmt::Display for FunctionAttrs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write_flags(f)?;
        if !self.optimize.is_empty() {
            write!(f, " {}", self.optimize)?;
        }
        if !self.target_features.is_empty() {
            write!(f, " {}", self.target_features)?;
        }
        if let Some(section) = self.section {
            write!(f, " section {section}")?;
        }
        if let Some(align) = self.align {
            write!(f, " align {align}")?;
        }
        write!(f, "{}", self.contract)
    }
}

/// A function known by name and signature: a module's `decl`, or an entry in
/// a function's table of callees.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FuncDecl {
    pub attrs: FunctionAttrs,
    pub name: String,
    pub sig: Signature,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ValueDef {
    /// The `n`th result of an instruction.
    Result(Inst, u32),
    /// The `n`th parameter of a block.
    Param(Block, u32),
    /// Replaced by another value; see [`Function::replace_all_uses`].
    Alias(Value),
}

#[derive(Clone, Debug)]
pub struct ValueData {
    pub ty: Type,
    pub def: ValueDef,
}

/// A stack slot: `size` bytes aligned to `align` (a power of two, at most 16).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct StackSlotData {
    pub size: u32,
    pub align: u32,
}

/// Where an instruction came from: a line and column in one of the module's
/// source files, counted from 1. 0 means unknown, as in DWARF. And the
/// lexical scope it is in, if not just the function's.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct SourceLoc {
    pub file: SourceFile,
    pub line: u32,
    pub col: u32,
    pub scope: Option<crate::DebugScope>,
}

impl fmt::Display for SourceLoc {
    /// `f0:12:5`, or `f0:12:5 ds1` in a scope.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}:{}", self.file, self.line, self.col)?;
        if let Some(scope) = self.scope {
            write!(f, " {scope}")?;
        }
        Ok(())
    }
}

/// A block's lists, in [`Function::block_values`] and
/// [`Function::block_insts`].
#[derive(Copy, Clone, Default)]
struct BlockData {
    params: ListRange<Value>,
    insts: ListRange<Inst>,
    /// Every instruction below this index in `insts` has its index as
    /// [`InstNode::pos`]; the ones from here on may have stale positions.
    valid: u32,
    /// Whether the block is in [`Function::layout`].
    in_layout: bool,
}

/// Kept small: there is one per instruction ever created.
#[derive(Clone)]
struct InstNode {
    data: InstData,
    results: ResultRange,
    /// The containing block's index, or [`NO_BLOCK`] once removed.
    block: u32,
    /// The index in its block when last known; exact below the block's
    /// [`BlockData::valid`].
    pos: u32,
}

const _: () = assert!(std::mem::size_of::<InstNode>() == 64);

const NO_BLOCK: u32 = u32::MAX;

static NEXT_CFG_STAMP: AtomicU64 = AtomicU64::new(1);
static NEXT_FUNCTION_ID: AtomicU64 = AtomicU64::new(1);

/// Stable per-instance identity of a [`Function`].
///
/// Moving a [`Function`] preserves its ID (for example when `Module::functions`
/// reallocates), whereas [`Clone::clone`] gives the copy a distinct ID so
/// per-function caches never alias across clones or become orphaned on move.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct FunctionId(u64);

/// Lazy per-instance identity cell for [`Function`]. Cloning resets to 0 so
/// temporary copies do not contend on the global counter unless queried.
#[derive(Default)]
struct FunctionIdentity(AtomicU64);

impl Clone for FunctionIdentity {
    fn clone(&self) -> Self {
        Self(AtomicU64::new(0))
    }
}

impl FunctionIdentity {
    #[inline]
    fn assigned(&self) -> Option<FunctionId> {
        let id = self.0.load(Ordering::Relaxed);
        (id != 0).then_some(FunctionId(id))
    }

    #[inline]
    fn get(&self) -> FunctionId {
        if let Some(id) = self.assigned() {
            return id;
        }
        let fresh = NEXT_FUNCTION_ID.fetch_add(1, Ordering::Relaxed);
        match self
            .0
            .compare_exchange(0, fresh, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => FunctionId(fresh),
            Err(existing) => FunctionId(existing),
        }
    }
}

/// A function's [`Function::cfg_stamp`]. A change stores 0, and the next
/// read replaces it with a stamp no function state has had before, so
/// building or editing a function takes no stamps until someone asks.
#[derive(Default)]
struct CfgStamp(AtomicU64);

impl Clone for CfgStamp {
    fn clone(&self) -> Self {
        Self(AtomicU64::new(self.0.load(Ordering::Relaxed)))
    }
}

impl CfgStamp {
    #[inline]
    fn changed(&mut self) {
        *self.0.get_mut() = 0;
    }

    #[inline]
    fn get(&self) -> u64 {
        let stamp = self.0.load(Ordering::Relaxed);
        if stamp != 0 {
            return stamp;
        }
        // Readers on other threads may race to stamp a shared function;
        // the first stamp installed is the one everyone returns.
        let fresh = NEXT_CFG_STAMP.fetch_add(1, Ordering::Relaxed);
        match self
            .0
            .compare_exchange(0, fresh, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => fresh,
            Err(stamp) => stamp,
        }
    }
}

/// Append-only pool offsets, checked on creation so that they fit `u32`.
#[derive(Copy, Clone)]
struct ResultRange {
    start: u32,
    len: u32,
}

impl ResultRange {
    fn new(start: usize, len: usize) -> Self {
        let end = start.checked_add(len).expect("result pool range overflow");
        u32::try_from(end).expect("result pool range overflow");
        Self {
            start: start as u32,
            len: len as u32,
        }
    }

    #[inline]
    fn as_range(self) -> std::ops::Range<usize> {
        let start = self.start as usize;
        start..start + self.len as usize
    }
}

/// The numbers a compacted function's instructions print as, in local
/// labels of generated code: the numbers they had before compaction.
#[derive(Clone, Default)]
struct InstNames {
    /// By instruction index, for each instruction compaction kept.
    kept: Vec<u32>,
    /// The number of the first instruction created after compaction; later
    /// ones follow it.
    next: u32,
    /// The removed instruction that values defined by removed instructions
    /// name as their definition, if any.
    placeholder: Option<Inst>,
}

impl InstNode {
    #[inline]
    fn block(&self) -> Option<Block> {
        (self.block != NO_BLOCK).then(|| Block::new(self.block as usize))
    }
}

/// Where a new or moved instruction goes.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum InsertPoint {
    /// After the last instruction of the block.
    End(Block),
    /// Just before an instruction already in the layout.
    Before(Inst),
}

/// Execution counts indexed by block and by terminator destination.
#[derive(Clone, Debug)]
pub struct FunctionProfile {
    /// One count per block handle, including zero for removed blocks.
    pub blocks: Vec<u64>,
    /// Edge counts in the order returned by `InstData::branch_dests`.
    pub edges: Vec<Vec<u64>>,
}

/// Whether a function of a split program can call itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ProgramCycle {
    /// Only as the calls in this unit show.
    #[default]
    None,
    /// Only through a function that never returns and is never inlined.
    NoReturn,
    /// By calls that inlining may expand.
    Expandable,
}

/// The part a function body plays in one unit of a split program.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum UnitRole {
    /// An ordinary definition.
    #[default]
    Whole,
    /// A formerly local definition that other units refer to.
    Exported,
    /// A copy of a definition elsewhere, in another unit or the external one of
    /// a GNU `extern inline` function, that only the inliner may read. It
    /// is never emitted.
    InlineOnly,
}

#[derive(Clone)]
pub struct Function {
    /// Definition-only C restrict access contracts, indexed into entry parameters.
    /// For an object accessed through a restricted parameter and modified during
    /// this invocation, all accesses must be based on that parameter. Read-only
    /// aliasing is permitted. This implies neither unequal pointer values nor
    /// nonnull, alignment, dereferenceability, or immutable memory. Indices must
    /// be unique, normal-purpose pointer parameters. A C frontend must establish
    /// C pointee eligibility; an LLVM producer can assert the same access rule
    /// directly from parameter noalias, without inventing C types. Cloning the
    /// whole function preserves scope; inlining must drop callee contracts.
    pub restrict_params: Vec<u32>,
    /// Optional execution counts for the current CFG.
    pub profile: Option<Box<FunctionProfile>>,
    pub attrs: FunctionAttrs,
    pub name: String,
    pub sig: Signature,
    blocks: Arena<Block, BlockData>,
    /// Every block's parameters and instructions.
    block_values: ListPool<Value>,
    block_insts: ListPool<Inst>,
    insts: Arena<Inst, InstNode>,
    call_contracts: std::collections::BTreeMap<Inst, crate::CallContract>,
    inst_facts: std::collections::BTreeMap<Inst, crate::ValueFacts>,
    values: Arena<Value, ValueData>,
    result_pool: Vec<Value>,
    /// One-based indices into `locs` by instruction. Zero and missing entries
    /// mean no location, so functions without locations allocate nothing here.
    inst_locs: Vec<u32>,
    /// Instruction locations, shared by runs from the same source line.
    locs: Vec<SourceLoc>,
    /// Scratch for [`Function::insert_inst`]; empty between calls.
    result_tys: Vec<Type>,
    stack_slots: Arena<StackSlot, StackSlotData>,
    /// Functions this one calls. Keeping their signatures here makes a
    /// function self-contained: result types and verification of calls need
    /// no module.
    callees: Arena<FuncRef, FuncDecl>,
    /// Data objects whose address this function takes, by name. Their
    /// contents belong to the module.
    data_symbols: Arena<DataRef, String>,
    /// Signatures of indirect calls, without duplicates.
    signatures: Arena<SigRef, Signature>,
    /// Lookups for the `import_*` methods, so that a function referring to
    /// many symbols does not scan its tables once per reference.
    callee_index: KeyIndex,
    data_index: KeyIndex,
    sig_index: KeyIndex,
    /// Block order. The first block is the entry.
    layout: Vec<Block>,
    /// Number of instructions in the layout's blocks.
    layout_len: usize,
    /// Renewed whenever the CFG may change; see [`Function::cfg_stamp`].
    cfg_stamp: CfgStamp,
    /// Stable per-instance identity; see [`Function::id`].
    identity: FunctionIdentity,
    /// The numbers instructions print as, once compacted; see
    /// [`Function::compact`].
    inst_names: Option<Box<InstNames>>,
    /// The function that interprets this function's landing pads while
    /// an exception unwinds, such as C++'s `__gxx_personality_v0`. Needed
    /// for `invoke`.
    pub personality: Option<String>,
    /// Visible only within its module, like C's `static`: not exported to
    /// the linker, so other modules may use the name for their own.
    pub local: bool,
    /// What this body is while a program is split into units. The textual
    /// form leaves it out.
    pub unit_role: UnitRole,
    /// Call cycles this function was on before a split, which the calls in
    /// one unit no longer show. The textual form leaves it out.
    pub program_cycle: ProgramCycle,
    /// ODR definition coalesced by the linker across translation units.
    pub weak_odr: bool,
    /// A nonlocal definition visible to the other objects of a link but not
    /// exported from the linked image (ELF `STV_HIDDEN`, Mach-O private
    /// extern).
    pub hidden: bool,
    /// The source-level return type, `dreturn dt0`, for debuggers; none
    /// for `void` or if unknown.
    pub debug_return: Option<crate::DebugType>,
    /// Where it is declared, `dloc f0:12:5`: the prologue's location.
    /// Without it the prologue takes the first instruction's line.
    pub debug_loc: Option<SourceLoc>,
    /// Lexical scopes, by [`crate::DebugScope`]: each one's parent, or
    /// `None` for one directly in the function. A parent comes first.
    pub debug_scopes: Vec<Option<crate::DebugScope>>,
    /// Source-level variables, for debuggers; see [`crate::debug`].
    pub debug_vars: Vec<crate::DebugVar>,
    /// Optimized variables. These references do not keep SSA values live.
    pub debug_values: Vec<crate::DebugValue>,
}

// Preserve the public logical Debug representation, including detached nodes.
impl fmt::Debug for Function {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct Nodes<'a>(&'a Function);
        struct Node<'a>(&'a Function, Inst);
        impl fmt::Debug for Node<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let (func, inst) = (self.0, self.1);
                f.debug_struct("InstNode")
                    .field("data", func.inst_data(inst))
                    .field("results", &func.inst_results(inst))
                    .field("block", &func.insts[inst].block())
                    .field("loc", &func.inst_loc(inst))
                    .finish()
            }
        }
        impl fmt::Debug for Nodes<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_map()
                    .entries(self.0.insts.iter().map(|(i, _)| (i, Node(self.0, i))))
                    .finish()
            }
        }
        struct Blocks<'a>(&'a Function);
        struct BlockLists<'a>(&'a Function, Block);
        impl fmt::Debug for BlockLists<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct("BlockData")
                    .field("params", &self.0.block_params(self.1))
                    .field("insts", &self.0.block_insts(self.1))
                    .finish()
            }
        }
        impl fmt::Debug for Blocks<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_map()
                    .entries(self.0.blocks.keys().map(|b| (b, BlockLists(self.0, b))))
                    .finish()
            }
        }
        f.debug_struct("Function")
            .field("restrict_params", &self.restrict_params)
            .field("attrs", &self.attrs)
            .field("name", &self.name)
            .field("sig", &self.sig)
            .field("blocks", &Blocks(self))
            .field("insts", &Nodes(self))
            .field("call_contracts", &self.call_contracts)
            .field("inst_facts", &self.inst_facts)
            .field("values", &self.values)
            .field("stack_slots", &self.stack_slots)
            .field("callees", &self.callees)
            .field("data_symbols", &self.data_symbols)
            .field("signatures", &self.signatures)
            .field("layout", &self.layout)
            .field("personality", &self.personality)
            .field("local", &self.local)
            .field("weak_odr", &self.weak_odr)
            .field("hidden", &self.hidden)
            .field("debug_return", &self.debug_return)
            .field("debug_loc", &self.debug_loc)
            .field("debug_scopes", &self.debug_scopes)
            .field("debug_vars", &self.debug_vars)
            .field("debug_values", &self.debug_values)
            .finish()
    }
}

impl Function {
    pub fn new(name: impl Into<String>, sig: Signature) -> Self {
        Self {
            restrict_params: Vec::new(),
            profile: None,
            attrs: FunctionAttrs::default(),
            name: name.into(),
            sig,
            blocks: Arena::new(),
            block_values: ListPool::default(),
            block_insts: ListPool::default(),
            insts: Arena::new(),
            call_contracts: Default::default(),
            inst_facts: Default::default(),
            values: Arena::new(),
            result_pool: Vec::new(),
            inst_locs: Vec::new(),
            locs: Vec::new(),
            result_tys: Vec::new(),
            stack_slots: Arena::new(),
            callees: Arena::new(),
            data_symbols: Arena::new(),
            signatures: Arena::new(),
            callee_index: KeyIndex::default(),
            data_index: KeyIndex::default(),
            sig_index: KeyIndex::default(),
            layout: Vec::new(),
            layout_len: 0,
            cfg_stamp: CfgStamp::default(),
            identity: FunctionIdentity::default(),
            inst_names: None,
            personality: None,
            local: false,
            unit_role: UnitRole::Whole,
            program_cycle: ProgramCycle::None,
            weak_odr: false,
            hidden: false,
            debug_return: None,
            debug_loc: None,
            debug_scopes: Vec::new(),
            debug_vars: Vec::new(),
            debug_values: Vec::new(),
        }
    }

    /// Whether this body was private to the program before it was split. Cost
    /// heuristics treat it like a local one. Its signature is fixed and it may
    /// have callers elsewhere, so passes that rewrite those need [`Self::local`].
    #[inline]
    pub fn is_program_private(&self) -> bool {
        self.local || self.unit_role != UnitRole::Whole
    }

    /// Whether the body exists only for the inliner: calls that remain, and
    /// every address, refer to the definition in another unit.
    #[inline]
    pub fn is_inline_only(&self) -> bool {
        self.unit_role == UnitRole::InlineOnly
    }

    pub fn create_stack_slot(&mut self, size: u32, align: u32) -> StackSlot {
        self.stack_slots.push(StackSlotData { size, align })
    }

    #[inline]
    pub fn stack_slots(&self) -> impl Iterator<Item = (StackSlot, StackSlotData)> + '_ {
        self.stack_slots.iter().map(|(ss, data)| (ss, *data))
    }

    #[inline]
    pub fn stack_slot(&self, slot: StackSlot) -> StackSlotData {
        self.stack_slots[slot]
    }

    #[inline]
    pub fn num_stack_slots(&self) -> usize {
        self.stack_slots.len()
    }

    /// Returns a reference for calling `name`, reusing an existing one.
    pub fn import_function(&mut self, name: &str, sig: Signature) -> FuncRef {
        // A callee renamed through `callee_mut` would be in the wrong slot.
        let callees = &self.callees;
        self.callee_index
            .check_touched(|i| KeyIndex::hash_of(callees[FuncRef::new(i)].name.as_str()));
        let hash = match find_entry(&self.callees, &mut self.callee_index, name, |d| {
            d.name.as_str()
        }) {
            Ok(func_ref) => return func_ref,
            Err(hash) => hash,
        };
        let func_ref = self.callees.push(FuncDecl {
            attrs: FunctionAttrs::default(),
            name: name.to_string(),
            sig,
        });
        self.callee_index.push(hash);
        func_ref
    }

    #[inline]
    pub fn callee_mut(&mut self, func_ref: FuncRef) -> &mut FuncDecl {
        // A mutable declaration may change the target or ABI positions.
        self.call_contracts.retain(|inst, _| !matches!(self.insts[*inst].data,
            InstData::Call {func,..} | InstData::Invoke {func,..} | InstData::ReturnCall {func,..} if func == func_ref));
        self.inst_facts.retain(|inst, _| !matches!(self.insts[*inst].data,
            InstData::Call {func,..} | InstData::Invoke {func,..} | InstData::ReturnCall {func,..} if func == func_ref));
        self.callees[func_ref].attrs.contract = crate::CallContract::default();
        self.callee_index
            .touch(func_ref.index(), self.callees.len());
        &mut self.callees[func_ref]
    }

    /// Refresh declaration attributes without changing target or signature scope.
    /// Unlike mutable declaration access, this preserves independent call-site facts.
    pub fn set_callee_attrs(&mut self, func_ref: FuncRef, attrs: FunctionAttrs) {
        self.callees[func_ref].attrs = attrs;
    }

    #[inline]
    pub fn callee(&self, func_ref: FuncRef) -> &FuncDecl {
        &self.callees[func_ref]
    }

    #[inline]
    pub fn callees(&self) -> impl Iterator<Item = (FuncRef, &FuncDecl)> {
        self.callees.iter()
    }

    /// Borrows the definition contract and the independently mutable imports.
    pub(crate) fn split_callee_attrs(
        &mut self,
    ) -> (&str, &FunctionAttrs, impl Iterator<Item = &mut FuncDecl>) {
        (&self.name, &self.attrs, self.callees.values_mut())
    }

    /// Drops declarations not referenced by layout instructions and renumbers the
    /// remaining direct-call and symbol references. External `FuncRef` handles
    /// are invalidated. Call-site contracts and instruction facts are preserved.
    pub fn compact_callees(&mut self) -> bool {
        if self.callees.is_empty() {
            return false;
        }
        let mut remaining = self.callees.len();
        let mut remap = vec![None; remaining];
        for (_, inst) in self.layout_insts() {
            if let Some(reference) = self.inst_data(inst).func_ref()
                && remap[reference.index()].replace(reference).is_none()
            {
                remaining -= 1;
                if remaining == 0 {
                    return false;
                }
            }
        }
        // Move the surviving declarations in place. Their names, signatures
        // and contracts can own considerably more data than the table itself.
        let mut next = 0;
        self.callees.retain(|reference, _| {
            let Some(new) = &mut remap[reference.index()] else {
                return false;
            };
            *new = FuncRef::new(next);
            next += 1;
            true
        });
        self.callees.shrink_to_fit();
        // Only live instructions are rewritten. Removed arena entries cannot
        // become reachable again, and their call-site facts are already gone.
        for instruction in self.insts.values_mut() {
            if instruction.block == NO_BLOCK {
                continue;
            }
            match &mut instruction.data {
                InstData::Call { func, .. }
                | InstData::Invoke { func, .. }
                | InstData::ReturnCall { func, .. }
                | InstData::SymbolAddr {
                    symbol: Symbol::Func(func),
                } => {
                    *func = remap[func.index()].expect("live reference has a declaration");
                }
                _ => {}
            }
        }
        self.callee_index = KeyIndex::default();
        true
    }

    /// Returns a reference to data object `name`, reusing an existing one.
    pub fn import_data(&mut self, name: &str) -> DataRef {
        let hash = match find_entry(&self.data_symbols, &mut self.data_index, name, |n| {
            n.as_str()
        }) {
            Ok(data_ref) => return data_ref,
            Err(hash) => hash,
        };
        let data_ref = self.data_symbols.push(name.to_string());
        self.data_index.push(hash);
        data_ref
    }

    #[inline]
    pub fn data_symbols(&self) -> impl Iterator<Item = (DataRef, &str)> {
        self.data_symbols.iter().map(|(r, name)| (r, name.as_str()))
    }

    /// Renames the functions and data objects this one refers to, including
    /// its personality, where `rename` gives a new name. Call contracts and
    /// facts stay: the referenced definitions are the same.
    pub fn rename_symbols(&mut self, rename: impl Fn(&str) -> Option<String>) {
        for decl in self.callees.values_mut() {
            if let Some(name) = rename(&decl.name) {
                decl.name = name;
            }
        }
        for name in self.data_symbols.values_mut() {
            if let Some(new) = rename(name) {
                *name = new;
            }
        }
        if let Some(name) = self.personality.as_deref().and_then(&rename) {
            self.personality = Some(name);
        }
        self.callee_index = KeyIndex::default();
        self.data_index = KeyIndex::default();
    }

    /// Returns a reference to `sig` for indirect calls, reusing an existing
    /// one.
    pub fn import_signature(&mut self, sig: Signature) -> SigRef {
        let hash = match find_entry(&self.signatures, &mut self.sig_index, &sig, |s| s) {
            Ok(sig_ref) => return sig_ref,
            Err(hash) => hash,
        };
        let sig_ref = self.signatures.push(sig);
        self.sig_index.push(hash);
        sig_ref
    }

    #[inline]
    pub fn signature(&self, sig_ref: SigRef) -> &Signature {
        &self.signatures[sig_ref]
    }

    #[inline]
    pub fn signatures(&self) -> impl Iterator<Item = (SigRef, &Signature)> {
        self.signatures.iter()
    }

    /// The linker name of `symbol`.
    #[inline]
    pub fn symbol_name(&self, symbol: Symbol) -> &str {
        match symbol {
            Symbol::Func(func_ref) => &self.callees[func_ref].name,
            Symbol::Data(data_ref) => &self.data_symbols[data_ref],
        }
    }

    /// Creates a block at the end of the layout.
    pub fn create_block(&mut self) -> Block {
        let block = self.blocks.push(BlockData {
            in_layout: true,
            ..BlockData::default()
        });
        self.layout.push(block);
        self.cfg_stamp.changed();
        block
    }

    pub fn append_block_param(&mut self, block: Block, ty: Type) -> Value {
        let params = &mut self.blocks[block].params;
        let n = params.len() as u32;
        let value = self.values.push(ValueData {
            ty,
            def: ValueDef::Param(block, n),
        });
        self.block_values.push(params, value);
        value
    }

    /// Appends an instruction to `block` and creates its result values.
    pub fn append_inst(&mut self, block: Block, data: InstData) -> Inst {
        self.insert_inst(InsertPoint::End(block), data)
    }

    /// Result signature implied by the opcode and operands. Shared by
    /// construction and verification; visiting avoids per-instruction
    /// allocations in the verifier's hot path.
    pub(crate) fn for_each_result_type(&self, data: &InstData, visit: impl FnMut(Type)) {
        self.try_result_types(data, |v| Ok(self.value_type(v)), visit)
            .expect("operand types are known");
    }

    /// The text parser can encounter a use before its definition. Return the
    /// operand whose type is missing so it can resume at that definition.
    pub(crate) fn try_result_types(
        &self,
        data: &InstData,
        value_type: impl Fn(Value) -> Result<Type, Value>,
        mut visit: impl FnMut(Type),
    ) -> Result<(), Value> {
        match data {
            InstData::F80const { .. } => visit(Type::F80),
            InstData::VectorSplat { ty, .. }
            | InstData::Iconst { ty, .. }
            | InstData::Fconst { ty, .. }
            | InstData::Convert { ty, .. }
            | InstData::Load { ty, .. }
            | InstData::AtomicLoad { ty, .. }
            | InstData::VaArg { ty, .. } => visit(*ty),
            InstData::AtomicRmw { args, .. } => visit(value_type(args[1])?),
            InstData::Select { args } => visit(value_type(args[1])?),
            InstData::StackAddr { .. }
            | InstData::SymbolAddr { .. }
            | InstData::AggregateVaArg { .. } => visit(Type::Ptr),
            InstData::Neon { op, ty, .. } => {
                for _ in 0..op.result_count() {
                    visit(*ty);
                }
            }
            InstData::VectorExtract { arg, .. } | InstData::VectorReduce { arg, .. } => visit(
                value_type(*arg)?
                    .vector()
                    .map_or(Type::I8, |v| v.lane_type()),
            ),
            InstData::VectorIcmp { args, .. } | InstData::VectorFcmp { args, .. } => visit(
                value_type(args[0])?
                    .vector()
                    .map_or(Type::I8, |v| Type::Vector(v.mask())),
            ),
            InstData::VectorBinary { args, .. }
            | InstData::VectorInsert { args, .. }
            | InstData::VectorShuffle { args, .. } => visit(value_type(args[0])?),
            InstData::VectorSelect { args } => visit(value_type(args[1])?),
            InstData::VectorUnary { arg, .. } | InstData::Unary { arg, .. } => {
                visit(value_type(*arg)?)
            }
            InstData::Binary { args, .. } => visit(value_type(args[0])?),
            InstData::Fma { args } => visit(value_type(args[0])?),
            InstData::Overflow { args, .. } => {
                visit(value_type(args[0])?);
                visit(Type::I8);
            }
            InstData::AtomicCas { args, .. } => {
                visit(value_type(args[1])?);
                visit(Type::I8);
            }
            InstData::Icmp { .. } | InstData::Fcmp { .. } => visit(Type::I8),
            InstData::Call { func, .. } | InstData::Invoke { func, .. } => {
                for param in &self.callees[*func].sig.returns {
                    visit(param.ty);
                }
            }
            InstData::CallIndirect { sig, .. } => {
                for param in &self.signatures[*sig].returns {
                    visit(param.ty);
                }
            }
            InstData::LandingPad { .. } => {
                visit(Type::Ptr);
                visit(Type::I32);
            }
            InstData::EhTypeid { .. } => visit(Type::I32),
            InstData::Intrinsic { id, .. } => {
                for &ty in id.info().returns {
                    visit(ty);
                }
            }
            InstData::X86RflagsRegion { plan, .. } => {
                for _ in 0..plan.observations {
                    visit(Type::I64);
                }
            }
            InstData::InlineAsm { asm, .. } => {
                for &(_, ty) in &asm.outputs {
                    visit(ty);
                }
            }
            InstData::Store { .. }
            | InstData::AtomicStore { .. }
            | InstData::Fence { .. }
            | InstData::Jump { .. }
            | InstData::Brif { .. }
            | InstData::Switch { .. }
            | InstData::Return { .. }
            | InstData::ReturnCall { .. }
            | InstData::ReturnCallIndirect { .. }
            | InstData::Trap => {}
        }
        Ok(())
    }

    /// Inserts an instruction at `at` and creates its result values, typed
    /// from its operands.
    pub fn insert_inst(&mut self, at: InsertPoint, data: InstData) -> Inst {
        // A panicking inference loses only the buffer.
        let mut result_tys = std::mem::take(&mut self.result_tys);
        let inst = self.insert_inst_with_scratch(at, data, &mut result_tys);
        result_tys.clear();
        self.result_tys = result_tys;
        inst
    }

    /// Inserts using caller-owned reusable result-type storage. Type inference
    /// finishes before any instruction or value is created. Contents from an
    /// earlier insertion (including a panicking inference) are discarded first.
    pub fn insert_inst_with_scratch(
        &mut self,
        at: InsertPoint,
        data: InstData,
        result_tys: &mut Vec<Type>,
    ) -> Inst {
        result_tys.clear();
        self.for_each_result_type(&data, |ty| result_tys.push(ty));
        let inst = self.create_inst(data, result_tys);
        self.place(inst, at);
        inst
    }

    /// Like [`Function::append_inst`] with the result types supplied, for the
    /// parser, whose operands may not exist yet.
    pub(crate) fn append_inst_with_results(
        &mut self,
        block: Block,
        data: InstData,
        result_tys: &[Type],
    ) -> Inst {
        let inst = self.create_inst(data, result_tys);
        self.place(inst, InsertPoint::End(block));
        inst
    }

    /// Creates an instruction and its results, outside the layout.
    fn create_inst(&mut self, data: InstData, result_tys: &[Type]) -> Inst {
        let results = ResultRange::new(self.result_pool.len(), result_tys.len());
        // Check all handle/index arithmetic before mutating the function.
        if !result_tys.is_empty() {
            let last = self
                .values
                .len()
                .checked_add(result_tys.len() - 1)
                .expect("value index overflow");
            u32::try_from(last).expect("value index overflow");
            u32::try_from(result_tys.len() - 1).expect("result index overflow");
        }
        self.result_pool.reserve(result_tys.len());
        let inst = self.insts.push(InstNode {
            data,
            results,
            block: NO_BLOCK,
            pos: 0,
        });
        for (n, &ty) in result_tys.iter().enumerate() {
            let value = self.values.push(ValueData {
                ty,
                def: ValueDef::Result(inst, u32::try_from(n).expect("result index overflow")),
            });
            self.result_pool.push(value);
        }
        inst
    }

    /// Puts an instruction that is not in the layout at `at`.
    fn place(&mut self, inst: Inst, at: InsertPoint) {
        debug_assert!(self.is_removed(inst));
        let (block, index) = match at {
            InsertPoint::End(block) => {
                // Cached CFGs read the last instruction, including an
                // appended terminator in an already existing block.
                self.cfg_stamp.changed();
                let data = &mut self.blocks[block];
                let index = data.insts.len() as u32;
                self.block_insts.push(&mut data.insts, inst);
                if data.valid == index {
                    data.valid = index + 1;
                }
                self.layout_len += usize::from(data.in_layout);
                let node = &mut self.insts[inst];
                node.block = block.index() as u32;
                node.pos = index;
                self.compact_insts_if_wasteful(block);
                return;
            }
            InsertPoint::Before(before) => {
                let block = self.inst_block(before);
                (block, self.position(before))
            }
        };
        let data = &mut self.blocks[block];
        if index == data.insts.len() {
            self.cfg_stamp.changed();
        }
        self.block_insts.insert(&mut data.insts, index, inst);
        // The instructions after `index` moved up one.
        data.valid = data.valid.min(index as u32 + 1);
        self.layout_len += usize::from(data.in_layout);
        let node = &mut self.insts[inst];
        node.block = block.index() as u32;
        node.pos = index as u32;
        self.compact_insts_if_wasteful(block);
    }

    /// Passes that insert and remove many instructions leave rooms in the
    /// pool that no block uses; drop them once they are most of it. The list
    /// of the `growing` block goes last, where its next growth is in place.
    /// Anywhere else, a block with most of the instructions would move when
    /// it next grows, and its old room would make the pool wasteful again.
    #[inline]
    fn compact_insts_if_wasteful(&mut self, growing: Block) {
        if self.block_insts.buffer_len() > 2 * self.layout_len + 256 {
            let mut last = std::mem::take(&mut self.blocks[growing].insts);
            let lists = self.blocks.values_mut().map(|b| &mut b.insts);
            // SAFETY: block data and `last` hold every instruction list.
            unsafe {
                self.block_insts
                    .compact(self.layout_len, lists.chain([&mut last]))
            };
            self.blocks[growing].insts = last;
        }
    }

    /// Index of `inst` within its block, for an edit there. Positions below
    /// the block's `valid` are exact, so a stale one is at or after it:
    /// the scan from there records the index of every instruction it
    /// passes. Each of those moved since it was last recorded, so the scans
    /// cost no more than the shifts did.
    fn position(&mut self, inst: Inst) -> usize {
        let block = self.inst_block(inst);
        let hint = self.insts[inst].pos as usize;
        let data = &mut self.blocks[block];
        let list = self.block_insts.get(data.insts);
        if list.get(hint) == Some(&inst) {
            return hint;
        }
        let start = data.valid as usize;
        for (index, &other) in list.iter().enumerate().skip(start) {
            self.insts[other].pos = index as u32;
            if other == inst {
                data.valid = index as u32 + 1;
                return index;
            }
        }
        panic!("an instruction is in its block")
    }

    /// Index of `inst` within its block: the recorded position while it is
    /// still right, or else found by a scan from the first stale one, which
    /// is usually close.
    pub fn inst_index(&self, inst: Inst) -> usize {
        let block = self.inst_block(inst);
        let hint = self.insts[inst].pos as usize;
        let list = self.block_insts(block);
        if list.get(hint) == Some(&inst) {
            return hint;
        }
        let start = self.blocks[block].valid as usize;
        list[start..]
            .iter()
            .position(|&i| i == inst)
            .map(|offset| start + offset)
            .expect("an instruction is in its block")
    }

    /// Takes `inst` out of the layout. Its results must be unused (or
    /// replaced with [`Function::replace_all_uses`]) by then.
    pub fn remove_inst(&mut self, inst: Inst) {
        self.call_contracts.remove(&inst);
        self.inst_facts.remove(&inst);
        let block = self.inst_block(inst);
        let index = self.position(inst);
        let data = &mut self.blocks[block];
        if index + 1 == data.insts.len() {
            self.cfg_stamp.changed();
        }
        self.block_insts.remove(&mut data.insts, index);
        // The instructions after `index` moved down one.
        data.valid = data.valid.min(index as u32);
        self.layout_len -= usize::from(data.in_layout);
        self.insts[inst].block = NO_BLOCK;
    }

    /// Removes an ordered subsequence of a block's instructions in one compaction.
    /// Results must be unused or replaced, as for [`Self::remove_inst`].
    /// Surviving instruction IDs, metadata and order stay unchanged.
    /// Runs in O(block length + removed count), without allocating.
    ///
    /// # Panics
    /// Panics before mutation if `removed` is not a subsequence of the block
    /// (including duplicate, already removed, or out-of-order instructions).
    pub fn remove_insts(&mut self, block: Block, removed: &[Inst]) {
        if removed.is_empty() {
            return;
        }
        let mut next = 0;
        for &inst in self.block_insts(block) {
            if removed.get(next) == Some(&inst) {
                next += 1;
            }
        }
        assert_eq!(
            next,
            removed.len(),
            "removed instructions must follow block order"
        );
        if self.block_insts(block).last() == removed.last() {
            self.cfg_stamp.changed();
        }
        for &inst in removed {
            self.call_contracts.remove(&inst);
            self.inst_facts.remove(&inst);
            self.insts[inst].block = NO_BLOCK;
        }
        let data = &mut self.blocks[block];
        self.layout_len -= removed.len() * usize::from(data.in_layout);
        let nodes = &mut self.insts;
        let (mut next, mut kept) = (0, 0);
        self.block_insts.retain(&mut data.insts, |inst| {
            if removed.get(next) == Some(&inst) {
                next += 1;
                false
            } else {
                nodes[inst].pos = kept;
                kept += 1;
                true
            }
        });
        data.valid = kept;
    }

    /// Moves `inst` to `at`, keeping its results.
    pub fn move_inst(&mut self, inst: Inst, at: InsertPoint) {
        self.remove_inst(inst);
        self.place(inst, at);
    }

    /// Moves the instructions of `from`, from index `start` on, to the end
    /// of `to` in order: [`Function::move_inst`] to [`InsertPoint::End`] for
    /// each, without a search and a shift per instruction.
    pub fn move_insts_to_end(&mut self, from: Block, start: usize, to: Block) {
        assert_ne!(from, to, "cannot move a block's instructions into itself");
        let source = self.blocks[from].insts;
        assert!(start <= source.len(), "instruction index out of bounds");
        if start == source.len() {
            return;
        }
        let mut dest = self.blocks[to].insts;
        let dest_valid = self.blocks[to].valid as usize == dest.len();
        for i in start..source.len() {
            // Pushing only appends to the pool, so `source` stays valid.
            let inst = self.block_insts.get(source)[i];
            self.inst_facts.remove(&inst);
            let node = &mut self.insts[inst];
            node.block = to.index() as u32;
            node.pos = dest.len() as u32;
            self.block_insts.push(&mut dest, inst);
        }
        let to_data = &mut self.blocks[to];
        to_data.insts = dest;
        if dest_valid {
            to_data.valid = dest.len() as u32;
        }
        let moved = source.len() - start;
        let from = &mut self.blocks[from];
        self.block_insts.truncate(&mut from.insts, start);
        from.valid = from.valid.min(start as u32);
        self.layout_len -= if from.in_layout { moved } else { 0 };
        self.layout_len += if self.blocks[to].in_layout { moved } else { 0 };
        // The last instruction of `from` moved.
        self.cfg_stamp.changed();
        self.compact_insts_if_wasteful(to);
    }

    /// Takes the instructions of `block`, from index `start` on, out of the
    /// layout until [`Function::attach_insts`] appends them to a block. A pass
    /// that splits one block many times can then move each part once.
    pub fn detach_insts(&mut self, block: Block, start: usize) -> Vec<Inst> {
        let detached = self.block_insts(block)[start..].to_vec();
        for inst in &detached {
            self.inst_facts.remove(inst);
            self.insts[*inst].block = NO_BLOCK;
        }
        let data = &mut self.blocks[block];
        self.block_insts.truncate(&mut data.insts, start);
        data.valid = data.valid.min(start as u32);
        self.layout_len -= if data.in_layout { detached.len() } else { 0 };
        self.cfg_stamp.changed();
        detached
    }

    /// Appends instructions from [`Function::detach_insts`] to `block`.
    pub fn attach_insts(&mut self, block: Block, detached: &[Inst]) {
        for &inst in detached {
            self.place(inst, InsertPoint::End(block));
        }
    }

    /// Frees the spare room in the function's arenas and lists: growth
    /// leaves vectors up to half empty, and lists that moved leave their
    /// old room behind. For a function that has stopped growing, such as
    /// one about to be compiled; handles stay valid.
    pub fn shrink_to_fit(&mut self) {
        self.sig.params.shrink_to_fit();
        self.sig.returns.shrink_to_fit();
        self.blocks.shrink_to_fit();
        self.insts.shrink_to_fit();
        self.values.shrink_to_fit();
        self.stack_slots.shrink_to_fit();
        self.callees.shrink_to_fit();
        self.data_symbols.shrink_to_fit();
        self.signatures.shrink_to_fit();
        self.result_pool.shrink_to_fit();
        self.inst_locs.shrink_to_fit();
        self.locs.shrink_to_fit();
        self.layout.shrink_to_fit();
        self.result_tys = Vec::new();
        self.restrict_params.shrink_to_fit();
        self.debug_scopes.shrink_to_fit();
        self.debug_vars.shrink_to_fit();
        self.debug_values.shrink_to_fit();
        let (params, insts) = self.blocks.iter().fold((0, 0), |(p, i), (_, b)| {
            (p + b.params.len(), i + b.insts.len())
        });
        // SAFETY: block data holds every parameter and instruction list.
        unsafe {
            self.block_values
                .compact(params, self.blocks.values_mut().map(|b| &mut b.params));
            self.block_insts
                .compact(insts, self.blocks.values_mut().map(|b| &mut b.insts));
        }
    }

    /// The number `inst` prints as in local labels of generated code: its
    /// index, unless the function was [compacted](Function::compact).
    #[inline]
    pub fn inst_number(&self, inst: Inst) -> u32 {
        let index = inst.index();
        let Some(names) = &self.inst_names else {
            return index as u32;
        };
        match names.kept.get(index) {
            Some(&number) => number,
            None => {
                let number = names.next as usize + (index - names.kept.len());
                u32::try_from(number).expect("entity index overflow")
            }
        }
    }

    /// `inst`'s printed name, `inst<n>` with [`Function::inst_number`]. Only
    /// for printing: it is not a handle into this function.
    #[inline]
    pub fn inst_name(&self, inst: Inst) -> Inst {
        Inst::new(self.inst_number(inst) as usize)
    }

    /// Drops removed instructions, in place, and frees the room they and
    /// the result and instruction-list pools leave. Values and blocks keep
    /// their handles, dead ones included: code generation reads every
    /// value's type, so dropping values could change its output. A value
    /// defined by a removed instruction is redirected to one removed
    /// placeholder instruction without results, so it still reads as
    /// defined by a removed instruction.
    ///
    /// Live instructions are renumbered in their old order, so comparing two
    /// of them gives the same answer before and after, and instructions
    /// created later still compare greater. They keep the numbers they print
    /// as ([`Function::inst_number`]). Also compresses value alias chains and
    /// rewrites operands in place ([`Function::compress_aliases`]).
    /// Instruction handles from before are invalid afterwards when instructions
    /// are dropped, and the CFG stamp changes. Returns whether anything changed.
    pub fn compact(&mut self) -> bool {
        const DEAD: u32 = u32::MAX;
        let compressed = self.compress_aliases();
        let placeholder = self.inst_names.as_ref().and_then(|names| names.placeholder);
        if self.insts.len() == self.layout_len + usize::from(placeholder.is_some()) {
            return compressed;
        }
        // New indices by old one, and the print numbers of the survivors.
        let number = |check_blocks: bool| {
            let mut inst_map = vec![DEAD; self.insts.len()];
            let mut kept = Vec::with_capacity(self.layout_len + 1);
            for (inst, node) in self.insts.iter() {
                let live = node.block != NO_BLOCK
                    && (!check_blocks || self.blocks[Block::new(node.block as usize)].in_layout);
                if live || Some(inst) == placeholder {
                    inst_map[inst.index()] = kept.len() as u32;
                    kept.push(self.inst_number(inst));
                }
            }
            (inst_map, kept)
        };
        // Removing a block takes its instructions out with it, so a placed
        // instruction is normally in the layout; check the blocks only when
        // the count says one is not.
        let (mut inst_map, mut kept) = number(false);
        if kept.len() != self.layout_len + usize::from(placeholder.is_some()) {
            (inst_map, kept) = number(true);
        }
        let live = kept.len();
        if live == self.insts.len() {
            return compressed;
        }
        let next = self.inst_number(Inst::new(self.insts.len()));
        let new = |old: Inst| Inst::new(inst_map[old.index()] as usize);

        // The old placeholder, renumbered, or else a new one after the rest
        // if a value needs it.
        let placeholder = placeholder.map(new);
        let added = Inst::new(live);
        let mut needs_added = false;
        for data in self.values.values_mut() {
            if let ValueDef::Result(inst, n) = data.def {
                let inst = match inst_map[inst.index()] {
                    DEAD => placeholder.unwrap_or_else(|| {
                        needs_added = true;
                        added
                    }),
                    new => Inst::new(new as usize),
                };
                data.def = ValueDef::Result(inst, n);
            }
        }

        // Instructions and their results keep their order, so both close
        // up in place.
        let result_pool = &mut self.result_pool;
        let mut results_len = 0;
        self.insts.retain(|old, node| {
            if inst_map[old.index()] == DEAD {
                return false;
            }
            let results = node.results.as_range();
            node.results = ResultRange::new(results_len, results.len());
            // Mostly one result: a loop beats a call to `memmove`.
            for from in results {
                result_pool[results_len] = result_pool[from];
                results_len += 1;
            }
            true
        });
        // The location table may end before the last instruction.
        let mut map = inst_map.iter();
        self.inst_locs
            .retain(|_| *map.next().expect("one mapping per instruction") != DEAD);
        result_pool.truncate(results_len);
        result_pool.shrink_to_fit();
        if needs_added {
            self.insts.push(InstNode {
                data: InstData::Trap,
                results: ResultRange::new(results_len, 0),
                block: NO_BLOCK,
                pos: 0,
            });
            // Never printed; later instructions keep the next numbers.
            kept.push(u32::MAX);
        }
        self.insts.shrink_to_fit();
        self.inst_names = Some(Box::new(InstNames {
            kept,
            next,
            placeholder: placeholder.or(needs_added.then_some(added)),
        }));

        for data in self.blocks.values_mut() {
            if !data.in_layout {
                // Anything still listed here was dropped with the block.
                self.block_insts.free(&mut data.insts);
                data.valid = 0;
            }
        }
        // SAFETY: block data holds every instruction list.
        unsafe {
            self.block_insts.compact(
                self.layout_len,
                self.blocks.values_mut().map(|b| &mut b.insts),
            )
        };
        for &block in &self.layout {
            let data = &mut self.blocks[block];
            for (pos, inst) in self.block_insts.get_mut(data.insts).iter_mut().enumerate() {
                *inst = new(*inst);
                self.insts[*inst].pos = pos as u32;
            }
            data.valid = data.insts.len() as u32;
        }
        self.call_contracts = std::mem::take(&mut self.call_contracts)
            .into_iter()
            .filter(|(i, _)| inst_map[i.index()] != DEAD)
            .map(|(i, contract)| (new(i), contract))
            .collect();
        self.inst_facts = std::mem::take(&mut self.inst_facts)
            .into_iter()
            .filter(|(i, _)| inst_map[i.index()] != DEAD)
            .map(|(i, facts)| (new(i), facts))
            .collect();
        self.cfg_stamp.changed();
        true
    }

    /// Whether `inst` has been removed from the layout.
    #[inline]
    pub fn is_removed(&self, inst: Inst) -> bool {
        self.insts[inst].block == NO_BLOCK
    }

    /// Replaces instruction data while preserving its result handles and types.
    ///
    /// Drops call contracts and result facts, as [`Self::inst_data_mut`] does.
    /// Source locations and instruction placement are preserved. This checks
    /// the result signature; the verifier still checks operands and control flow.
    ///
    /// # Panics
    ///
    /// Panics before mutation if the replacement changes the result signature.
    pub fn replace_inst(&mut self, inst: Inst, data: InstData) {
        let results = self.inst_results(inst);
        let mut count = 0;
        self.for_each_result_type(&data, |ty| {
            assert!(
                count < results.len(),
                "replacement adds instruction results"
            );
            assert_eq!(
                self.value_type(results[count]),
                ty,
                "replacement changes result type"
            );
            count += 1;
        });
        assert_eq!(
            count,
            results.len(),
            "replacement removes instruction results"
        );
        *self.inst_data_mut(inst) = data;
    }

    /// Replaces one branch destination, including its arguments.
    ///
    /// Edge indices use [`InstData::branch_dests`] order, including duplicate
    /// destinations. Drops instruction facts and call contracts. The verifier
    /// checks argument types and arity after a compound CFG edit is complete.
    ///
    /// # Panics
    ///
    /// Panics before mutation if `edge` does not exist.
    pub fn replace_branch_dest(&mut self, inst: Inst, edge: usize, dest: BlockCall) {
        assert!(
            edge < self.inst_data(inst).branch_dests().len(),
            "invalid branch edge"
        );
        self.inst_data_mut(inst).branch_dests_mut()[edge] = dest;
    }

    /// Removes one argument from one branch edge during a block-parameter edit.
    ///
    /// Drops instruction facts and call contracts. The caller must update the
    /// target parameter and every incoming edge before verifying the function.
    ///
    /// # Panics
    ///
    /// Panics before mutation if the edge or argument does not exist.
    pub fn remove_branch_arg(&mut self, inst: Inst, edge: usize, arg: usize) {
        assert!(
            arg < self.inst_data(inst).branch_dests()[edge].args.len(),
            "invalid branch argument"
        );
        self.inst_data_mut(inst).branch_dests_mut()[edge]
            .args
            .remove(arg);
    }

    /// Updates the [`crate::MemoryFlags`] of a `Load` or `Store` instruction without
    /// clearing attached [`crate::ValueFacts`] or [`crate::CallContract`] metadata.
    ///
    /// Callers must only apply flag changes that preserve existing facts (for
    /// example, proving `notrap` or tighter alignment).
    ///
    /// # Panics
    ///
    /// Panics if `inst` is not a [`InstData::Load`] or [`InstData::Store`].
    pub fn set_mem_flags(&mut self, inst: Inst, flags: crate::MemoryFlags) {
        match &mut self.insts[inst].data {
            InstData::Load { flags: slot, .. } | InstData::Store { flags: slot, .. } => {
                *slot = flags;
            }
            _ => panic!("set_mem_flags requires a Load or Store instruction"),
        }
    }

    /// Updates the address operand of a `Load` or `Store` instruction to an
    /// equivalent pointer value without clearing attached [`crate::ValueFacts`].
    ///
    /// # Panics
    ///
    /// Panics if `inst` is not a [`InstData::Load`] or [`InstData::Store`].
    pub fn set_mem_addr(&mut self, inst: Inst, addr: Value) {
        match &mut self.insts[inst].data {
            InstData::Load { addr: slot, .. } | InstData::Store { addr: slot, .. } => {
                *slot = addr;
            }
            _ => panic!("set_mem_addr requires a Load or Store instruction"),
        }
    }

    /// Rewrites every value operand of `inst` via `map` without clearing
    /// attached [`crate::CallContract`] or [`crate::ValueFacts`] metadata.
    ///
    /// Callers must ensure each remapped operand evaluates to an equivalent
    /// value so existing contracts and facts remain sound.
    pub fn remap_inst_operands(&mut self, inst: Inst, mut map: impl FnMut(Value) -> Value) {
        self.insts[inst].data.for_each_operand_mut(|v| {
            *v = map(*v);
        });
    }

    /// Replaces every operand of `inst` whose resolved value equals
    /// `self.resolve(from)` with `to`, preserving [`crate::CallContract`] and
    /// [`crate::ValueFacts`] metadata.
    ///
    /// Callers must ensure `to` evaluates to an equivalent value (for example,
    /// a rematerialized constant or address) so existing contracts and facts
    /// remain sound.
    pub fn replace_inst_operand(&mut self, inst: Inst, from: Value, to: Value) {
        let target = self.resolve(from);
        let values = &self.values;
        let resolve = |mut v: Value| {
            while let ValueDef::Alias(next) = values[v].def {
                v = next;
            }
            v
        };
        self.insts[inst].data.for_each_operand_mut(|v| {
            if resolve(*v) == target {
                *v = to;
            }
        });
    }

    /// Replaces one branch destination, including its arguments, while
    /// preserving its [`crate::CallContract`] and [`crate::ValueFacts`].
    ///
    /// Sound when the instruction's semantics and call arguments are unchanged
    /// (for example, threading an `invoke`'s normal or unwind target past a
    /// forwarding block). Updates [`Self::cfg_stamp`].
    ///
    /// # Panics
    ///
    /// Panics before mutation if `edge` does not exist.
    pub fn replace_branch_dest_preserving_contracts(
        &mut self,
        inst: Inst,
        edge: usize,
        dest: BlockCall,
    ) {
        assert!(
            edge < self.inst_data(inst).branch_dests().len(),
            "invalid branch edge"
        );
        let block = self.insts[inst].block;
        if block != NO_BLOCK && self.block_insts(Block::new(block as usize)).last() == Some(&inst) {
            self.cfg_stamp.changed();
        }
        self.insts[inst].data.branch_dests_mut()[edge] = dest;
    }

    /// Removes one argument from one branch edge during a block-parameter edit
    /// without clearing its [`crate::CallContract`] or [`crate::ValueFacts`].
    ///
    /// # Panics
    ///
    /// Panics before mutation if the edge or argument does not exist.
    pub fn remove_branch_arg_preserving_contracts(&mut self, inst: Inst, edge: usize, arg: usize) {
        assert!(
            edge < self.inst_data(inst).branch_dests().len(),
            "invalid branch edge"
        );
        assert!(
            arg < self.inst_data(inst).branch_dests()[edge].args.len(),
            "invalid branch argument"
        );
        self.insts[inst].data.branch_dests_mut()[edge]
            .args
            .remove(arg);
    }

    /// Retains branch arguments on `edge` according to `keep` without clearing
    /// attached [`crate::CallContract`] or [`crate::ValueFacts`] metadata.
    ///
    /// # Panics
    ///
    /// Panics before mutation if `edge` does not exist or `keep.len()` does
    /// not match the edge's argument count.
    pub fn retain_branch_args_preserving_contracts(
        &mut self,
        inst: Inst,
        edge: usize,
        keep: &[bool],
    ) {
        assert!(
            edge < self.inst_data(inst).branch_dests().len(),
            "invalid branch edge"
        );
        assert_eq!(
            self.inst_data(inst).branch_dests()[edge].args.len(),
            keep.len(),
            "keep mask length must match branch argument count"
        );
        let mut mask = keep.iter();
        self.insts[inst].data.branch_dests_mut()[edge]
            .args
            .retain(|_| *mask.next().unwrap());
    }

    /// Mutable access to an instruction, for rewriting operands or
    /// replacing it with another instruction **with the same result
    /// types** (e.g. folding an `iadd` to an `iconst`).
    /// Rewriting data must preserve the result count and types. To change
    /// the result signature, insert a new instruction, replace its uses and
    /// remove the old one. The verifier checks this contract after passes.
    #[inline]
    pub fn inst_data_mut(&mut self, inst: Inst) -> &mut InstData {
        self.call_contracts.remove(&inst);
        self.inst_facts.remove(&inst);
        let block = self.insts[inst].block;
        if block != NO_BLOCK && self.block_insts(Block::new(block as usize)).last() == Some(&inst) {
            self.cfg_stamp.changed();
        }
        &mut self.insts[inst].data
    }

    /// Change a direct nounwind invoke to the same call, retaining its results,
    /// call-site contract, result facts and location. The caller must terminate
    /// the block and repair the CFG before verification.
    ///
    /// # Panics
    /// Panics if the instruction is not an invoke of a nounwind callee.
    pub fn lower_nounwind_invoke(&mut self, inst: Inst) -> BlockCall {
        let InstData::Invoke { func, .. } = self.inst_data(inst) else {
            panic!("expected an invoke at {inst:?}");
        };
        assert!(
            self.callee(*func).attrs.nounwind,
            "invoke {inst:?} can unwind"
        );
        let data = &mut self.insts[inst].data;
        let InstData::Invoke { func, args, dests } = std::mem::replace(data, InstData::Trap) else {
            unreachable!()
        };
        *data = InstData::Call { func, args };
        self.cfg_stamp.changed();
        let [normal, _] = *dests;
        normal
    }

    /// Signature used by a direct or indirect call, including invoke and tail calls.
    pub fn call_signature(&self, inst: Inst) -> Option<&Signature> {
        match self.inst_data(inst) {
            InstData::Call { func, .. }
            | InstData::Invoke { func, .. }
            | InstData::ReturnCall { func, .. } => Some(&self.callee(*func).sig),
            InstData::CallIndirect { sig, .. } | InstData::ReturnCallIndirect { sig, .. } => {
                Some(self.signature(*sig))
            }
            _ => None,
        }
    }

    /// The promises attached to this call alone. Absence means unknown.
    pub fn call_contract(&self, inst: Inst) -> Option<&crate::CallContract> {
        self.call_contracts.get(&inst)
    }

    /// Attach a contract after constructing a call. Unknown contracts use no storage.
    /// # Errors
    /// Rejects non-calls, detached calls and facts incompatible with their signature.
    pub fn set_call_contract(
        &mut self,
        inst: Inst,
        contract: crate::CallContract,
    ) -> Result<(), String> {
        if self.is_removed(inst) {
            return Err("call contract requires an inserted instruction".into());
        }
        let signature = self
            .call_signature(inst)
            .ok_or("call contract requires a call instruction")?;
        contract.validate(signature)?;
        if contract.is_unknown() {
            self.call_contracts.remove(&inst);
        } else {
            self.call_contracts.insert(inst, contract);
        }
        Ok(())
    }

    /// Facts local to this instruction's single result at its production point.
    pub fn inst_facts(&self, inst: Inst) -> Option<&crate::ValueFacts> {
        self.inst_facts.get(&inst)
    }

    /// Attach trusted result facts. Empty facts use no side-table entry.
    /// # Errors
    /// Rejects detached or multi/no-result instructions and incompatible facts.
    pub fn set_inst_facts(&mut self, inst: Inst, facts: crate::ValueFacts) -> Result<(), String> {
        if self.is_removed(inst) {
            return Err("result facts require an inserted instruction".into());
        }
        let [value] = self.inst_results(inst) else {
            return Err("result facts require exactly one result".into());
        };
        facts.validate(self.value_type(*value))?;
        if facts.is_unknown() {
            self.inst_facts.remove(&inst);
        } else {
            self.inst_facts.insert(inst, facts);
        }
        Ok(())
    }

    /// Forget a result promise after a rewrite or a change of scope.
    pub fn clear_inst_facts(&mut self, inst: Inst) {
        self.inst_facts.remove(&inst);
    }

    /// Combine trusted declaration promises with this call's own promises.
    /// This does not infer body effects or permit call motion, removal or duplication.
    pub fn effective_call_contract(&self, inst: Inst) -> Option<crate::CallContract> {
        let declared = match self.inst_data(inst) {
            InstData::Call { func, .. }
            | InstData::Invoke { func, .. }
            | InstData::ReturnCall { func, .. } => self.callee(*func).attrs.contract.clone(),
            InstData::CallIndirect { .. } | InstData::ReturnCallIndirect { .. } => {
                crate::CallContract::default()
            }
            _ => return None,
        };
        Some(match self.call_contract(inst) {
            Some(site) => declared.intersect(site),
            None => declared,
        })
    }

    /// The source location `inst` was compiled from, if known.
    #[inline]
    pub fn inst_loc(&self, inst: Inst) -> Option<SourceLoc> {
        assert!(inst.index() < self.insts.len());
        match *self.inst_locs.get(inst.index())? {
            0 => None,
            n => Some(self.locs[n as usize - 1]),
        }
    }

    /// The first known instruction location in layout order. Removed
    /// instructions and locations cleared by a rewrite do not count.
    pub fn first_inst_loc(&self) -> Option<SourceLoc> {
        if self.inst_locs.is_empty() {
            return None;
        }
        self.layout_insts()
            .find_map(|(_, inst)| self.inst_loc(inst))
    }

    /// Every location an instruction has been given, including removed
    /// ones, possibly repeated.
    pub fn locs(&self) -> &[SourceLoc] {
        &self.locs
    }

    /// Updates the source file indices after moving this function to another module.
    pub fn remap_source_files(&mut self, map: impl Fn(SourceFile) -> SourceFile) {
        for loc in self.debug_loc.iter_mut().chain(&mut self.locs) {
            loc.file = map(loc.file);
        }
    }

    pub fn set_inst_loc(&mut self, inst: Inst, loc: Option<SourceLoc>) {
        assert!(inst.index() < self.insts.len());
        let index = match loc {
            None if inst.index() >= self.inst_locs.len() => return,
            None => 0,
            Some(loc) => {
                // Instructions mostly come in runs from one source line.
                if self.locs.last() != Some(&loc) {
                    self.locs.push(loc);
                    u32::try_from(self.locs.len()).expect("location index overflow");
                }
                self.locs.len() as u32
            }
        };
        if self.inst_locs.len() <= inst.index() {
            self.inst_locs.resize(inst.index() + 1, 0);
        }
        self.inst_locs[inst.index()] = index;
    }

    /// Takes `block` and its instructions out of the layout. Nothing may
    /// branch to it any more.
    pub fn remove_block(&mut self, block: Block) {
        assert_ne!(
            self.entry_block(),
            Some(block),
            "cannot remove the entry block"
        );
        let data = &mut self.blocks[block];
        for &inst in self.block_insts.get(data.insts) {
            self.insts[inst].block = NO_BLOCK;
            self.call_contracts.remove(&inst);
            self.inst_facts.remove(&inst);
        }
        let removed = data.insts.len();
        self.block_insts.free(&mut data.insts);
        data.valid = 0;
        if std::mem::replace(&mut data.in_layout, false) {
            self.layout_len -= removed;
            // A block is in the layout once; the blocks after it move up
            // in one copy.
            let index = self.layout.iter().position(|&b| b == block);
            self.layout.remove(index.expect("a block in the layout"));
        }
        self.cfg_stamp.changed();
    }

    /// [`Function::remove_block`] for each of `blocks`, with one pass over
    /// the layout instead of one per block.
    pub fn remove_blocks(&mut self, blocks: &[Block]) {
        if blocks.is_empty() {
            return;
        }
        for &block in blocks {
            assert_ne!(
                self.entry_block(),
                Some(block),
                "cannot remove the entry block"
            );
            let data = &mut self.blocks[block];
            for &inst in self.block_insts.get(data.insts) {
                self.insts[inst].block = NO_BLOCK;
                self.call_contracts.remove(&inst);
                self.inst_facts.remove(&inst);
            }
            let removed = data.insts.len();
            self.block_insts.free(&mut data.insts);
            data.valid = 0;
            if std::mem::replace(&mut data.in_layout, false) {
                self.layout_len -= removed;
            }
        }
        let blocks = &self.blocks;
        self.layout.retain(|&b| blocks[b].in_layout);
        self.cfg_stamp.changed();
    }

    /// Identifies the inputs of the control-flow graph: the block count, the
    /// layout, and each block's last instruction. The first read after a
    /// change to them takes a stamp no function has had before, so functions
    /// with equal stamps (a function and its unchanged clones) have equal
    /// CFGs. Mutable access to a block's last instruction counts as a change.
    #[inline]
    pub fn cfg_stamp(&self) -> u64 {
        self.cfg_stamp.get()
    }

    /// Stable per-instance identity for caching analyses across moves (such as
    /// `Module::functions` reallocations). Clones receive a fresh identity.
    #[inline]
    pub fn id(&self) -> FunctionId {
        self.identity.get()
    }

    /// Returns this function's identity if [`Self::id`] has already been
    /// requested, without allocating a new ID.
    #[inline]
    pub fn assigned_id(&self) -> Option<FunctionId> {
        self.identity.assigned()
    }

    /// Hashes the state a pass can observably change: the signature, linkage,
    /// layout, block parameters, each laid-out instruction with its results
    /// and location, value aliases, stack slots, per-instruction contracts and
    /// facts, restrict contracts and debug variables. Removed instructions,
    /// unaliased values and the callee, data and signature tables are
    /// excluded, so scratch entities a pass creates and abandons do not count.
    /// The pass manager compares it to catch a pass that edits a function but
    /// reports no change. Equal states hash equally; the value is not stable
    /// across builds.
    pub fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = crate::fxhash::FxHasher::default();
        self.sig.hash(&mut h);
        self.restrict_params.hash(&mut h);
        (
            self.local,
            self.unit_role,
            self.program_cycle,
            self.weak_odr,
            self.hidden,
        )
            .hash(&mut h);
        self.personality.hash(&mut h);
        self.layout.hash(&mut h);
        for &block in &self.layout {
            for &param in self.block_params(block) {
                (param, self.values[param].ty).hash(&mut h);
            }
            for &inst in self.block_insts(block) {
                inst.hash(&mut h);
                self.insts[inst].data.hash(&mut h);
                self.inst_results(inst).hash(&mut h);
                self.inst_loc(inst)
                    .map(|l| (l.file, l.line, l.col, l.scope))
                    .hash(&mut h);
            }
        }
        for (value, data) in self.values.iter() {
            if let ValueDef::Alias(target) = data.def {
                (value, target).hash(&mut h);
            }
        }
        for (slot, data) in self.stack_slots.iter() {
            (slot, data.size, data.align).hash(&mut h);
        }
        self.call_contracts.hash(&mut h);
        self.inst_facts.hash(&mut h);
        for var in &self.debug_values {
            var.hash(&mut h);
        }
        for var in &self.debug_vars {
            (
                &var.name,
                var.ty,
                var.slot,
                var.indirect,
                var.param,
                var.scope,
            )
                .hash(&mut h);
        }
        h.finish()
    }

    /// Whether `block` is in the layout.
    #[inline]
    pub fn is_block_inserted(&self, block: Block) -> bool {
        self.blocks[block].in_layout
    }

    /// Removes parameter `index` of `block` and returns its value, which
    /// must be unused (or replaced). Branches to `block` still pass the
    /// argument; the caller removes it from each of them.
    pub fn remove_block_param(&mut self, block: Block, index: usize) -> Value {
        let value = self
            .block_values
            .remove(&mut self.blocks[block].params, index);
        self.renumber_block_params(block, index);
        value
    }

    /// Retains the selected parameters in order. The caller must replace
    /// uses of discarded parameters and filter incoming arguments with the
    /// same mask. Removing an entry parameter clears its argument contracts.
    ///
    /// # Panics
    ///
    /// Panics before mutation if the mask length differs from the parameter count.
    pub fn retain_block_params(&mut self, block: Block, keep: &[bool]) {
        assert_eq!(self.block_params(block).len(), keep.len());
        let Some(first) = keep.iter().position(|&yes| !yes) else {
            return;
        };
        let mut mask = keep.iter();
        self.block_values
            .retain(&mut self.blocks[block].params, |_| *mask.next().unwrap());
        self.renumber_block_params(block, first);
    }

    fn renumber_block_params(&mut self, block: Block, index: usize) {
        if self.entry_block() == Some(block) {
            self.attrs.contract.parameters.clear();
            self.attrs.contract.parameter_ranges.clear();
            self.restrict_params.clear();
        }
        let params = self.block_values.get(self.blocks[block].params);
        for (n, &param) in params.iter().enumerate().skip(index) {
            if matches!(self.values[param].def, ValueDef::Param(..)) {
                self.values[param].def = ValueDef::Param(block, n as u32);
            }
        }
    }

    /// Makes every use of `old` read `new` instead. `old`'s defining
    /// instruction is left in place; dead code removal deletes it.
    pub fn replace_all_uses(&mut self, old: Value, new: Value) {
        let new = self.resolve(new);
        assert_ne!(new, old, "alias cycle");
        assert_eq!(self.value_type(old), self.value_type(new), "type mismatch");
        self.values[old].def = ValueDef::Alias(new);
    }

    /// The slot a `lifetime_start` or `lifetime_end` names, or `None` for any
    /// other instruction. In verified IR every marker's operand is the
    /// `stack_addr` of a fixed slot. A marker acts on the whole slot as a write
    /// of indeterminate bytes that does not capture its address.
    #[inline]
    pub fn lifetime_marker_slot(&self, inst: Inst) -> Option<StackSlot> {
        let InstData::Intrinsic { args, .. } = self.inst_data(inst) else {
            return None;
        };
        if !self.inst_data(inst).is_lifetime_marker() {
            return None;
        }
        let ValueDef::Result(address, 0) = self.value_def(self.resolve(*args.first()?)) else {
            return None;
        };
        match *self.inst_data(address) {
            InstData::StackAddr { slot } => Some(slot),
            _ => None,
        }
    }

    /// Compresses value alias chains and rewrites every laid-out instruction
    /// operand in place to its resolved value in one linear pass.
    ///
    /// Preserves call contracts, result facts, source locations, CFG stamp,
    /// and value handles (`resolve(v)` still yields the same root value, in
    /// one hop). Unverified cyclic aliases are left untouched so the verifier
    /// still reports them. Returns whether any alias chain or operand changed.
    pub fn compress_aliases(&mut self) -> bool {
        let mut changed = false;
        let mut has_aliases = false;
        let max_steps = self.values.len();
        for i in 0..self.values.len() {
            let v = Value::new(i);
            let ValueDef::Alias(next) = self.values[v].def else {
                continue;
            };
            has_aliases = true;
            if !matches!(self.values[next].def, ValueDef::Alias(_)) {
                continue;
            }
            let mut target = next;
            let mut steps = 0;
            while let ValueDef::Alias(n) = self.values[target].def {
                target = n;
                steps += 1;
                if steps >= max_steps {
                    break;
                }
            }
            if matches!(self.values[target].def, ValueDef::Alias(_)) {
                // Unverified cycle: leave untouched for the verifier.
                continue;
            }
            let mut cur = v;
            while let ValueDef::Alias(n) = self.values[cur].def {
                if n == target {
                    break;
                }
                self.values[cur].def = ValueDef::Alias(target);
                changed = true;
                cur = n;
            }
        }
        if has_aliases {
            let values = &self.values;
            for &block in &self.layout {
                for &inst in self.block_insts.get(self.blocks[block].insts) {
                    self.insts[inst].data.for_each_operand_mut(|op| {
                        if let ValueDef::Alias(target) = values[*op].def
                            && !matches!(values[target].def, ValueDef::Alias(_))
                        {
                            *op = target;
                            changed = true;
                        }
                    });
                }
            }
        }
        changed
    }

    /// Follows aliases to the value that is actually defined.
    #[inline]
    pub fn resolve(&self, mut value: Value) -> Value {
        while let ValueDef::Alias(next) = self.values[value].def {
            value = next;
        }
        value
    }

    /// Makes room for about this many more instructions, values and
    /// blocks, for a builder that can estimate the function's size.
    pub fn reserve(&mut self, insts: usize, values: usize, blocks: usize) {
        self.insts.reserve(insts);
        self.values.reserve(values);
        self.result_pool.reserve(values);
        self.blocks.reserve(blocks);
        self.layout.reserve(blocks);
    }

    /// Number of values ever created; value indices are below this.
    #[inline]
    pub fn num_values(&self) -> usize {
        self.values.len()
    }

    /// Number of instructions ever created; instruction indices are below
    /// this.
    #[inline]
    pub fn num_insts(&self) -> usize {
        self.insts.len()
    }

    /// Number of blocks ever created; block indices are below this.
    #[inline]
    pub fn num_blocks(&self) -> usize {
        self.blocks.len()
    }

    #[inline]
    pub fn entry_block(&self) -> Option<Block> {
        self.layout.first().copied()
    }

    #[inline]
    pub fn blocks(&self) -> impl Iterator<Item = Block> + '_ {
        self.layout.iter().copied()
    }

    #[inline]
    pub fn block_params(&self, block: Block) -> &[Value] {
        self.block_values.get(self.blocks[block].params)
    }

    /// Bounded proof for the initial tagged-va_arg policy. Only a direct local
    /// va_list initialized by this signature's va_start in the same block is
    /// accepted. Calls and potentially aliasing writes break the proof. A
    /// bounded write wholly inside a distinct local slot is disjoint, including
    /// private spills inserted by vector legalization.
    pub fn has_x86_va_arg_provenance(&self, inst: Inst, abi: X86VectorAbi) -> bool {
        if self.sig.cc != CallConv::C || !self.sig.variadic || self.sig.x86_vector_abi != Some(abi)
        {
            return false;
        }
        let (InstData::VaArg { list, .. } | InstData::AggregateVaArg { list, .. }) =
            self.inst_data(inst)
        else {
            return false;
        };
        let list = self.resolve(*list);
        let ValueDef::Result(address, _) = self.value_def(list) else {
            return false;
        };
        let InstData::StackAddr { slot } = self.inst_data(address) else {
            return false;
        };
        if !self
            .stack_slots()
            .any(|(s, d)| s == *slot && d.size >= 24 && d.align >= 8)
        {
            return false;
        }
        if matches!(self.inst_data(inst), InstData::AggregateVaArg { home, .. } if home == slot) {
            return false;
        }
        // Follow only constant in-bounds offsets from an actual local slot.
        // Unknown pointers, negative offsets, oversized writes and long chains
        // remain unproven. This also keeps backend-inserted private lane spills
        // from invalidating an otherwise verified current-signature va_list.
        let disjoint_store = |value: Value, mut addr: Value| {
            let Some(width) = self.value_type(self.resolve(value)).bytes() else {
                return false;
            };
            let mut offset = 0i64;
            for _ in 0..32 {
                let ValueDef::Result(at, _) = self.value_def(self.resolve(addr)) else {
                    return false;
                };
                match self.inst_data(at) {
                    InstData::StackAddr { slot: other } => {
                        return *other != *slot
                            && offset >= 0
                            && self.stack_slots().any(|(s, d)| {
                                s == *other
                                    && offset
                                        .checked_add(i64::from(width))
                                        .is_some_and(|end| end <= i64::from(d.size))
                            });
                    }
                    InstData::Binary {
                        op: crate::BinaryOp::Ptradd,
                        args,
                    } => {
                        let ValueDef::Result(constant, _) = self.value_def(self.resolve(args[1]))
                        else {
                            return false;
                        };
                        let InstData::Iconst { imm, .. } = self.inst_data(constant) else {
                            return false;
                        };
                        let Some(sum) = offset.checked_add(*imm) else {
                            return false;
                        };
                        offset = sum;
                        addr = args[0];
                    }
                    _ => return false,
                }
            }
            false
        };
        let mut initialized = false;
        for &before in self.block_insts(self.inst_block(inst)) {
            if before == inst {
                return initialized;
            }
            let data = self.inst_data(before);
            match data {
                InstData::Intrinsic {
                    id: crate::Intrinsic::VaStart,
                    args,
                } if args.first().is_some_and(|&v| self.resolve(v) == list) => initialized = true,
                InstData::AggregateVaArg {
                    list: other, home, ..
                } if self.resolve(*other) == list && home == slot => initialized = false,
                InstData::VaArg { list: other, .. }
                | InstData::AggregateVaArg { list: other, .. }
                    if self.resolve(*other) == list => {}
                InstData::Store { value, addr, .. } if disjoint_store(*value, *addr) => {}
                _ if data.memory_effects().may_write() => initialized = false,
                _ => {}
            }
        }
        false
    }

    #[inline]
    pub fn block_insts(&self, block: Block) -> &[Inst] {
        self.block_insts.get(self.blocks[block].insts)
    }

    #[inline]
    pub fn inst_data(&self, inst: Inst) -> &InstData {
        &self.insts[inst].data
    }

    #[inline]
    pub fn inst_results(&self, inst: Inst) -> &[Value] {
        let range = self.insts[inst].results.as_range();
        debug_assert!(range.end <= self.result_pool.len());
        // SAFETY: `create_inst` gives a node its range only once nothing
        // can stop it filling that range in, and the pool never shrinks.
        unsafe { self.result_pool.get_unchecked(range) }
    }

    /// The block containing `inst`. Panics if it was removed.
    #[inline]
    pub fn inst_block(&self, inst: Inst) -> Block {
        self.insts[inst].block().expect("instruction was removed")
    }

    /// The block containing `inst`, unless it was removed.
    #[inline]
    pub(crate) fn inst_block_if_placed(&self, inst: Inst) -> Option<Block> {
        self.insts[inst].block()
    }

    /// Every instruction in the layout, block by block.
    #[inline]
    pub fn layout_insts(&self) -> impl Iterator<Item = (Block, Inst)> + '_ {
        LayoutInsts {
            func: self,
            blocks: self.layout.iter(),
            block: Block::new(0),
            insts: [].iter(),
            remaining: self.layout_len,
        }
    }

    /// Whether `value` is still defined: by an instruction in the layout,
    /// or as a parameter its block still has. Aliases resolve first.
    pub fn is_value_defined(&self, value: Value) -> bool {
        match self.value_def(self.resolve(value)) {
            ValueDef::Result(inst, _) => !self.is_removed(inst),
            ValueDef::Param(block, n) => {
                self.is_block_inserted(block)
                    && self.block_params(block).get(n as usize) == Some(&self.resolve(value))
            }
            ValueDef::Alias(_) => unreachable!("resolved"),
        }
    }

    /// The single result of `inst`. Panics if it has none.
    #[inline]
    pub fn first_result(&self, inst: Inst) -> Value {
        self.inst_results(inst)[0]
    }

    #[inline]
    pub fn value_type(&self, value: Value) -> Type {
        self.values[value].ty
    }

    /// Types in the value table, including values from removed instructions.
    #[inline]
    pub fn value_types(&self) -> impl Iterator<Item = Type> + '_ {
        self.values.iter().map(|(_, value)| value.ty)
    }

    #[inline]
    pub fn value_def(&self, value: Value) -> ValueDef {
        self.values[value].def
    }
}

/// [`Function::layout_insts`]: a flattened walk that knows its length, so
/// collecting it allocates once.
struct LayoutInsts<'a> {
    func: &'a Function,
    blocks: std::slice::Iter<'a, Block>,
    block: Block,
    insts: std::slice::Iter<'a, Inst>,
    remaining: usize,
}

impl Iterator for LayoutInsts<'_> {
    type Item = (Block, Inst);

    #[inline]
    fn next(&mut self) -> Option<(Block, Inst)> {
        loop {
            if let Some(&inst) = self.insts.next() {
                self.remaining -= 1;
                return Some((self.block, inst));
            }
            let Some(&block) = self.blocks.next() else {
                debug_assert_eq!(self.remaining, 0, "layout length is stale");
                return None;
            };
            self.block = block;
            // SAFETY: the layout only holds blocks `create_block` made.
            let lists = unsafe { self.func.blocks.get_unchecked(block) };
            self.insts = self.func.block_insts.get(lists.insts).iter();
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }

    /// The length is known, so counting walks nothing.
    #[inline]
    fn count(self) -> usize {
        self.remaining
    }
}

impl ExactSizeIterator for LayoutInsts<'_> {}

/// The first entry of `arena` whose key is `key`, or else the hash to index
/// a new entry under (0 while the arena is scanned). Builds `index` once the
/// arena is big enough.
#[inline]
fn find_entry<K: EntityRef, V, Q: std::hash::Hash + PartialEq + ?Sized>(
    arena: &Arena<K, V>,
    index: &mut KeyIndex,
    key: &Q,
    key_of: impl Fn(&V) -> &Q,
) -> Result<K, u32> {
    if arena.len() < KeyIndex::FROM {
        return match arena.iter().find(|(_, v)| key_of(v) == key) {
            Some((k, _)) => Ok(k),
            None => Err(0),
        };
    }
    if index.len() != arena.len() {
        index.rebuild(
            arena.len(),
            arena.iter().map(|(_, v)| KeyIndex::hash_of(key_of(v))),
        );
    }
    let hash = KeyIndex::hash_of(key);
    match index.find(hash, |i| key_of(&arena[K::new(i)]) == key) {
        Some(i) => Ok(K::new(i)),
        None => Err(hash),
    }
}

impl fmt::Display for Function {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "func {}{}{}",
            crate::data::Global(&self.name),
            self.sig,
            self.attrs
        )?;
        if !self.restrict_params.is_empty() {
            f.write_str(" restrict_params(")?;
            write_list(f, self.restrict_params.iter())?;
            f.write_str(")")?;
        }
        if self.local {
            f.write_str(" local")?;
        }
        if self.weak_odr {
            f.write_str(" weak_odr")?;
        }
        if self.hidden {
            f.write_str(" hidden")?;
        }
        if let Some(personality) = &self.personality {
            write!(f, " personality {}", crate::data::Global(personality))?;
        }
        f.write_str(" {\n")?;
        for (ss, data) in self.stack_slots() {
            writeln!(
                f,
                "    {ss} = stack_slot {}, align {}",
                data.size, data.align
            )?;
        }
        if let Some(ty) = self.debug_return {
            writeln!(f, "    dreturn {ty}")?;
        }
        if let Some(loc) = self.debug_loc {
            writeln!(f, "    dloc {loc}")?;
        }
        for (i, parent) in self.debug_scopes.iter().enumerate() {
            write!(
                f,
                "    dscope {}",
                <crate::DebugScope as crate::EntityRef>::new(i)
            )?;
            if let Some(parent) = parent {
                write!(f, " in {parent}")?;
            }
            f.write_str("\n")?;
        }
        for var in &self.debug_vars {
            writeln!(f, "    {var}")?;
        }
        for var in &self.debug_values {
            let value = var.live_value(self);
            writeln!(f, "    {}", crate::debug::DebugValueLine(var, value))?;
        }

        for block in self.blocks() {
            write!(f, "{block}")?;
            let params = self.block_params(block);
            if !params.is_empty() {
                f.write_str("(")?;
                for (i, &param) in params.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{param}: {}", self.value_type(param))?;
                }
                f.write_str(")")?;
            }
            f.write_str(":\n")?;
            for &inst in self.block_insts(block) {
                f.write_str("    ")?;
                self.write_inst(f, inst)?;
                if let Some(loc) = self.inst_loc(inst) {
                    write!(f, " !{loc}")?;
                }
                f.write_str("\n")?;
            }
        }
        f.write_str("}\n")
    }
}

impl Function {
    /// Formats one instruction the way the printer does, e.g. `v3 = iadd v1, v2`.
    pub fn display_inst(&self, inst: Inst) -> impl fmt::Display + '_ {
        struct DisplayInst<'a>(&'a Function, Inst);
        impl fmt::Display for DisplayInst<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.write_inst(f, self.1)
            }
        }
        DisplayInst(self, inst)
    }

    /// Appends exactly what [`Self::display_inst`] prints to `out`, without
    /// formatting machinery; codegen writes one per assembly comment.
    pub fn write_inst_to<W: fmt::Write + ?Sized>(&self, out: &mut W, inst: Inst) -> fmt::Result {
        self.write_inst(out, inst)
    }

    fn write_inst<W: fmt::Write + ?Sized>(&self, f: &mut W, inst: Inst) -> fmt::Result {
        // Codegen prints every instruction as an assembly comment. Write the
        // pieces directly rather than nesting `write!`, which re-enters
        // `fmt::write` for every operand; mnemonics come from `write_name`.
        let results = self.inst_results(inst);
        if !results.is_empty() {
            write_values(f, results.iter().copied())?;
            f.write_str(" = ")?;
        }
        // Operands are printed resolved, so aliases never show up in text.
        let v = |value: Value| self.resolve(value);
        match self.inst_data(inst) {
            InstData::Iconst { ty, imm } => {
                f.write_str("iconst.")?;
                write_name(f, Name::Type(*ty))?;
                f.write_str(" ")?;
                write_decimal(f, "", imm.is_negative(), imm.unsigned_abs())
            }
            InstData::F80const {
                significand,
                sign_exp,
            } => {
                write!(f, "fconst.f80 {sign_exp:#06x}, {significand:#018x}")
            }
            InstData::Fconst { ty, bits } => {
                write!(f, "fconst.{ty} {}", crate::inst::float_text(*ty, *bits))
            }
            InstData::StackAddr { slot } => {
                f.write_str("stack_addr ")?;
                write_decimal(f, "ss", false, crate::EntityRef::index(*slot) as u64)
            }
            InstData::Call { func, args: a } => {
                write!(f, "call {}", crate::data::Global(&self.callees[*func].name))?;
                f.write_str("(")?;
                self.write_call_args(f, a)?;
                f.write_str(")")
            }
            InstData::SymbolAddr { symbol } => {
                write!(
                    f,
                    "symbol_addr {}",
                    crate::data::Global(self.symbol_name(*symbol))
                )
            }
            InstData::Invoke {
                func,
                args: a,
                dests,
            } => {
                write!(
                    f,
                    "invoke {}",
                    crate::data::Global(&self.callees[*func].name)
                )?;
                f.write_str("(")?;
                self.write_call_args(f, a)?;
                f.write_str("), ")?;
                self.write_block_call(f, &dests[0])?;
                f.write_str(", ")?;
                self.write_block_call(f, &dests[1])
            }
            InstData::LandingPad { clauses } => {
                f.write_str("landingpad")?;
                for (i, clause) in clauses.iter().enumerate() {
                    f.write_str(if i == 0 { " " } else { ", " })?;
                    match clause {
                        Clause::Catch(Some(typeinfo)) => write!(
                            f,
                            "catch {}",
                            crate::data::Global(&self.data_symbols[*typeinfo])
                        )?,
                        Clause::Catch(None) => f.write_str("catch null")?,
                        Clause::Cleanup => f.write_str("cleanup")?,
                    }
                }
                Ok(())
            }
            InstData::EhTypeid { typeinfo } => {
                write!(
                    f,
                    "eh_typeid {}",
                    crate::data::Global(&self.data_symbols[*typeinfo])
                )
            }
            InstData::ReturnCall { func, args: a } => {
                write!(
                    f,
                    "return_call {}",
                    crate::data::Global(&self.callees[*func].name)
                )?;
                f.write_str("(")?;
                self.write_call_args(f, a)?;
                f.write_str(")")
            }
            InstData::ReturnCallIndirect {
                sig,
                callee,
                args: a,
            } => {
                f.write_str("return_call_indirect ")?;
                write_value(f, v(*callee))?;
                f.write_str("(")?;
                self.write_call_args(f, a)?;
                write!(f, ") : {}", self.signatures[*sig])
            }
            InstData::CallIndirect {
                sig,
                callee,
                args: a,
            } => {
                f.write_str("call_indirect ")?;
                write_value(f, v(*callee))?;
                f.write_str("(")?;
                self.write_call_args(f, a)?;
                write!(f, ") : {}", self.signatures[*sig])
            }
            InstData::Intrinsic { id, args: a } => {
                write!(f, "intrinsic {id}(")?;
                self.write_args(f, a)?;
                f.write_str(")")
            }
            InstData::X86RflagsRegion { plan, args: a } => {
                write!(
                    f,
                    "x86_rflags_region terminal {}(",
                    Quoted(plan.to_string().as_bytes())
                )?;
                self.write_args(f, a)?;
                f.write_str(")")
            }
            InstData::InlineAsm { asm, args: a } => {
                f.write_str("asm ")?;
                write!(f, "{}", Quoted(asm.template.as_bytes()))?;
                f.write_str(", ")?;
                write!(f, "{}", Quoted(asm.constraints().as_bytes()))?;
                f.write_str("(")?;
                self.write_args(f, a)?;
                f.write_str(")")?;
                match &asm.outputs[..] {
                    [] => Ok(()),
                    [(_, ty)] => write!(f, " -> {ty}"),
                    outputs => {
                        f.write_str(" -> (")?;
                        write_list(f, outputs.iter().map(|(_, ty)| ty))?;
                        f.write_str(")")
                    }
                }
            }
            InstData::Trap => f.write_str("trap"),
            InstData::VectorSplat { ty, arg } => {
                f.write_str("vsplat.")?;
                write_name(f, Name::Type(*ty))?;
                f.write_str(" ")?;
                write_value(f, v(*arg))
            }
            InstData::Neon { op, ty, args } => {
                write!(f, "{op}.")?;
                write_name(f, Name::Type(*ty))?;
                f.write_str("(")?;
                self.write_args(f, args)?;
                f.write_str(")")
            }
            InstData::VectorReduce { op, arg } => {
                write!(f, "{op} ")?;
                write_value(f, v(*arg))
            }
            InstData::VectorUnary { op, arg } => {
                f.write_str("v")?;
                write_name(f, Name::Unary(*op))?;
                f.write_str(" ")?;
                write_value(f, v(*arg))
            }
            InstData::VectorBinary { op, args: a } => {
                write_name(f, Name::Vector(*op))?;
                f.write_str(" ")?;
                self.write_args(f, a)
            }
            InstData::VectorExtract { arg, lane } => {
                f.write_str("vextract ")?;
                write_value(f, v(*arg))?;
                f.write_str(", ")?;
                write_decimal(f, "", false, u64::from(*lane))
            }
            InstData::VectorInsert { args: a, lane } => {
                f.write_str("vinsert ")?;
                self.write_args(f, a)?;
                f.write_str(", ")?;
                write_decimal(f, "", false, u64::from(*lane))
            }
            InstData::VectorShuffle { args: a, lanes } => {
                f.write_str("vshuffle ")?;
                self.write_args(f, a)?;
                f.write_str(", [")?;
                write_list(f, lanes.iter())?;
                f.write_str("]")
            }
            InstData::VectorIcmp { cond, args: a } => {
                f.write_str("vicmp.")?;
                write_name(f, Name::IntCC(*cond))?;
                f.write_str(" ")?;
                self.write_args(f, a)
            }
            InstData::VectorFcmp { cond, args: a } => {
                f.write_str("vfcmp.")?;
                write_name(f, Name::FloatCC(*cond))?;
                f.write_str(" ")?;
                self.write_args(f, a)
            }
            InstData::VectorSelect { args: a } => {
                f.write_str("vselect ")?;
                self.write_args(f, a)
            }
            InstData::Unary { op, arg } => {
                write_name(f, Name::Unary(*op))?;
                f.write_str(" ")?;
                write_value(f, v(*arg))
            }
            InstData::Binary { op, args: a } => {
                write_name(f, Name::Binary(*op))?;
                f.write_str(" ")?;
                self.write_args(f, a)
            }
            InstData::Overflow { op, args: a } => {
                write_name(f, Name::Overflow(*op))?;
                f.write_str(" ")?;
                self.write_args(f, a)
            }
            InstData::Fma { args: a } => {
                f.write_str("fma ")?;
                self.write_args(f, a)
            }
            InstData::Select { args: a } => {
                f.write_str("select ")?;
                self.write_args(f, a)
            }
            InstData::Convert { op, ty, arg } => {
                write_name(f, Name::Convert(*op))?;
                f.write_str(".")?;
                write_name(f, Name::Type(*ty))?;
                f.write_str(" ")?;
                write_value(f, v(*arg))
            }
            InstData::Icmp { cond, args: a } => {
                f.write_str("icmp.")?;
                write_name(f, Name::IntCC(*cond))?;
                f.write_str(" ")?;
                self.write_args(f, a)
            }
            InstData::Fcmp { cond, args: a } => {
                f.write_str("fcmp.")?;
                write_name(f, Name::FloatCC(*cond))?;
                f.write_str(" ")?;
                self.write_args(f, a)
            }
            InstData::Load { ty, addr, flags } => {
                f.write_str("load.")?;
                write_name(f, Name::Type(*ty))?;
                f.write_str(" ")?;
                write_flags(f, flags)?;
                write_value(f, v(*addr))
            }
            InstData::AggregateVaArg {
                layout,
                list,
                home,
                x86_vector_abi,
            } => {
                write!(f, "va_arg_aggregate {layout}, ")?;
                write_value(f, v(*list))?;
                write!(f, ", {home}")?;
                if let Some(abi) = x86_vector_abi {
                    write!(
                        f,
                        " x86_vector_abi({})",
                        match abi {
                            X86VectorAbi::Gnu => "gnu",
                            X86VectorAbi::Clang => "clang",
                        }
                    )?;
                }
                Ok(())
            }
            InstData::VaArg {
                ty,
                list,
                x86_vector_abi,
            } => {
                f.write_str("va_arg.")?;
                write_name(f, Name::Type(*ty))?;
                f.write_str(" ")?;
                write_value(f, v(*list))?;
                if let Some(abi) = x86_vector_abi {
                    write!(
                        f,
                        " x86_vector_abi({})",
                        match abi {
                            X86VectorAbi::Gnu => "gnu",
                            X86VectorAbi::Clang => "clang",
                        }
                    )?;
                }
                Ok(())
            }
            InstData::Store { value, addr, flags } => {
                f.write_str("store ")?;
                write_flags(f, flags)?;
                write_value(f, v(*value))?;
                f.write_str(", ")?;
                write_value(f, v(*addr))
            }
            InstData::AtomicLoad { ty, ordering, addr } => {
                write!(f, "atomic_load.{ty} {ordering} {}", v(*addr))
            }
            InstData::AtomicStore {
                ordering,
                value,
                addr,
            } => write!(f, "atomic_store {ordering} {}, {}", v(*value), v(*addr)),
            InstData::AtomicRmw {
                op,
                ordering,
                args: a,
            } => {
                write!(f, "atomic_rmw.{op} {ordering} {}, {}", v(a[0]), v(a[1]))
            }
            InstData::AtomicCas {
                success,
                failure,
                weak,
                args: a,
            } => write!(
                f,
                "atomic_cas {}{success} {failure} {}, {}, {}",
                if *weak { "weak " } else { "" },
                v(a[0]),
                v(a[1]),
                v(a[2])
            ),
            InstData::Fence { ordering } => write!(f, "fence {ordering}"),
            InstData::Jump { dest } => {
                f.write_str("jump ")?;
                self.write_block_call(f, dest)
            }
            InstData::Brif { cond, dests } => {
                f.write_str("brif ")?;
                write_value(f, v(*cond))?;
                f.write_str(", ")?;
                self.write_block_call(f, &dests[0])?;
                f.write_str(", ")?;
                self.write_block_call(f, &dests[1])
            }
            InstData::Switch { arg, dests, cases } => {
                f.write_str("switch ")?;
                write_value(f, v(*arg))?;
                f.write_str(", ")?;
                self.write_block_call(f, &dests[0])?;
                f.write_str(", [")?;
                for (i, (case, dest)) in cases.iter().zip(&dests[1..]).enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{case}: ")?;
                    self.write_block_call(f, dest)?;
                }
                f.write_str("]")
            }
            InstData::Return { args: a } => {
                f.write_str("return")?;
                if !a.is_empty() {
                    f.write_str(" ")?;
                    self.write_args(f, a)?;
                }
                Ok(())
            }
        }?;
        if let Some(contract) = self.call_contract(inst) {
            write!(f, "{contract}")?;
        }
        if let Some(facts) = self.inst_facts(inst) {
            write!(f, "{facts}")?;
        }
        Ok(())
    }

    fn write_call_args<W: fmt::Write + ?Sized>(&self, f: &mut W, args: &CallArgs) -> fmt::Result {
        for (i, &value) in args.iter().enumerate() {
            if i != 0 {
                f.write_str(", ")?;
            }
            write_value(f, self.resolve(value))?;
            if let Some(abi) = args.abi(i) {
                write!(f, " : {abi}")?;
            }
        }
        Ok(())
    }

    fn write_args<W: fmt::Write + ?Sized>(&self, f: &mut W, args: &[Value]) -> fmt::Result {
        write_values(f, args.iter().map(|&a| self.resolve(a)))
    }

    fn write_block_call<W: fmt::Write + ?Sized>(&self, f: &mut W, call: &BlockCall) -> fmt::Result {
        write_decimal(
            f,
            "block",
            false,
            crate::EntityRef::index(call.block) as u64,
        )?;
        if !call.args.is_empty() {
            f.write_str("(")?;
            self.write_args(f, &call.args)?;
            f.write_str(")")?;
        }
        if call.cold {
            f.write_str("[cold]")?;
        }
        Ok(())
    }
}

/// `prefix`, an optional minus sign and the decimal digits of `n` in a single
/// `write_str`, exactly as `Display` prints entities and integers.
fn write_decimal<W: fmt::Write + ?Sized>(
    f: &mut W,
    prefix: &str,
    negative: bool,
    mut n: u64,
) -> fmt::Result {
    if !negative && n < 1000 {
        if !prefix.is_empty() {
            f.write_str(prefix)?;
        }
        return f.write_str(small_decimal(n as usize));
    }
    let mut buf = [0u8; 32];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    if negative {
        i -= 1;
        buf[i] = b'-';
    }
    i -= prefix.len();
    buf[i..i + prefix.len()].copy_from_slice(prefix.as_bytes());
    f.write_str(std::str::from_utf8(&buf[i..]).expect("ASCII digits"))
}

/// Mnemonics and types printed by instructions.
#[derive(Clone, Copy)]
enum Name {
    Type(Type),
    Binary(crate::BinaryOp),
    Unary(crate::UnaryOp),
    Convert(crate::ConvertOp),
    Overflow(crate::OverflowOp),
    IntCC(crate::IntCC),
    FloatCC(crate::FloatCC),
    Vector(crate::VectorBinaryOp),
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Name::Type(x) => x.fmt(f),
            Name::Binary(x) => x.fmt(f),
            Name::Unary(x) => x.fmt(f),
            Name::Convert(x) => x.fmt(f),
            Name::Overflow(x) => x.fmt(f),
            Name::IntCC(x) => x.fmt(f),
            Name::FloatCC(x) => x.fmt(f),
            Name::Vector(x) => x.fmt(f),
        }
    }
}

impl Name {
    /// A dense cache slot: each kind owns 64 consecutive slots.
    fn slot(self) -> usize {
        let (kind, index) = match self {
            Name::Type(ty) => (
                0,
                match ty {
                    Type::I8 => 0,
                    Type::I16 => 1,
                    Type::I32 => 2,
                    Type::I64 => 3,
                    Type::I128 => 4,
                    Type::F32 => 5,
                    Type::F64 => 6,
                    Type::Ptr => 7,
                    Type::F80 => 63,
                    Type::F16 => 62,
                    Type::BF16 => 61,
                    Type::Vector(v) => 8 + v as usize,
                },
            ),
            Name::Binary(x) => (1, x as usize),
            Name::Unary(x) => (2, x as usize),
            Name::Convert(x) => (3, x as usize),
            Name::Overflow(x) => (4, x as usize),
            Name::IntCC(x) => (5, x as usize),
            Name::FloatCC(x) => (6, x as usize),
            Name::Vector(x) => (7, x as usize),
        };
        assert!(index < 64, "too many variants for the name cache");
        kind * 64 + index
    }
}

/// `name`'s `Display` text, remembered so that printing an instruction does
/// not enter `fmt::write` for its mnemonic.
fn write_name<W: fmt::Write + ?Sized>(f: &mut W, name: Name) -> fmt::Result {
    static NAMES: [std::sync::OnceLock<Box<str>>; 8 * 64] =
        [const { std::sync::OnceLock::new() }; 8 * 64];
    f.write_str(NAMES[name.slot()].get_or_init(|| name.to_string().into_boxed_str()))
}

/// A quoted string, as the parser reads it.
struct Quoted<'a>(&'a [u8]);

impl fmt::Display for Quoted<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        crate::data::write_quoted(f, self.0)
    }
}

/// Default flags print nothing; others keep their own `Display`.
fn write_flags<W: fmt::Write + ?Sized>(f: &mut W, flags: &crate::MemoryFlags) -> fmt::Result {
    if *flags == crate::MemoryFlags::default() {
        return Ok(());
    }
    write!(f, "{flags}")
}

/// The decimal text of 0 through 999, back to back.
const SMALL_DECIMALS: &str = {
    const BYTES: [u8; 2890] = {
        let mut bytes = [0u8; 2890];
        let (mut n, mut i) = (0, 0);
        while n < 1000 {
            if n >= 100 {
                bytes[i] = b'0' + (n / 100) as u8;
                i += 1;
            }
            if n >= 10 {
                bytes[i] = b'0' + (n / 10 % 10) as u8;
                i += 1;
            }
            bytes[i] = b'0' + (n % 10) as u8;
            i += 1;
            n += 1;
        }
        bytes
    };
    match std::str::from_utf8(&BYTES) {
        Ok(text) => text,
        Err(_) => panic!("ASCII digits"),
    }
};

/// The decimal text of `n < 1000`, without validating a digit buffer.
fn small_decimal(n: usize) -> &'static str {
    let (start, len) = match n {
        0..10 => (n, 1),
        10..100 => (10 + 2 * (n - 10), 2),
        _ => (190 + 3 * (n - 100), 3),
    };
    &SMALL_DECIMALS[start..start + len]
}

/// `v0` through `v999`, back to back.
const SMALL_VALUES: &str = {
    const BYTES: [u8; 3890] = {
        let mut bytes = [0u8; 3890];
        let (mut n, mut i) = (0, 0);
        while n < 1000 {
            bytes[i] = b'v';
            i += 1;
            if n >= 100 {
                bytes[i] = b'0' + (n / 100) as u8;
                i += 1;
            }
            if n >= 10 {
                bytes[i] = b'0' + (n / 10 % 10) as u8;
                i += 1;
            }
            bytes[i] = b'0' + (n % 10) as u8;
            i += 1;
            n += 1;
        }
        bytes
    };
    match std::str::from_utf8(&BYTES) {
        Ok(text) => text,
        Err(_) => panic!("ASCII digits"),
    }
};

fn write_value<W: fmt::Write + ?Sized>(f: &mut W, value: Value) -> fmt::Result {
    let n = crate::EntityRef::index(value);
    // Short names are one piece of a table rather than prefix and digits.
    let (start, len) = match n {
        0..10 => (2 * n, 2),
        10..100 => (20 + 3 * (n - 10), 3),
        100..1000 => (290 + 4 * (n - 100), 4),
        _ => return write_decimal(f, "v", false, n as u64),
    };
    f.write_str(&SMALL_VALUES[start..start + len])
}

fn write_values<W: fmt::Write + ?Sized>(
    f: &mut W,
    values: impl IntoIterator<Item = Value>,
) -> fmt::Result {
    for (i, value) in values.into_iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        write_value(f, value)?;
    }
    Ok(())
}

fn write_list<W: fmt::Write + ?Sized, T: fmt::Display>(
    f: &mut W,
    items: impl IntoIterator<Item = T>,
) -> fmt::Result {
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        write!(f, "{item}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inst::IntCC;
    use crate::{EntityRef, verify};

    /// `fn sum(p: *const i32, n: i64) -> i64`: sums `n` sign-extended i32s.
    fn build_sum() -> Function {
        let sig = Signature::new(&[Type::Ptr, Type::I64], &[Type::I64]);
        let mut func = Function::new("sum", sig);
        let entry = func.create_block();
        let header = func.create_block();
        let body = func.create_block();
        let exit = func.create_block();
        let end = InsertPoint::End;

        let p = func.append_block_param(entry, Type::Ptr);
        let n = func.append_block_param(entry, Type::I64);
        let zero = func.ins(end(entry)).iconst(Type::I64, 0);
        func.ins(end(entry)).jump(header, &[zero, zero]);

        let i = func.append_block_param(header, Type::I64);
        let acc = func.append_block_param(header, Type::I64);
        let cond = func.ins(end(header)).icmp(IntCC::Ult, i, n);
        func.ins(end(header)).brif(cond, body, &[], exit, &[acc]);

        let four = func.ins(end(body)).iconst(Type::I64, 4);
        let offset = func.ins(end(body)).imul(i, four);
        let addr = func.ins(end(body)).ptradd(p, offset);
        let elem = func.ins(end(body)).load(Type::I32, addr);
        let wide = func.ins(end(body)).sext(Type::I64, elem);
        let acc2 = func.ins(end(body)).iadd(acc, wide);
        let one = func.ins(end(body)).iconst(Type::I64, 1);
        let i2 = func.ins(end(body)).iadd(i, one);
        func.ins(end(body)).jump(header, &[i2, acc2]);

        let result = func.append_block_param(exit, Type::I64);
        func.ins(end(exit)).return_(&[result]);
        func
    }

    fn def_inst(func: &Function, value: Value) -> Inst {
        match func.value_def(value) {
            ValueDef::Result(inst, _) => inst,
            other => panic!("{value} is {other:?}"),
        }
    }

    #[test]
    fn insert_before_and_move() {
        let mut func = build_sum();
        // Hoist `v12 = iconst.i64 1` into the entry block, before its jump.
        let one = Value::new(12);
        let one_inst = def_inst(&func, one);
        let entry = func.entry_block().unwrap();
        let jump = *func.block_insts(entry).last().unwrap();
        func.move_inst(one_inst, InsertPoint::Before(jump));
        // And put a new constant before it.
        let two = func.ins(InsertPoint::Before(one_inst)).iconst(Type::I64, 2);
        let text = func.to_string();
        assert!(
            text.contains(
                "    v2 = iconst.i64 0\n    v15 = iconst.i64 2\n    v12 = iconst.i64 1\n    jump"
            ),
            "{text}"
        );
        assert_eq!(func.inst_block(def_inst(&func, two)), entry);
        verify(&func).unwrap();
    }

    #[test]
    fn moving_a_tail_matches_moving_each_instruction() {
        let mut each = build_sum();
        let mut tail = each.clone();
        let blocks: Vec<_> = each.blocks().collect();
        let (body, exit) = (blocks[2], blocks[3]);
        for &inst in &each.block_insts(body)[3..].to_vec() {
            each.move_inst(inst, InsertPoint::End(exit));
        }
        tail.move_insts_to_end(body, 3, exit);
        assert_eq!(tail.to_string(), each.to_string());
        assert_eq!(tail.block_insts(body), each.block_insts(body));
        assert_eq!(tail.block_insts(exit), each.block_insts(exit));
        let moved = tail.block_insts(exit)[1];
        assert_eq!(tail.inst_block(moved), exit);
        assert_eq!(tail.layout_insts().count(), each.layout_insts().count());
    }

    #[test]
    fn positions_follow_random_edits() {
        let mut func = Function::new("f", Signature::new(&[], &[]));
        let mut blocks = vec![func.create_block()];
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let konst = InstData::Iconst {
            ty: Type::I32,
            imm: 0,
        };
        for step in 0..4000 {
            let placed: Vec<Inst> = func.layout_insts().map(|(_, i)| i).collect();
            let block = blocks[next(blocks.len())];
            match next(9) {
                _ if placed.is_empty() => {
                    func.append_inst(block, konst.clone());
                }
                0 if blocks.len() < 6 => blocks.push(func.create_block()),
                0 | 1 => {
                    func.append_inst(block, konst.clone());
                }
                2 => {
                    let before = placed[next(placed.len())];
                    func.insert_inst(InsertPoint::Before(before), konst.clone());
                }
                3 => func.remove_inst(placed[next(placed.len())]),
                4 => {
                    let inst = placed[next(placed.len())];
                    let at = placed[next(placed.len())];
                    if at != inst {
                        func.move_inst(inst, InsertPoint::Before(at));
                    }
                }
                5 => {
                    let removed: Vec<Inst> = func
                        .block_insts(block)
                        .to_vec()
                        .into_iter()
                        .filter(|_| next(3) == 0)
                        .collect();
                    func.remove_insts(block, &removed);
                }
                6 => {
                    let to = blocks[next(blocks.len())];
                    let len = func.block_insts(block).len();
                    if to != block {
                        func.move_insts_to_end(block, next(len + 1), to);
                    }
                }
                7 => {
                    let start = next(func.block_insts(block).len() + 1);
                    let detached = func.detach_insts(block, start);
                    assert!(detached.iter().all(|&inst| func.is_removed(inst)));
                    func.attach_insts(blocks[next(blocks.len())], &detached);
                    assert_eq!(func.layout_insts().count(), placed.len());
                }
                _ => {
                    let inst = placed[next(placed.len())];
                    func.move_inst(inst, InsertPoint::End(block));
                }
            }
            for &block in &blocks {
                let valid = func.blocks[block].valid as usize;
                let list = func.block_insts(block).to_vec();
                assert!(valid <= list.len());
                for (index, &inst) in list.iter().enumerate() {
                    if index < valid {
                        assert_eq!(func.insts[inst].pos as usize, index);
                    }
                    assert_eq!(func.inst_index(inst), index);
                    if (step + index) % 3 == 0 {
                        assert_eq!(func.position(inst), index);
                    }
                }
            }
        }
        assert!(func.layout_insts().count() > 0);
    }

    #[test]
    fn compaction_drops_removed_instructions_and_keeps_names() {
        let source = "decl @callee(ptr) -> ptr
func @f(ptr, i64) -> i64 {
block0(v0: ptr, v1: i64):
    v2 = iconst.i64 1
    v3 = iadd v1, v2
    v4 = iadd v1, v2
    v5 = iconst.i64 7
    v6 = call @callee(v0) contract(nosync)
    v7 = load.i64 v6 facts(range(0x0, 0x10))
    brif v3, block1(v4, v7), block2
block1(v8: i64, v9: i64):
    v10 = iadd v8, v9
    return v10
block2:
    return v1
block3:
    v11 = iconst.i64 3
    return v11
}
";
        let mut module = crate::parse(source).unwrap();
        let mut func = module.functions.remove(0);
        let value = |n| Value::new(n);
        // An alias chain from a live operand, a dead result and a dead block.
        let duplicate = def_inst(&func, value(4));
        func.replace_all_uses(value(4), value(3));
        func.remove_inst(duplicate);
        func.remove_inst(def_inst(&func, value(5)));
        func.remove_block(Block::new(3));
        // An instruction left in a block outside the layout is dead too.
        let stray = func.append_inst(
            Block::new(3),
            InstData::Iconst {
                ty: Type::I64,
                imm: 5,
            },
        );
        verify(&func).unwrap();
        let live: Vec<Inst> = func.layout_insts().map(|(_, i)| i).collect();
        let text = func.to_string();

        let mut compacted = func.clone();
        assert!(compacted.compact());
        verify(&compacted).unwrap();
        assert_eq!(compacted.to_string(), text);
        // The live instructions, renumbered in order, and one placeholder
        // for the dead results.
        assert_eq!(compacted.num_insts(), live.len() + 1);
        let renumbered: Vec<Inst> = compacted.layout_insts().map(|(_, i)| i).collect();
        assert_eq!(
            renumbered,
            (0..live.len()).map(Inst::new).collect::<Vec<_>>()
        );
        for (&old, &new) in live.iter().zip(&renumbered) {
            assert_eq!(compacted.inst_number(new), old.index() as u32);
            assert_eq!(compacted.inst_name(new), old);
            let mut expected = func.inst_data(old).clone();
            expected.for_each_operand_mut(|op| *op = func.resolve(*op));
            assert_eq!(compacted.inst_data(new), &expected);
            assert_eq!(compacted.inst_results(new), func.inst_results(old));
            assert_eq!(compacted.call_contract(new), func.call_contract(old));
            assert_eq!(compacted.inst_facts(new), func.inst_facts(old));
            let index = compacted.inst_index(new);
            assert_eq!(compacted.block_insts(compacted.inst_block(new))[index], new);
        }
        // Operands in compacted instructions no longer reference aliased values.
        for (_, inst) in compacted.layout_insts() {
            compacted.inst_data(inst).for_each_operand(|op| {
                assert!(!matches!(compacted.value_def(op), ValueDef::Alias(_)));
            });
        }
        assert!(live.iter().any(|&i| func.call_contract(i).is_some()));
        assert!(live.iter().any(|&i| func.inst_facts(i).is_some()));
        // Values keep their handles. Dead ones read as defined by a removed
        // instruction.
        assert_eq!(compacted.num_values(), func.num_values());
        assert_eq!(compacted.resolve(value(4)), value(3));
        for dead in [value(5), value(11), func.first_result(stray)] {
            assert!(!compacted.is_value_defined(dead));
            let ValueDef::Result(placeholder, 0) = compacted.value_def(dead) else {
                panic!("{dead} is {:?}", compacted.value_def(dead));
            };
            assert!(compacted.is_removed(placeholder));
        }
        // New instructions continue the old numbering.
        let block = func.entry_block().unwrap();
        let before = *func.block_insts(block).last().unwrap();
        let at = *compacted.block_insts(block).last().unwrap();
        let added = func.insert_inst(InsertPoint::Before(before), func.inst_data(live[0]).clone());
        let renamed =
            compacted.insert_inst(InsertPoint::Before(at), func.inst_data(live[0]).clone());
        assert_eq!(compacted.inst_name(renamed), added);
        assert_eq!(compacted.to_string(), func.to_string());
        assert!(!compacted.compact());
        // Compacting again keeps the old numbers and a single placeholder.
        compacted.remove_inst(renamed);
        assert!(compacted.compact());
        assert_eq!(compacted.num_insts(), live.len() + 1);
        assert_eq!(
            compacted.inst_name(*compacted.block_insts(block).last().unwrap()),
            before
        );
        verify(&compacted).unwrap();
    }

    #[test]
    fn compress_aliases_flattens_chains_and_rewrites_operands_in_place() {
        let source = "decl @callee(i64) -> i64
func @f(i64) -> i64 {
block0(v0: i64):
    v1 = iconst.i64 1
    v2 = iadd v0, v1
    v3 = iadd v0, v1
    v4 = iadd v0, v1
    v5 = call @callee(v4) contract(nosync)
    v6 = iadd v5, v3 facts(range(0x0, 0x10))
    return v6
}
";
        let mut module = crate::parse(source).unwrap();
        let mut func = module.functions.remove(0);
        let v = Value::new;
        // Build a multi-hop alias chain v4 -> v3 -> v2 by aliasing v4 -> v3, then v3 -> v2.
        func.replace_all_uses(v(4), v(3));
        func.replace_all_uses(v(3), v(2));
        // v4 still points to v3 (2 hops to v2).
        assert_eq!(func.value_def(v(4)), ValueDef::Alias(v(3)));
        assert_eq!(func.value_def(v(3)), ValueDef::Alias(v(2)));
        let call_inst = def_inst(&func, v(5));
        let add_inst = def_inst(&func, v(6));
        let stamp_before = func.cfg_stamp();
        let text_before = func.to_string();

        assert!(func.compress_aliases());
        // Multi-hop alias chain is flattened to 1 hop and operands are rewritten in place.
        assert_eq!(func.value_def(v(4)), ValueDef::Alias(v(2)));
        assert_eq!(func.value_def(v(3)), ValueDef::Alias(v(2)));
        assert_eq!(func.resolve(v(4)), v(2));
        assert_eq!(&func.inst_data(call_inst).call_args().unwrap()[..], &[v(2)]);
        assert_eq!(
            func.inst_data(add_inst),
            &InstData::Binary {
                op: crate::BinaryOp::Iadd,
                args: [v(5), v(2)],
            }
        );
        // Contracts, facts, CFG stamp, and printed IR are preserved.
        assert!(func.call_contract(call_inst).is_some());
        assert!(func.inst_facts(add_inst).is_some());
        assert_eq!(func.cfg_stamp(), stamp_before);
        assert_eq!(func.to_string(), text_before);
        verify(&func).unwrap();
        // Idempotent: a second call reports no changes.
        assert!(!func.compress_aliases());
    }

    #[test]
    fn sparse_locations_follow_layout_and_compaction() {
        let mut f = build_sum();
        let block = f.entry_block().unwrap();
        let first = f.block_insts(block)[0];
        let loc = |line| {
            Some(SourceLoc {
                file: SourceFile::new(0),
                line,
                col: 1,
                scope: None,
            })
        };
        f.set_inst_loc(first, None);
        assert!(f.inst_locs.is_empty());
        let insert = InsertPoint::Before(first);
        let dead = f.insert_inst(insert, InstData::iconst(Type::I64, 7));
        let live = f.insert_inst(insert, InstData::iconst(Type::I64, 8));
        f.set_inst_loc(first, loc(3));
        f.set_inst_loc(live, loc(2));
        f.set_inst_loc(dead, loc(1));
        assert_eq!(f.first_inst_loc(), loc(1));
        f.remove_inst(dead);
        assert_eq!(f.first_inst_loc(), loc(2));
        assert!(f.compact());
        let [live, first, jump] = *f.block_insts(block) else {
            panic!()
        };
        assert_eq!(f.inst_loc(live), loc(2));
        assert_eq!(f.inst_loc(first), loc(3));
        assert_eq!(f.inst_loc(jump), None);
        f.set_inst_loc(live, None);
        assert_eq!(f.first_inst_loc(), loc(3));
        f.remove_inst(live);
        assert!(f.compact());
        f.set_inst_loc(f.block_insts(block)[0], None);
        assert_eq!(f.first_inst_loc(), None);
        assert!(!f.locs().is_empty());
    }

    #[test]
    fn shrinking_keeps_lists_and_room_to_grow() {
        let mut func = build_sum();
        let blocks: Vec<Block> = func.blocks().collect();
        // Leave abandoned room in both pools.
        let extra = func.append_block_param(blocks[0], Type::I64);
        func.remove_block_param(blocks[0], 2);
        func.append_inst(
            blocks[0],
            InstData::Iconst {
                ty: Type::I64,
                imm: 1,
            },
        );
        func.remove_inst(*func.block_insts(blocks[0]).last().unwrap());
        let text = func.to_string();
        let lists: Vec<_> = blocks
            .iter()
            .map(|&b| (func.block_params(b).to_vec(), func.block_insts(b).to_vec()))
            .collect();
        func.shrink_to_fit();
        assert_eq!(func.to_string(), text);
        verify(&func).unwrap();
        for (&b, (params, insts)) in blocks.iter().zip(&lists) {
            assert_eq!(func.block_params(b), &params[..]);
            assert_eq!(func.block_insts(b), &insts[..]);
        }
        // No abandoned or spare room is left.
        let params: usize = blocks.iter().map(|&b| func.block_params(b).len()).sum();
        assert_eq!(func.block_values.buffer_len(), params);
        assert_eq!(func.block_insts.buffer_len(), func.layout_len);
        // Every list can still grow, the first one too.
        let param = func.append_block_param(blocks[1], Type::I64);
        assert_eq!(func.block_params(blocks[1]).last(), Some(&param));
        assert_ne!(param, extra);
        let first = func.block_insts(blocks[0])[0];
        let inst = func.insert_inst(
            InsertPoint::Before(first),
            InstData::Iconst {
                ty: Type::I64,
                imm: 2,
            },
        );
        assert_eq!(func.inst_index(inst), 0);
        assert_eq!(func.inst_index(first), 1);
        assert_eq!(func.block_params(blocks[0]), &lists[0].0[..]);
    }

    #[test]
    fn checked_replacement_matches_raw_edit_and_preserves_results() {
        let mut checked = build_sum();
        let mut raw = checked.clone();
        let inst = checked
            .layout_insts()
            .find_map(|(_, inst)| {
                matches!(
                    checked.inst_data(inst),
                    InstData::Iconst { ty: Type::I64, .. }
                )
                .then_some(inst)
            })
            .unwrap();
        let results = checked.inst_results(inst).to_vec();
        let stamp = checked.cfg_stamp();
        let data = InstData::iconst(Type::I64, 42);
        checked.replace_inst(inst, data.clone());
        *raw.inst_data_mut(inst) = data;
        assert_eq!(checked.inst_results(inst), results);
        assert_eq!(checked.cfg_stamp(), stamp);
        assert_eq!(checked.fingerprint(), raw.fingerprint());
        verify(&checked).unwrap();
    }

    #[test]
    fn checked_replacement_rejects_signature_changes_before_mutation() {
        let mut func = build_sum();
        let inst = func
            .layout_insts()
            .find_map(|(_, inst)| {
                matches!(func.inst_data(inst), InstData::Iconst { ty: Type::I64, .. })
                    .then_some(inst)
            })
            .unwrap();
        let before = func.fingerprint();
        for data in [
            InstData::iconst(Type::I32, 0),
            InstData::Return { args: vec![] },
        ] {
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    func.replace_inst(inst, data);
                }))
                .is_err()
            );
            assert_eq!(func.fingerprint(), before);
        }
        let term = *func
            .block_insts(func.entry_block().unwrap())
            .last()
            .unwrap();
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                func.replace_inst(term, InstData::iconst(Type::I64, 0));
            }))
            .is_err()
        );
        assert_eq!(func.fingerprint(), before);
    }

    #[test]
    fn edge_edits_distinguish_duplicate_targets_and_invalidate_cfg() {
        let mut module = crate::parse(
            "func @f(i64) -> i64 {
entry(v0:i64):
 switch v0,exit(v0),[0:exit(v0)]
exit(v1:i64):
 return v1
}
",
        )
        .unwrap();
        let func = &mut module.functions[0];
        let entry = func.entry_block().unwrap();
        let term = func.block_insts(entry)[0];
        let other = func.create_block();
        func.append_inst(
            other,
            InstData::Return {
                args: vec![func.block_params(entry)[0]],
            },
        );
        let stamp = func.cfg_stamp();
        func.replace_branch_dest(
            term,
            1,
            BlockCall {
                cold: false,
                block: other,
                args: vec![],
            },
        );
        assert_ne!(func.cfg_stamp(), stamp);
        assert_ne!(func.inst_data(term).branch_dests()[0].block, other);
        assert_eq!(func.inst_data(term).branch_dests()[1].block, other);
        verify(func).unwrap();
        let before = func.fingerprint();
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                func.replace_branch_dest(
                    term,
                    2,
                    BlockCall {
                        cold: false,
                        block: other,
                        args: vec![],
                    },
                );
            }))
            .is_err()
        );
        assert_eq!(func.fingerprint(), before);
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                func.remove_branch_arg(term, 0, 1);
            }))
            .is_err()
        );
        assert_eq!(func.fingerprint(), before);
        let exit = func.inst_data(term).branch_dests()[0].block;
        let param = func.block_params(exit)[0];
        func.replace_all_uses(param, func.block_params(entry)[0]);
        func.remove_block_param(exit, 0);
        func.remove_branch_arg(term, 0, 0);
        verify(func).unwrap();
    }

    #[test]
    fn cfg_stamps_are_taken_on_read() {
        let mut func = build_sum();
        // Building took no stamp.
        assert_eq!(*func.cfg_stamp.0.get_mut(), 0);
        let stamp = func.cfg_stamp();
        assert_ne!(stamp, 0);
        assert_eq!(func.cfg_stamp(), stamp);
        let clone = func.clone();
        assert_eq!(clone.cfg_stamp(), stamp);
        let exit = func.blocks().last().unwrap();
        func.create_block();
        assert_eq!(*func.cfg_stamp.0.get_mut(), 0);
        let renewed = func.cfg_stamp();
        assert!(renewed != stamp && renewed != 0);
        assert_eq!(clone.cfg_stamp(), stamp);
        // Unread changed clones still get distinct stamps.
        let (mut a, mut b) = (func.clone(), func.clone());
        a.remove_inst(*a.block_insts(exit).last().unwrap());
        b.remove_inst(*b.block_insts(exit).last().unwrap());
        assert_ne!(a.cfg_stamp(), b.cfg_stamp());
    }

    #[test]
    fn removed_definitions_are_reported() {
        let mut func = build_sum();
        func.remove_inst(def_inst(&func, Value::new(12)));
        let errors = verify(&func).unwrap_err();
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0]
                .message
                .contains("uses v12, whose definition was removed")
        );
    }

    #[test]
    fn remove_block_param_renumbers() {
        let mut func = build_sum();
        let header = Block::new(1);
        let (i, acc) = (Value::new(3), Value::new(4));
        let removed = func.remove_block_param(header, 0);
        assert_eq!(removed, i);
        assert_eq!(func.block_params(header), &[acc]);
        assert_eq!(func.value_def(acc), ValueDef::Param(header, 0));
        assert!(!func.is_value_defined(i));
        assert!(func.is_value_defined(acc));
    }

    #[test]
    fn removing_an_earlier_parameter_preserves_later_aliases() {
        let mut func = build_sum();
        let header = Block::new(1);
        let acc = Value::new(4);
        let zero = Value::new(2);
        func.replace_all_uses(acc, zero);
        let mut single = func.clone();
        single.remove_block_param(header, 0);
        func.retain_block_params(header, &[false, true]);
        assert_eq!(func.block_params(header), single.block_params(header));
        assert_eq!(single.value_def(acc), ValueDef::Alias(zero));
        assert_eq!(func.resolve(acc), zero);
        assert_eq!(func.value_def(acc), ValueDef::Alias(zero));
    }

    #[test]
    fn prints_sum_loop() {
        let expected = "\
func @sum(ptr, i64) -> i64 cc(c) {
block0(v0: ptr, v1: i64):
    v2 = iconst.i64 0
    jump block1(v2, v2)
block1(v3: i64, v4: i64):
    v5 = icmp.ult v3, v1
    brif v5, block2, block3(v4)
block2:
    v6 = iconst.i64 4
    v7 = imul v3, v6
    v8 = ptradd v0, v7
    v9 = load.i32 v8
    v10 = sext.i64 v9
    v11 = iadd v4, v10
    v12 = iconst.i64 1
    v13 = iadd v3, v12
    jump block1(v13, v11)
block3(v14: i64):
    return v14
}
";
        assert_eq!(build_sum().to_string(), expected);
    }

    #[test]
    fn replace_all_uses_prints_resolved_operands() {
        let mut func = build_sum();
        let (v4, v11) = (Value::new(4), Value::new(11));
        // Pretend a pass proved `v11` equals the incoming accumulator.
        func.replace_all_uses(v11, v4);
        assert_eq!(func.resolve(v11), v4);
        assert!(func.to_string().contains("jump block1(v13, v4)"));
    }

    #[test]
    fn replace_all_uses_stores_resolved_target() {
        let sig = Signature::new(&[Type::I64; 3], &[]);
        let mut func = Function::new("f", sig);
        let entry = func.create_block();
        let a = func.append_block_param(entry, Type::I64);
        let c = func.append_block_param(entry, Type::I64);
        let d = func.append_block_param(entry, Type::I64);
        func.replace_all_uses(a, c);
        func.replace_all_uses(d, a);
        // `d` resolves to `c`, so this must not alias `a` and `d` to each other.
        func.replace_all_uses(a, d);
        assert_eq!(func.resolve(a), c);
        assert_eq!(func.resolve(d), c);
    }

    #[test]
    fn pinned_and_floating() {
        let func = build_sum();
        let pinned: Vec<String> = func
            .blocks()
            .flat_map(|b| func.block_insts(b).to_vec())
            .filter(|&inst| func.inst_data(inst).is_pinned())
            .map(|inst| inst.to_string())
            .collect();
        // jump, brif, load, jump, return
        assert_eq!(pinned, ["inst1", "inst3", "inst7", "inst12", "inst13"]);
    }

    #[test]
    fn call_args_store_descriptors_only_when_given() {
        let values = [Value::new(0), Value::new(1)];
        let plain = CallArgs::from(values.to_vec());
        let none = CallArgs::from_optional(values.iter().map(|&v| (v, None)));
        let byval = AbiParam {
            purpose: Purpose::ByVal(Layout::Struct(vec![Layout::Scalar(Type::I64); 2])),
            ..AbiParam::new(Type::Ptr)
        };
        let some = CallArgs::from_optional([(values[0], None), (values[1], Some(byval.clone()))]);
        let all = CallArgs::with_abi(values.iter().map(|&v| (v, AbiParam::new(Type::Ptr))));
        for args in [&plain, &none] {
            assert!(!args.has_explicit_abi());
            assert_eq!((args.abi(0), args.abi(1), args.abi(2)), (None, None, None));
            assert_eq!(**args, values);
        }
        assert_eq!(plain, none);
        assert_eq!(CallArgs::default(), CallArgs::from(Vec::new()));
        assert_eq!(CallArgs::with_abi([]), CallArgs::default());
        assert!(some.has_explicit_abi() && all.has_explicit_abi());
        assert_eq!(
            (some.abi(0), some.abi(1), some.abi(2)),
            (None, Some(&byval), None)
        );
        assert_eq!(all.abi(1), Some(&AbiParam::new(Type::Ptr)));
        assert_ne!(some, plain);
        assert_ne!(some, all);
        assert_eq!(*some, values);
    }

    #[test]
    fn removing_entry_block_param_clears_restrict_params() {
        let mut module = crate::parse(
            "func @f(ptr, ptr) restrict_params(0, 1) {
block0(v0: ptr, v1: ptr):
    return
}",
        )
        .unwrap();
        let func = &mut module.functions[0];
        let entry = func.entry_block().unwrap();
        func.remove_block_param(entry, 0);
        func.sig.params.remove(0);
        assert!(func.restrict_params.is_empty());
        crate::verify_module(&module).unwrap();

        let mut module2 = crate::parse(
            "func @g(ptr, ptr) restrict_params(1) {
block0(v0: ptr, v1: ptr):
    return
}",
        )
        .unwrap();
        let func2 = &mut module2.functions[0];
        let entry2 = func2.entry_block().unwrap();
        func2.retain_block_params(entry2, &[false, true]);
        func2.sig.params.remove(0);
        assert!(func2.restrict_params.is_empty());
        crate::verify_module(&module2).unwrap();
    }

    #[test]
    fn verifier_rejects_out_of_bounds_and_cyclic_value_aliases() {
        let module = crate::parse(
            "func @f(i64) -> i64 {
block0(v0: i64):
    v1 = iconst.i64 1
    return v1
}",
        )
        .unwrap();
        let mut oob = module.functions[0].clone();
        oob.values[Value::new(0)].def = ValueDef::Alias(Value::new(999));
        let errs = crate::verify(&oob).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.message.contains("alias target value")),
            "{errs:?}"
        );

        let mut self_cycle = module.functions[0].clone();
        self_cycle.values[Value::new(0)].def = ValueDef::Alias(Value::new(0));
        let errs = crate::verify(&self_cycle).unwrap_err();
        assert!(errs.iter().any(|e| e.message.contains("cycle")), "{errs:?}");

        let mut two_cycle = module.functions[0].clone();
        two_cycle.values[Value::new(0)].def = ValueDef::Alias(Value::new(1));
        two_cycle.values[Value::new(1)].def = ValueDef::Alias(Value::new(0));
        let errs = crate::verify(&two_cycle).unwrap_err();
        assert!(errs.iter().any(|e| e.message.contains("cycle")), "{errs:?}");
    }
}

#[cfg(test)]
mod result_pool_range_tests {
    use super::ResultRange;

    #[test]
    fn range_overflow_is_checked() {
        assert!(std::panic::catch_unwind(|| ResultRange::new(usize::MAX, 1)).is_err());
        assert!(std::panic::catch_unwind(|| ResultRange::new(u32::MAX as usize, 1)).is_err());
        let max = u32::MAX as usize;
        assert_eq!(ResultRange::new(max, 0).as_range(), max..max);
    }
}
