//! Optimization passes over keel IR.
//!
//! A [`Pass`] returns whether it changed anything. Most passes work on one
//! function at a time; module passes such as inlining use `run_module`.
//! Function passes compute the analyses they need
//! (CFG, dominators) themselves, through a cache that reuses them while the
//! CFG is unchanged; see `analysis`.
//!
//! Passes must preserve valid IR regardless of verification policy. Repeated
//! checks after passes and canonical restoration default on with debug assertions
//! or the `verify-each` feature. Scoped options can override that default.
//! Callers must pass valid modules. The CLI verifies IR text input; it checks
//! C frontend output only under the verification policy.

use keel_ir::{DataLayout, Function, Module, VerifierError, verify};
use std::fmt;

mod adjacent_abs;
mod analysis;
mod assembly_symbols;
mod call_contracts;
mod call_load_reuse;
mod canonicalize;
mod const_fold;
mod constant_args;
mod constant_data;
mod counted_loop;
mod devirtualize;
mod loop_addresses;
mod loop_columns;
mod loop_matmul;
mod loop_matrix;
mod specialize_single_count_exit;
mod specialize_zero_flags;
mod wasm32;
mod word_pairs;
pub use wasm32::optimize_wasm32_basic;
mod dce;
mod fast;
mod fast_math;
mod function_policy;
mod gcm;
mod gvn;
mod if_convert;
mod inline;
mod relation;
mod report;
pub use assembly_symbols::AssemblyNames;
pub use inline::{
    InlineBranchHints, finalize_c_constant_queries, required_inline_asm,
    required_inline_asm_with_c_bodies, required_inline_asm_with_c_definitions,
    required_inline_asm_with_shared_regions,
};
pub use inline::{InlineBudget, InlineLimits, mark_program_cycles};
pub use inline::{InlineReport, InlineSkip, run_with_report as inline_with_report};
pub use module_cleanup::discard_inline_only;
pub use report::{InlineSite, IrCounts, OptimizationReport, PassObservation};
mod incoming_edges;
mod instcombine;
mod internal_fast_calls;
mod ir_edit;
mod ir_match;
mod known_bits;
mod load_reuse;
mod loop_dot;
mod loop_ir;
mod loop_jam;
mod loop_rotate;
mod loop_strength_reduce;
mod loop_unroll;
mod loop_unroll_exact;
mod loop_vectorize;
pub mod private_aggregate;
mod tail_calls;
mod terminal_merge;
mod x86_interrupt_asm;
pub use loop_vectorize::VectorTarget;

/// Per-invocation immutable target context.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OptimizationContext {
    pub target: VectorTarget,
    pub capabilities: keel_ir::VectorCapabilities,
    /// Pointer storage model. `None` turns off rewrites that depend on it.
    pub layout: Option<DataLayout>,
    /// Expand constant-size memory intrinsics with scalar chunks only.
    pub scalar_memory_expansion: bool,
    /// Keep fill loops self-contained when the runtime provides its own memset.
    pub disable_memset_idiom: bool,
    /// Every instruction is canonical on entry. The pass manager sets this to
    /// [`Pass::requires_canonical_form`] for each run, whatever the caller passed.
    pub canonical: bool,
}
impl OptimizationContext {
    /// The native vector targets have eight-byte integral pointers. Portable
    /// policy, which Wasm also uses, does not establish a pointer layout.
    pub const fn new(target: VectorTarget, capabilities: keel_ir::VectorCapabilities) -> Self {
        let layout = match target {
            VectorTarget::X86Sse2 | VectorTarget::Aarch64Neon => Some(DataLayout::NATIVE64),
            VectorTarget::Portable => None,
        };
        Self {
            target,
            capabilities,
            layout,
            scalar_memory_expansion: false,
            disable_memset_idiom: false,
            canonical: false,
        }
    }
}
impl From<VectorTarget> for OptimizationContext {
    fn from(target: VectorTarget) -> Self {
        Self::new(target, keel_ir::VectorCapabilities::BASELINE)
    }
}

mod bounded_stack_dse;
mod branch_facts;
mod constant_returns;
mod dense_switch;
mod fold_zero_byte_suffix;
mod memory_alias;
mod memory_forward;
mod module_cleanup;
mod outline_cold;
mod outline_diamonds;
mod parallel;
mod phi_simplify;
mod range_checks;
mod scratch;
mod select_arms;
mod short_memcmp;
mod short_record_copies;
mod simplify_cfg;
mod small_memory;
mod stack_address;
pub use stack_promote::promote_debug_pairs;
mod stack_cache;
mod stack_copies;
mod stack_forward;
mod stack_notrap;
mod stack_promote;
mod switch_membership;
mod switch_operand;
mod switch_tables;
mod switch_values;
mod thread_constant_edges;
mod user_lists;

/// A replaceable optimization pass. Function passes implement `run`; module
/// passes implement `run_module` and return false from `run`.
pub trait Pass: Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;

    /// Runs on one function. Must report true whenever it mutates the
    /// function, including aliases.
    fn run(&self, func: &mut Function, context: &OptimizationContext) -> bool;

    /// Module passes return `Some(changed)`. They must leave functions that
    /// `context` does not enable unchanged, along with their call and ABI
    /// contracts. `None` declines: the manager then runs `run` on each
    /// enabled function.
    fn run_module(&self, _module: &mut Module, _context: &mut ModuleContext<'_>) -> Option<bool> {
        None
    }

    /// Cleanup passes run only after this module pass reports a change.
    ///
    /// The manager applies ordinary reporting, verification, disabling and
    /// bisection to each cleanup invocation. Cleanup sequences must be acyclic
    /// and must not use the module-wide inlining allowance. Function passes do
    /// not schedule cleanup through this hook.
    fn cleanup_passes(&self) -> &'static [&'static dyn Pass] {
        &[]
    }

    /// Whether the function is scheduled for this invocation. Checked before
    /// canonical restoration so protected bodies remain unchanged.
    fn enabled_for(&self, _function: &Function) -> bool {
        true
    }

    /// Whether this function pass depends only on the function and target.
    /// The manager then skips a run on a function that its previous run left
    /// unchanged and that nothing has changed since: by determinism and the
    /// `run` contract, that run would change nothing either. Cache entries belong
    /// to a pass instance; names do not identify configured instances.
    fn deterministic(&self) -> bool {
        false
    }

    /// Whether this pass only merges, reorders and places equal values. Where
    /// a round of passes changed a function in no other way, the manager skips
    /// an identical round that follows.
    fn arranges_values(&self) -> bool {
        false
    }

    /// Whether this deterministic function pass can run independently on each
    /// function, in any cross-function order. A batch skips the module hook,
    /// so an eligible pass must always use the default module hook and
    /// preserve per-function target attributes.
    #[doc(hidden)]
    fn parallel_function_pass(&self) -> bool {
        false
    }

    /// Request the structural form documented in `docs/compiler/optimizer.md`.
    /// The manager restores it on entry when an earlier pass changed the IR,
    /// and then sets [`OptimizationContext::canonical`].
    fn requires_canonical_form(&self) -> bool {
        false
    }

    /// Only return true if every instruction is canonical on exit.
    fn produces_canonical_form(&self) -> bool {
        false
    }

    /// Whether the pass charges the pipeline-wide Full inlining allowance. The
    /// manager sizes [`ModuleContext`]'s budget from the input module, and
    /// reports it, only when some pass in the pipeline returns true.
    fn uses_inline_budget(&self) -> bool {
        false
    }

    /// Which function policy removes this pass from a schedule.
    fn family(&self) -> PassFamily {
        PassFamily::Other
    }
}

/// The function policy (`FunctionPolicy::inline`, `unroll` or `vectorize`)
/// that controls a pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PassFamily {
    #[default]
    Other,
    Inline,
    Unroll,
    Vectorize,
}

/// One module pass invocation's scheduling and observation state.
pub struct ModuleContext<'a> {
    enabled: &'a dyn Fn(&Function) -> bool,
    /// Inline decisions, collected only when a report was requested.
    pub sites: Option<&'a mut Vec<InlineSite>>,
    /// Whether the function at each index may have changed. Mark an index
    /// changed if it now holds a different function. The manager clears this
    /// list first. Missing entries take the pass's overall result.
    pub changed: &'a mut Vec<bool>,
    pub(crate) budget: &'a mut InlineBudget,
    pub(crate) layout: Option<DataLayout>,
    pub(crate) target: VectorTarget,
}
impl fmt::Debug for ModuleContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModuleContext")
            .field("sites", &self.sites)
            .field("changed", &self.changed)
            .field("budget", &self.budget)
            .finish_non_exhaustive()
    }
}

impl ModuleContext<'_> {
    /// Whether this invocation may change `function`.
    pub fn enabled(&self, function: &Function) -> bool {
        (self.enabled)(function)
    }

    /// Runs a transform that cannot limit itself to enabled functions, only
    /// when every function is enabled. Otherwise it declines.
    pub fn whole_module(
        &self,
        module: &mut Module,
        run: impl FnOnce(&mut Module) -> bool,
    ) -> Option<bool> {
        module
            .functions
            .iter()
            .all(|f| self.enabled(f))
            .then(|| run(module))
    }
}

/// A function pass with a plain kernel and its canonical-form properties.
pub(crate) struct BuiltinPass {
    name: &'static str,
    description: &'static str,
    run: fn(&mut Function, &OptimizationContext) -> bool,
    requires_canonical: bool,
    produces_canonical: bool,
    arranges_values: bool,
    family: PassFamily,
    parallel: bool,
}
impl BuiltinPass {
    const fn new(
        name: &'static str,
        description: &'static str,
        run: fn(&mut Function, &OptimizationContext) -> bool,
    ) -> Self {
        Self {
            name,
            description,
            run,
            requires_canonical: false,
            produces_canonical: false,
            arranges_values: false,
            family: PassFamily::Other,
            parallel: true,
        }
    }

    const fn serial(
        name: &'static str,
        description: &'static str,
        run: fn(&mut Function, &OptimizationContext) -> bool,
        family: PassFamily,
    ) -> Self {
        Self {
            family,
            parallel: false,
            ..Self::new(name, description, run)
        }
    }
}

impl Pass for BuiltinPass {
    fn name(&self) -> &'static str {
        self.name
    }
    fn description(&self) -> &'static str {
        self.description
    }
    fn run(&self, func: &mut Function, context: &OptimizationContext) -> bool {
        (self.run)(func, context)
    }
    fn requires_canonical_form(&self) -> bool {
        self.requires_canonical
    }
    fn produces_canonical_form(&self) -> bool {
        self.produces_canonical
    }
    fn arranges_values(&self) -> bool {
        self.arranges_values
    }
    fn deterministic(&self) -> bool {
        true
    }

    fn parallel_function_pass(&self) -> bool {
        self.parallel
    }

    fn family(&self) -> PassFamily {
        self.family
    }
}

type ModuleTransform = fn(&mut Module, &mut ModuleContext<'_>) -> Option<bool>;

enum ModuleKernel {
    Scoped(ModuleTransform),
    Whole(fn(&mut Module) -> bool),
}

pub(crate) struct ModulePass {
    name: &'static str,
    description: &'static str,
    kernel: ModuleKernel,
    family: PassFamily,
    inline_budget: bool,
    cleanup: &'static [&'static dyn Pass],
}

impl ModulePass {
    const fn scoped(name: &'static str, description: &'static str, run: ModuleTransform) -> Self {
        Self {
            name,
            description,
            kernel: ModuleKernel::Scoped(run),
            family: PassFamily::Other,
            inline_budget: false,
            cleanup: &[],
        }
    }

    const fn whole(
        name: &'static str,
        description: &'static str,
        run: fn(&mut Module) -> bool,
    ) -> Self {
        Self {
            name,
            description,
            kernel: ModuleKernel::Whole(run),
            family: PassFamily::Other,
            inline_budget: false,
            cleanup: &[],
        }
    }

    const fn with_family(mut self, family: PassFamily) -> Self {
        self.family = family;
        self
    }

    const fn with_inline_budget(mut self) -> Self {
        self.inline_budget = true;
        self
    }

    const fn with_cleanup(mut self, cleanup: &'static [&'static dyn Pass]) -> Self {
        self.cleanup = cleanup;
        self
    }
}

impl Pass for ModulePass {
    fn name(&self) -> &'static str {
        self.name
    }
    fn description(&self) -> &'static str {
        self.description
    }
    fn run(&self, _: &mut Function, _: &OptimizationContext) -> bool {
        false
    }
    fn run_module(&self, module: &mut Module, context: &mut ModuleContext<'_>) -> Option<bool> {
        match self.kernel {
            ModuleKernel::Scoped(run) => run(module, context),
            ModuleKernel::Whole(run) => context.whole_module(module, run),
        }
    }
    fn family(&self) -> PassFamily {
        self.family
    }
    fn uses_inline_budget(&self) -> bool {
        self.inline_budget
    }
    fn cleanup_passes(&self) -> &'static [&'static dyn Pass] {
        self.cleanup
    }
}

fn native_size_value_placement(f: &Function, target: VectorTarget) -> bool {
    match target {
        VectorTarget::Portable => false,
        VectorTarget::Aarch64Neon => {
            // A large dispatch can amplify layout changes in its hot cases.
            !has_wide_dispatch(f)
        }
        VectorTarget::X86Sse2 => true,
    }
}

fn has_wide_dispatch(f: &Function) -> bool {
    f.num_blocks() >= 64
        && f.layout_insts().any(|(_, i)| {
            matches!(f.inst_data(i), keel_ir::InstData::Switch { cases, .. } if cases.len() >= 64)
        })
}

// Register each pass once, in the order shown by `keel passes`.
macro_rules! register_passes {
    ($($name:ident = $pass:expr),+ $(,)?) => {
        $(pub(crate) static $name: &dyn Pass = $pass;)+
        /// Every registered pass, in `keel passes` order.
        pub static PASSES: &[&dyn Pass] = &[$($name),+];
    };
}

register_passes! {
    FAST_CFG = &fast::FAST_CFG,
    FAST_LOCAL = &fast::FAST_LOCAL,
    SMALL_MEMORY = &BuiltinPass::new(
        "small-memory",
        "expand ordinary constant memory intrinsics of at most 32 bytes",
        |f, context| small_memory::run(f, small_memory::MAX_BYTES, context.scalar_memory_expansion),
    ),
    SHORT_RECORD_COPIES = &BuiltinPass::new(
        "short-record-copies",
        "expand single-record and empty paths for compact dynamic copies",
        short_record_copies::run,
    ),
    SHORT_MEMCMP = &BuiltinPass::new(
        "short-memcmp",
        "compare four to eight bytes directly on guarded native paths",
        short_memcmp::run,
    ),
    MEMORY_EXPAND = &BuiltinPass::new(
        "memory-expand",
        "expand ordinary constant memory intrinsics of at most 128 bytes, for tiers without inlining",
        |f, context| {
            small_memory::run(
                f,
                small_memory::LATE_MAX_BYTES,
                context.scalar_memory_expansion,
            )
        },
    ),
    STACK_NOTRAP = &BuiltinPass::new(
        "stack-notrap",
        "mark loads and stores inside a fixed stack slot as unable to fault",
        |f, _| stack_notrap::run(f),
    ),
    CONST_FOLD = &BuiltinPass::new(
        "const-fold",
        "evaluate instructions whose operands are constants",
        |f, _| const_fold::run(f),
    ),
    FAST_MATH = &BuiltinPass::new(
        "fast-math",
        "simplify finite floating algebra, contract native multiply/add and refine f32 reciprocal roots",
        fast_math::run,
    ),
    SIMPLIFY_CFG = &BuiltinPass::new(
        "simplify-cfg",
        "fold constant branches, skip empty blocks, merge straight-line blocks, remove unreachable blocks",
        |f, _| simplify_cfg::run(f),
    ),
    DENSE_SWITCH = &BuiltinPass::new(
        "dense-switch",
        "form jump-table candidates from dense equality chains",
        |f, _| dense_switch::run(f),
    ),
    SWITCH_MEMBERSHIP = &BuiltinPass::new(
        "switch-membership",
        "replace small many-to-one switches with guarded bit tests",
        switch_membership::run,
    ),
    THREAD_ENTRY_STATUS = &BuiltinPass::new(
        "thread-entry-status",
        "bypass a constant entry status around its shared check",
        |f, context| {
            context.target == VectorTarget::X86Sse2
                && f.is_program_private()
                && f.num_blocks() >= 128
                && f.debug_vars.is_empty()
                && simplify_cfg::thread_entry_status(f)
        },
    ),
    THREAD_CONSTANT_EDGES = &BuiltinPass::new(
        "thread-constant-edges",
        "route incoming constants around a shared integer status check",
        |f, context| context.target == VectorTarget::X86Sse2 && thread_constant_edges::run(f),
    ),
    THREAD_BOOLEAN_EDGES = &BuiltinPass::new(
        "thread-boolean-edges",
        "branch on incoming constants and comparisons before a boolean join",
        |f, context| {
            context.target != VectorTarget::Portable && thread_constant_edges::run_boolean_branches(f)
        },
    ),
    GVN = &BuiltinPass {
        arranges_values: true,
        ..BuiltinPass::new(
            "gvn",
            "replace equivalent pure instructions with a dominating computation",
            |f, _| gvn::run(f),
        )
    },
    GVN_SIZE = &BuiltinPass::new(
        "gvn-size",
        "preserve native foldable operands during value numbering",
        |f, context| {
            if native_size_value_placement(f, context.target) {
                gvn::run_size(f, context.target)
            } else {
                gvn::run(f)
            }
        },
    ),
    DCE = &BuiltinPass::new(
        "dce",
        "remove unused pure instructions and block parameters",
        |f, _| dce::run(f),
    ),
    GCM = &BuiltinPass {
        arranges_values: true,
        ..BuiltinPass::new(
            "gcm",
            "move pure instructions out of loops and into the branches that need them; copy constants to each block using them",
            |f, _| gcm::run(f),
        )
    },
    GCM_BALANCED = &BuiltinPass::new(
        "gcm-balanced",
        "code motion out of loops, upwards only from short ones, that keeps costly constants",
        |f, _| gcm::run_balanced(f),
    ),
    GCM_SIZE = &BuiltinPass::new(
        "gcm-size",
        "global code motion with constant branch arguments placed before adjacent comparisons",
        |f, context| gcm::run_size_for_target(f, context.target),
    ),
    X86_SIZE_LOCAL = &BuiltinPass::new(
        "x86-size-local",
        "prepare compact x86 sums, scaled fields, read/write addresses, and null comparisons",
        |f, context| {
            (context.target == VectorTarget::X86Sse2
                || context.target == VectorTarget::Portable
                    && f.attrs.x86_no_sse
                    && context.layout == Some(DataLayout::NATIVE64))
                && gcm::run_x86_size_local(f)
        },
    ),
    TERMINAL_MERGE = &BuiltinPass::new(
        "terminal-merge",
        "merge equivalent terminal blocks with matching external inputs",
        |f, _| terminal_merge::run(f, false),
    ),
    TERMINAL_MERGE_SIZE = &BuiltinPass::new(
        "terminal-merge-size",
        "merge equivalent terminal blocks and parameterize profitable x86 tails",
        |f, context| terminal_merge::run(f, context.target == VectorTarget::X86Sse2),
    ),
    CONSTANT_DATA = &constant_data::CONSTANT_DATA,
    LOOP_ADDRESSES = &loop_addresses::LOOP_ADDRESSES,
    INSTCOMBINE = &BuiltinPass {
        requires_canonical: true,
        ..BuiltinPass::new(
            "instcombine",
            "combine integer identities, fold constants, and reduce power-of-two arithmetic",
            |f, context| {
                if context.canonical {
                    instcombine::run_canonical(f)
                } else {
                    instcombine::run(f)
                }
            },
        )
    },
    PHI_SIMPLIFY = &BuiltinPass::new(
        "phi-simplify",
        "replace trivial block parameters with their dominating incoming value",
        |f, _| phi_simplify::run(f),
    ),
    AARCH64_SIZE_ENTRY_ARGS = &BuiltinPass::new(
        "aarch64-size-entry-args",
        "remove block parameters that only forward one entry pointer",
        |f, context| {
            context.target == VectorTarget::Aarch64Neon && phi_simplify::forward_entry_pointers(f)
        },
    ),
    MEMORY_FORWARD = &BuiltinPass::new(
        "memory-forward",
        "forward exact-address ordinary loads and stores within a block",
        |f, _| memory_forward::run(f),
    ),
    BOUNDED_STACK_DSE = &BuiltinPass::new(
        "bounded-stack-dse",
        "remove overwritten notrap stores to proven private stack bytes (opt-in)",
        |f, _| bounded_stack_dse::run(f),
    ),
    KNOWN_BITS = &BuiltinPass::new(
        "known-bits",
        "prove integer bits and ranges to remove redundant masks and fold comparisons",
        |f, _| known_bits::run(f),
    ),
    CANONICALIZE = &BuiltinPass {
        produces_canonical: true,
        arranges_values: true,
        ..BuiltinPass::new(
            "canonicalize",
            "resolve operand aliases and normalize integer operand order and comparisons",
            |f, _| canonicalize::run(f),
        )
    },
    STACK_FORWARD = &BuiltinPass::new(
        "stack-forward",
        "forward bytes in private fixed stack objects exposed by inlining",
        |f, context| {
            stack_forward::run_with_layout(
                f,
                context.layout,
                context.target == VectorTarget::Aarch64Neon,
                matches!(
                    context.target,
                    VectorTarget::X86Sse2 | VectorTarget::Aarch64Neon
                ),
                false,
            )
        },
    ),
    CALL_CONTRACTS = &BuiltinPass::new(
        "call-contracts",
        "trim direct noreturn call continuations and lower direct nounwind invokes",
        |f, _| call_contracts::run(f),
    ),
    STACK_PROMOTE = &BuiltinPass::new(
        "stack-promote",
        "promote initialized disjoint private stack fields to loop SSA",
        |f, context| stack_promote::run(f, context.layout),
    ),
    STACK_PROMOTE_LARGE = &BuiltinPass::new(
        "stack-promote-large",
        "promote initialized private fields with pruned SSA and larger CFG budgets",
        |f, context| stack_promote::run_large_with_gvn(f, context.layout),
    ),
    STACK_PROMOTE_BALANCED = &BuiltinPass::new(
        "stack-promote-balanced",
        "use measured native budgets for private stack-field promotion",
        |f, context| match context.target {
            VectorTarget::Aarch64Neon => stack_promote::run_large(f, context.layout),
            VectorTarget::X86Sse2 | VectorTarget::Portable => stack_promote::run(f, context.layout),
        },
    ),
    STACK_PROMOTE_SIZE = &BuiltinPass::new(
        "stack-promote-size",
        "limit call-crossing stack-field promotion on AArch64",
        |f, context| match context.target {
            VectorTarget::Aarch64Neon => stack_promote::run_aarch64_size(f, context.layout),
            VectorTarget::X86Sse2 | VectorTarget::Portable => stack_promote::run_large(f, context.layout),
        },
    ),
    STACK_CLEANUP_SIZE = &BuiltinPass::new(
        "stack-cleanup-size",
        "retry private stack promotion and forwarding after Size CFG cleanup",
        |f, context| {
            let with_sse = context.target == VectorTarget::X86Sse2;
            let scalar_x86 = context.target == VectorTarget::Portable
                && f.attrs.x86_no_sse
                && context.layout == Some(DataLayout::NATIVE64);
            if !(with_sse || scalar_x86) || f.num_stack_slots() == 0 {
                return false;
            }
            let overwritten = bounded_stack_dse::run_entry_before_asm(f);
            let promoted = stack_promote::run_with_empty_barriers(f, context.layout);
            let forwarded = stack_forward::run_with_layout(f, context.layout, false, with_sse, true);
            let removed = dce::run(f);
            let copy = small_memory::promote_stack_copy(f, context);
            let countdown = simplify_cfg::fold_empty_countdowns(f);
            overwritten || promoted || forwarded || removed || copy || countdown
        },
    ),
    IF_CONVERT = &BuiltinPass::new(
        "if-convert",
        "convert bounded nontrapping scalar diamonds to selects (opt-in)",
        |f, _| if_convert::run(f),
    ),
    SELECT_ARMS = &BuiltinPass::new(
        "select-arms",
        "replace branches around cheap arms with selects",
        |f, context| select_arms::run(f, context.target),
    ),
    SELECT_ARMS_FOLD = &select_arms::SELECT_ARMS_FOLD,
    LOAD_REUSE = &load_reuse::LOAD_REUSE,
    DEBUG_LOAD_REUSE = &BuiltinPass::new(
        "debug-load-reuse",
        "reuse stack reads within a single debugger source location",
        |f, _| load_reuse::reuse_debug_homes(f),
    ),
    LOOP_ROTATE = &loop_rotate::LOOP_ROTATE,
    LOOP_ROTATE_REUSE = &loop_rotate::LOOP_ROTATE_REUSE,
    LOOP_STRENGTH_REDUCE = &loop_strength_reduce::LOOP_STRENGTH_REDUCE,
    LOOP_UNROLL = &loop_unroll::LOOP_UNROLL,
    LOOP_UNROLL_EXACT = &loop_unroll_exact::LOOP_UNROLL_EXACT,
    STACK_INDEX_UNROLL = &loop_unroll_exact::STACK_INDEX_UNROLL,
    LOOP_UNROLL_WORDS = &loop_vectorize::LOOP_UNROLL_WORDS,
    LOOP_JAM = &loop_jam::LOOP_JAM,
    LOOP_DOT = &loop_dot::LOOP_DOT,
    LOOP_BATCH = &loop_dot::LOOP_BATCH,
    LOOP_BATCH_SCALAR = &loop_dot::LOOP_BATCH_SCALAR,
    AUTO_LOOP_BATCH = &loop_dot::AUTO_LOOP_BATCH,
    FAST_LOOP_DOT = &loop_dot::FAST_LOOP_DOT,
    LOOP_VECTORIZE = &loop_vectorize::LOOP_VECTORIZE,
    LOOP_COPY = &loop_vectorize::LOOP_COPY,
    LOOP_REDUCE = &loop_vectorize::LOOP_REDUCE,
    LOOP_REDUCE_MULTI = &loop_vectorize::LOOP_REDUCE_MULTI,
    FAST_LOOP_REDUCE = &loop_vectorize::FAST_LOOP_REDUCE,
    INLINE = &inline::INLINE,
    INLINE_NONINTERPOSABLE = &inline::INLINE_NONINTERPOSABLE,
    INLINE_BALANCED_RESERVE = &inline::INLINE_BALANCED_RESERVE,
    ADJACENT_ABS = &BuiltinPass::new(
        "adjacent-abs",
        "convert a private scalar absolute-value triangle without moving memory",
        |f, _| adjacent_abs::run(f),
    ),
    INLINE_CHEAP_RESERVE = &inline::INLINE_CHEAP_RESERVE,
    INLINE_LATE_RECORD_COPY = &inline::INLINE_LATE_RECORD_COPY,
    CALL_LOAD_REUSE = &call_load_reuse::CALL_LOAD_REUSE,
    INTERNAL_FAST_CALLS = &internal_fast_calls::INTERNAL_FAST_CALLS,
    TAIL_CALLS = &tail_calls::TAIL_CALLS,
    TAIL_CALLS_SIZE = &tail_calls::TAIL_CALLS_SIZE,
    OUTLINE_COLD = &outline_cold::OUTLINE_COLD,
    OUTLINE_DIAMONDS = &outline_diamonds::OUTLINE_DIAMONDS,
    SWITCH_OPERAND = &switch_operand::SWITCH_OPERAND,
    SWITCH_TABLES = &switch_tables::SWITCH_TABLES,
    SWITCH_VALUES = &switch_values::SWITCH_VALUES,
    BRANCH_FACTS = &BuiltinPass::new(
        "branch-facts",
        "fold integer comparisons known from dominating edges",
        |f, _| branch_facts::run(f),
    ),
    THREAD_EDGES = &BuiltinPass::new(
        "thread-edges",
        "fold comparisons known from dominating edges, and send edges past joins whose branch they decide",
        |f, _| branch_facts::run_threading(f),
    ),
    RANGE_CHECKS = &BuiltinPass::new(
        "range-checks",
        "merge two tests of one value against constants into one comparison",
        |f, _| range_checks::run(f),
    ),
    FOLD_ZERO_BYTE_SUFFIX = &BuiltinPass::new(
        "fold-zero-byte-suffix",
        "shortcut a scalar xor-and-multiply recurrence over zero high bytes",
        |f, _| fold_zero_byte_suffix::run(f),
    ),
    RANGE_FACTS = &BuiltinPass::new(
        "range-facts",
        "fold bounded signed and unsigned ranges on dominating edges",
        |f, _| branch_facts::run_ranges(f),
    ),
    CONSTANT_ARGS = &constant_args::CONSTANT_ARGS,
    CONSTANT_RETURNS = &constant_returns::CONSTANT_RETURNS,
    SPECIALIZE_ZERO_FLAGS = &specialize_zero_flags::SPECIALIZE_ZERO_FLAGS,
    SPECIALIZE_SINGLE_COUNT_EXIT = &specialize_single_count_exit::SpecializeSingleCountExit,
    EMPTY_CALLS = &module_cleanup::EMPTY_CALLS,
    INLINE_GUARDS = &inline::INLINE_GUARDS,
    DISCARD_INLINE_ONLY = &module_cleanup::DISCARD_INLINE_ONLY,
    UNUSED_FUNCTIONS = &module_cleanup::UNUSED_FUNCTIONS,
    COMPACT_UNUSED_FUNCTIONS = &module_cleanup::COMPACT_UNUSED_FUNCTIONS,
    WORD_PAIRS = &word_pairs::WordPairs,
    PRIVATE_AGGREGATE_CLEANUP = &private_aggregate::PrivateAggregateCleanup,
    INLINE_SIZE = &inline::INLINE_SIZE,
    INLINE_SIZE_FRAMED = &inline::INLINE_SIZE_FRAMED,
    X86_INTERRUPT_ASM = &x86_interrupt_asm::X86_INTERRUPT_ASM,
    DEVIRTUALIZE = &devirtualize::DEVIRTUALIZE,
    LOOP_MATMUL = &loop_matmul::LOOP_MATMUL,
    LOOP_COLUMNS = &loop_columns::LOOP_COLUMNS,
}

/// Controls repeated checks after passes and canonical restoration only.
/// Does not change pass correctness requirements or canonical restoration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VerificationPolicy {
    /// Enabled with debug assertions or the `verify-each` Cargo feature.
    #[default]
    Default,
    Enabled,
    Disabled,
}
impl VerificationPolicy {
    pub const fn enabled(self) -> bool {
        match self {
            Self::Default => cfg!(debug_assertions) || cfg!(feature = "verify-each"),
            Self::Enabled => true,
            Self::Disabled => false,
        }
    }
}

/// Scoped optimizer configuration. Input must already be validated, in all modes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OptimizeOptions {
    pub verification: VerificationPolicy,
    /// Pass names to skip wherever they appear in the pipeline, including
    /// function-attribute schedules. Each must name a pipeline or registered pass.
    pub disabled: Vec<String>,
    /// Run only the first N pass invocations and skip the rest. An invocation
    /// is one function pass run on one function, or one module pass run.
    /// Runs that the clean cache skips are not counted.
    pub bisect_limit: Option<usize>,
    /// Trace each invocation that runs: its index, pass and function.
    pub bisect_verbose: bool,
    /// Trace each function after an invocation that changed it.
    pub print_changed: bool,
    /// Limit `print_changed` to the function with this name.
    pub print_function: Option<String>,
}

impl OptimizeOptions {
    fn traces(&self) -> bool {
        self.bisect_verbose || self.print_changed
    }
}

/// Invocation numbering, the bisect limit, the trace sink and the inlining
/// allowance and limits.
struct Trace<'a, 'o, 'batch> {
    options: &'o OptimizeOptions,
    out: Option<&'a mut dyn std::io::Write>,
    invocations: usize,
    inline_allowance: usize,
    inline_round_growth: Option<usize>,
    inline_limits: InlineLimits,
    workers: std::num::NonZeroUsize,
    batch_schedule: Option<&'batch keel_util::workers::BorrowWorkers<'batch>>,
}

impl Trace<'_, '_, '_> {
    /// Whether the bisect limit leaves no invocation to run.
    fn exhausted(&self) -> bool {
        self.options
            .bisect_limit
            .is_some_and(|limit| self.invocations >= limit)
    }

    /// Numbers an invocation that is about to run, unless the limit is reached.
    fn admit(&mut self, pass: &str, func: Option<&str>) -> bool {
        if self.exhausted() {
            return false;
        }
        self.invocations += 1;
        if self.options.bisect_verbose {
            let n = self.invocations;
            self.line(format_args!("bisect: {n} {pass} {}", Target(func)));
        }
        true
    }

    fn changed(&mut self, pass: &str, func: &Function) {
        let options = self.options;
        if !options.print_changed
            || options
                .print_function
                .as_ref()
                .is_some_and(|name| *name != func.name)
        {
            return;
        }
        let n = self.invocations;
        self.line(format_args!("; after {pass}, invocation {n}\n{func}"));
    }

    /// Tracing is a debugging aid; a failed write does not stop optimization.
    fn line(&mut self, text: fmt::Arguments<'_>) {
        if let Some(out) = self.out.as_deref_mut() {
            let _ = writeln!(out, "{text}");
        }
    }
}

/// `@name` for a function invocation, `(module)` for a module invocation.
struct Target<'a>(Option<&'a str>);

impl fmt::Display for Target<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(name) => write!(f, "@{name}"),
            None => f.write_str("(module)"),
        }
    }
}

fn verify_after(func: &Function, pass: &'static str, enabled: bool) -> Result<(), OptError> {
    if enabled {
        verify(func).map_err(|errors| OptError::Verifier {
            pass,
            func: func.name.clone(),
            errors,
        })?;
    }
    Ok(())
}

// Disabled checks return exact zero without starting a verification timer.
fn observe_verification(
    enabled: bool,
    reporting: bool,
    check: impl FnOnce() -> Result<(), OptError>,
) -> (Result<(), OptError>, u128) {
    if !enabled {
        return (Ok(()), 0);
    }
    let start = reporting.then(std::time::Instant::now);
    let result = check();
    (result, start.map_or(0, |start| start.elapsed().as_nanos()))
}

/// Independent optimizer effort; Full runs three bounded rounds of direct-call
/// inlining, scalar/memory cleanup, code motion, and guarded loop optimization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OptimizationTier {
    #[default]
    None,
    /// Fixed CFG/local cleanup plus size-capped single-stream sum reductions.
    Fast,
    Basic,
    /// Three bounded inlining rounds and scalar/memory cleanup, without loop expansion.
    Balanced,
    /// Scalar cleanup and bounded helper inlining, without unrolling or vectorization.
    Size,
    Full,
}
impl OptimizationTier {
    pub fn pipeline(self) -> &'static [&'static str] {
        match self {
            Self::None => &[],
            Self::Fast => &FAST_PIPELINE,
            Self::Basic => &BASIC_PIPELINE,
            Self::Balanced => BALANCED_PIPELINE,
            Self::Size => SIZE_PIPELINE,
            Self::Full => DEFAULT_PIPELINE,
        }
    }
}

// The release tiers have no standalone `canonicalize`: the pass manager
// restores canonical form before every pass that requires it, and instcombine
// normalizes what it visits. Removing it left the suite's code unchanged.
const SCALAR_CLEANUP: [&str; 4] = [
    "simplify-cfg",
    "instcombine",
    "call-contracts",
    "simplify-cfg",
];
const MEMORY_EXPANSION: [&str; 3] = ["memory-expand", "stack-notrap", "dce"];
const FAST_PIPELINE: [&str; 7] = concat(&[
    &["fast-cfg", "fast-local", "fast-cfg"],
    &MEMORY_EXPANSION,
    &["fast-loop-reduce"],
]);
const BASIC_PIPELINE: [&str; 8] = concat(&[
    &[
        "simplify-cfg",
        "canonicalize",
        "instcombine",
        "call-contracts",
        "simplify-cfg",
    ],
    &MEMORY_EXPANSION,
]);

const RELEASE_ROUND_SCALAR: [&str; 5] = concat(&[&SCALAR_CLEANUP, &["gvn"]]);
const SIZE_ROUND_SCALAR: [&str; 5] = concat(&[&SCALAR_CLEANUP, &["gvn-size"]]);
const fn release_round_memory(promote: &'static str) -> [&'static str; 6] {
    [
        "stack-forward",
        "stack-notrap",
        "load-reuse",
        promote,
        "phi-simplify",
        "dce",
    ]
}
const BALANCED_ROUND_MEMORY: [&str; 6] = release_round_memory("stack-promote-balanced");
const SIZE_ROUND_MEMORY: [&str; 6] = release_round_memory("stack-promote-size");
const RELEASE_PROLOGUE: [&str; 4] = [
    "constant-data",
    "word-pairs",
    "private-aggregate-cleanup",
    "known-bits",
];
/// Known-bit, call and reachability cleanup closing Balanced and Size.
const fn release_epilogue(tail: &'static str) -> [&'static str; 14] {
    [
        "constant-args",
        "switch-operand",
        "known-bits",
        "instcombine",
        "simplify-cfg",
        "dce",
        "empty-calls",
        // Balanced inlines no more. Its later passes emit what is left.
        "discard-inline-only",
        "dce",
        "unused-functions",
        "private-aggregate-cleanup",
        "fast-math",
        "internal-fast-calls",
        tail,
    ]
}
const BALANCED_EPILOGUE: [&str; 14] = release_epilogue("tail-calls");
const SIZE_EPILOGUE: [&str; 14] = release_epilogue("tail-calls-size");

const BALANCED_ROUND: [&str; 12] = concat(&[
    &["inline-noninterposable"],
    &RELEASE_ROUND_SCALAR,
    &BALANCED_ROUND_MEMORY,
]);

const BALANCED_PARTS: &[&[&str]] = &[
    &RELEASE_PROLOGUE,
    // Fold literal operations before the first inliner counts instructions.
    &["const-fold", "inline-noninterposable"],
    &RELEASE_ROUND_SCALAR,
    // Only the first Balanced round expands small memory intrinsics.
    &["small-memory"],
    &BALANCED_ROUND_MEMORY,
    &BALANCED_ROUND,
    &["inline-balanced-reserve"],
    &RELEASE_ROUND_SCALAR,
    &BALANCED_ROUND_MEMORY,
    &BALANCED_EPILOGUE,
    &[
        "range-checks",
        "switch-tables",
        "thread-boolean-edges",
        "select-arms-fold",
        "loop-rotate-reuse",
        "terminal-merge",
        "gcm-balanced",
        "dce",
        "loop-addresses",
        "debug-load-reuse",
    ],
];

/// Balanced release pipeline: three rounds of binding-aware inlining and
/// scalar/memory cleanup, then loop rotation and one code motion pass on the
/// final IR. Loop expansion remains in Full.
pub const BALANCED_PIPELINE: &[&str] = &concat::<{ total_len(BALANCED_PARTS) }>(BALANCED_PARTS);

const SIZE_ROUND: [&str; 12] = concat(&[&SIZE_ROUND_SCALAR, &["small-memory"], &SIZE_ROUND_MEMORY]);

const SIZE_PARTS: &[&[&str]] = &[
    &RELEASE_PROLOGUE,
    // The first Size round cleans up before any inlining.
    &SIZE_ROUND,
    &["inline-size"],
    &SIZE_ROUND,
    &["inline-size"],
    &SIZE_ROUND,
    // Motion exposes equivalent computations for GVN. Preserve cheap local
    // producers and restore other copies after numbering.
    &["gcm-size", "gvn-size", "gcm-size", "dce"],
    &["stack-index-unroll"],
    &["constant-returns"],
    &SIZE_EPILOGUE,
    &[
        "x86-interrupt-asm",
        "stack-cleanup-size",
        "inline-size-framed",
        "range-checks",
        "terminal-merge-size",
        "thread-constant-edges",
        "switch-membership",
        "x86-size-local",
        "x86-outline-diamonds",
        "x86-switch-values",
        "aarch64-size-entry-args",
        "debug-load-reuse",
    ],
];

/// Size policy. Bounded hinted, constant-argument and single-use helper inlining
/// exposes dead branches. Expands bounded memory intrinsics before stack cleanup.
/// Runs code motion and value numbering after scalar cleanup. Exact unrolling
/// is limited to index loops whose private arrays can be eliminated.
/// Mandatory frontend inlining still runs to satisfy language/operand contracts.
/// This is an IR growth policy, not a guarantee about final machine-code size.
pub const SIZE_PIPELINE: &[&str] = &concat::<{ total_len(SIZE_PARTS) }>(SIZE_PARTS);

/// Replaces memcpy, memmove and memset of a constant 0 to 32 bytes with loads
/// and stores, as `small-memory` does, outside any pass pipeline. `-O0` runs
/// it before code generation; the IR optimization tier stays None.
/// `scalar_only` keeps the expansion out of vector registers.
pub fn expand_small_memory(module: &mut Module, scalar_only: bool) {
    if module.special_entry_contract().is_some() {
        return;
    }
    for function in &mut module.functions {
        if small_memory::run(function, small_memory::MAX_BYTES, scalar_only) {
            function.compact();
        }
    }
}

pub fn optimize_with_tier(module: &mut Module, tier: OptimizationTier) -> Result<(), OptError> {
    run_passes(module, tier.pipeline())
}

const FULL_ROUND_MEMORY: [&str; 7] = concat(&[
    &["inline-cheap-reserve"],
    &RELEASE_ROUND_SCALAR,
    &["small-memory"],
]);

const FULL_ROUND_CLEANUP: [&str; 5] =
    ["stack-forward", "stack-notrap", "instcombine", "dce", "gcm"];

// The abs, dot-product and scalar reduction rewrites find their loops in the
// first round; later rounds only vectorize loops that inlining exposed.
const FULL_FIRST_LOOPS: [&str; 5] = [
    "adjacent-abs",
    "fast-loop-dot",
    "loop-jam",
    "loop-vectorize",
    "loop-reduce",
];

const FULL_ROUND: [&str; 13] =
    concat(&[&FULL_ROUND_MEMORY, &FULL_ROUND_CLEANUP, &["loop-vectorize"]]);

const FULL_EPILOGUE: [&str; 44] = [
    "load-reuse",
    "stack-promote-large",
    "phi-simplify",
    "dce",
    "simplify-cfg",
    "auto-loop-batch",
    "loop-strength-reduce",
    "instcombine",
    "loop-reduce-multi",
    "loop-unroll",
    // Rotation exposes single-block word copies that loop-copy can widen.
    "loop-rotate",
    "loop-copy",
    "phi-simplify",
    "constant-args",
    "switch-operand",
    "known-bits",
    "simplify-cfg",
    "loop-unroll-exact",
    "load-reuse",
    "inline-late-record-copy",
    "short-record-copies",
    "short-memcmp",
    "empty-calls",
    "inline-guards",
    // No later pass inlines.
    "discard-inline-only",
    // Remove dead symbol addresses before computing module reachability.
    // Dropping unreachable functions does not change liveness in survivors.
    "dce",
    "unused-functions",
    "private-aggregate-cleanup",
    "fast-math",
    "internal-fast-calls",
    "tail-calls",
    "thread-edges",
    "fold-zero-byte-suffix",
    "outline-cold",
    "loop-unroll-words",
    "specialize-single-count-exit",
    "thread-entry-status",
    "range-checks",
    "switch-tables",
    "thread-boolean-edges",
    "select-arms-fold",
    "loop-addresses",
    "x86-size-local",
    "debug-load-reuse",
];

// Inlining freezes its templates at each invocation. Cleanup exposes smaller
// helpers for subsequent rounds, while each inliner retains its growth limits.
// Keep the measured order, including code motion and loop passes between rounds;
// cheaper schedules did not preserve the same workload/code-size tradeoffs.
// Convert only private abs triangles before vectorization; this moves a single
// wrapping negation, never a memory access or a potentially trapping operation.
// Vectorize extended reductions before unrolling and rotation: unrolling first
// leaves only a remainder loop too short to vectorize. Reuse memory facts after
// exact unrolling exposes scalar store/load chains, then number the newly
// equivalent pure expressions. Keep phi cleanup late and
// omit an extra GCM: broader schedules regressed Lua fib in app screening.
// Finalize private call transport only after IR rewrites. Physical preservation
// summaries are built by codegen from the final selected/allocated leaf bodies.
// Scalarize bounded private pairs before finalizing calling conventions, and
// run the associated cleanup only if transport actually changed the module.
// Also do this before freezing the first inliner templates: scalar cleanup
// removes aggregate homes and avoids charging byval snapshots at every site.
// Retain the late invocation for signatures exposed by intervening rewrites.
// Fold operations on literals before the first inliner, as in Balanced.
const FULL_PARTS: &[&[&str]] = &[
    &["specialize-zero-flags"],
    &["word-pairs"],
    &["private-aggregate-cleanup"],
    &["known-bits"],
    &["const-fold"],
    &["devirtualize-const-table"],
    &["loop-matmul"],
    &FULL_ROUND_MEMORY,
    // The first memory expansion exposes reads of immutable literal bytes.
    &["constant-data"],
    &FULL_ROUND_CLEANUP,
    &FULL_FIRST_LOOPS,
    // Retire helpers made unreachable by the first inlining round before
    // building the remaining templates. The epilogue handles later changes.
    &["unused-functions"],
    &FULL_ROUND,
    &FULL_ROUND,
    &FULL_EPILOGUE,
];

/// The passes `keel compile -O` runs: private aggregate cleanup, constant
/// folding, three bounded rounds, then memory/loop, known-bit, call and reachability cleanup.
pub const DEFAULT_PIPELINE: &[&str] = &concat::<{ total_len(FULL_PARTS) }>(FULL_PARTS);

const fn total_len(parts: &[&[&str]]) -> usize {
    let mut total = 0;
    let mut i = 0;
    while i < parts.len() {
        total += parts[i].len();
        i += 1;
    }
    total
}

/// Joins pipeline parts; `N` must be their total length.
const fn concat<const N: usize>(parts: &[&[&'static str]]) -> [&'static str; N] {
    let mut passes = [""; N];
    let mut next = 0;
    let mut i = 0;
    while i < parts.len() {
        let mut j = 0;
        while j < parts[i].len() {
            passes[next] = parts[i][j];
            next += 1;
            j += 1;
        }
        i += 1;
    }
    assert!(next == N);
    passes
}

pub fn find_pass(name: &str) -> Option<&'static dyn Pass> {
    PASSES.iter().copied().find(|p| p.name() == name)
}

#[derive(Debug)]
pub enum OptError {
    UnknownPass(String),
    /// A function requested an optimization policy that cannot be implemented.
    FunctionPolicy {
        func: String,
        message: String,
    },
    /// A pass left a function the verifier rejects: a bug in the pass.
    Verifier {
        pass: &'static str,
        func: String,
        errors: Vec<VerifierError>,
    },
}

impl fmt::Display for OptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OptError::FunctionPolicy { func, message } => write!(f, "@{func}: {message}"),
            OptError::UnknownPass(name) => {
                let names: Vec<&str> = PASSES.iter().map(|p| p.name()).collect();
                write!(f, "unknown pass `{name}`; passes are: {}", names.join(", "))
            }
            OptError::Verifier { pass, func, errors } => {
                write!(f, "pass `{pass}` broke @{func}:")?;
                for e in errors {
                    write!(f, "\n  {e}")?;
                }
                Ok(())
            }
        }
    }
}
impl std::error::Error for OptError {}

/// One optimizer invocation: the passes, their target context, scoped
/// options and an optional report. [`Pipeline::run`] is the single entry
/// point; the `optimize*` and `run_*` functions are shorthands for it.
pub struct Pipeline<'a> {
    passes: Vec<&'a dyn Pass>,
    context: OptimizationContext,
    options: OptimizeOptions,
    report: Option<&'a mut OptimizationReport>,
    trace: Option<&'a mut dyn std::io::Write>,
    inline_allowance: usize,
    inline_round_growth: Option<usize>,
    inline_limits: InlineLimits,
    workers: std::num::NonZeroUsize,
}

impl fmt::Debug for Pipeline<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let passes: Vec<_> = self.passes.iter().map(|pass| pass.name()).collect();
        f.debug_struct("Pipeline")
            .field("passes", &passes)
            .field("context", &self.context)
            .field("options", &self.options)
            .field("report", &self.report.is_some())
            .field("trace", &self.trace.is_some())
            .field("workers", &self.workers)
            .finish()
    }
}

impl<'a> Pipeline<'a> {
    /// Custom or built-in passes, with the portable context and default options.
    pub fn new(passes: &[&'a dyn Pass]) -> Self {
        Self {
            passes: passes.to_vec(),
            context: OptimizationContext::default(),
            options: OptimizeOptions::default(),
            report: None,
            trace: None,
            inline_allowance: 0,
            inline_round_growth: None,
            inline_limits: InlineLimits::default(),
            workers: std::num::NonZeroUsize::MIN,
        }
    }

    /// Registered passes by name.
    pub fn named(names: &[&str]) -> Result<Self, OptError> {
        let passes = names
            .iter()
            .map(|&name| find_pass(name).ok_or_else(|| OptError::UnknownPass(name.to_string())))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self::new(&passes))
    }

    pub fn context(mut self, context: OptimizationContext) -> Self {
        self.context = context;
        self
    }

    pub fn options(mut self, options: OptimizeOptions) -> Self {
        self.options = options;
        self
    }

    /// Records each invocation. Partial observations remain available if a
    /// verifier fails; observation performs exactly the ordinary checks. Each
    /// observation records its policy, so one report may span several runs.
    pub fn report(mut self, report: &'a mut OptimizationReport) -> Self {
        self.report = Some(report);
        self
    }

    /// Where the `bisect_verbose` and `print_changed` traces go; standard
    /// error by default.
    pub fn trace(mut self, out: &'a mut dyn std::io::Write) -> Self {
        self.trace = Some(out);
        self
    }

    /// Enables merged-module inlining with the sum of [`InlineBudget::allowance`]
    /// over the inputs. Full uses that sum as a floor. Balanced scales its
    /// per-round allowance from that sum up to a fixed ceiling.
    pub fn inline_allowance(mut self, instructions: usize) -> Self {
        self.inline_allowance = instructions;
        self
    }

    /// Replaces the per-round allowance of Balanced, for a module that shares
    /// the one of its program with other modules.
    #[must_use]
    pub fn inline_round_growth(mut self, instructions: Option<usize>) -> Self {
        self.inline_round_growth = instructions;
        self
    }

    /// The sizes `inline-cheap-reserve` accepts, instead of the defaults.
    pub fn inline_limits(mut self, limits: InlineLimits) -> Self {
        self.inline_limits = limits;
        self
    }

    /// Allows batching independent passes on large modules within a caller's
    /// worker budget, including the calling thread. Defaults to one worker
    /// and caps the budget at 32.
    /// Verification, reporting, tracing, and x86 per-function target selection
    /// use the serial schedule.
    pub fn workers(mut self, workers: std::num::NonZeroUsize) -> Self {
        self.workers = workers;
        self
    }

    /// Runs the passes in order, restoring declared canonical entry
    /// requirements and honoring function optimization attributes. Then
    /// [compacts](Function::compact) every function, so instruction handles
    /// from before the run are invalid afterwards; instructions keep their
    /// printed names ([`Function::inst_name`]).
    pub fn run(self, module: &mut Module) -> Result<(), OptError> {
        self.run_using(module, None)
    }

    /// Like [Self::run], borrowing additional workers for each eligible
    /// function-pass batch up to the limit set by [Self::workers].
    pub fn run_with_schedule<'batch>(
        self,
        module: &mut Module,
        borrow: &'batch keel_util::workers::BorrowWorkers<'batch>,
    ) -> Result<(), OptError> {
        self.run_using(module, Some(borrow))
    }

    fn run_using<'batch>(
        mut self,
        module: &mut Module,
        batch_schedule: Option<&'batch keel_util::workers::BorrowWorkers<'batch>>,
    ) -> Result<(), OptError> {
        validate_cleanup(&self.passes, &[]);
        if module.special_entry_contract().is_some() {
            return Ok(());
        }
        let mut math_changed = false;
        for function in &mut module.functions {
            // The fill loop can live in a helper called by the runtime entry point.
            self.context.disable_memset_idiom |=
                matches!(function.name.as_str(), "memset" | "bzero");
            let policy = keel_ir::FunctionPolicy::resolve(&function.attrs).map_err(|message| {
                OptError::FunctionPolicy {
                    func: function.name.clone(),
                    message,
                }
            })?;
            if let Some(enabled) = policy.fast_math {
                math_changed |= function.attrs.fast_math != enabled;
                function.attrs.fast_math = enabled;
            }
        }
        if math_changed {
            module.sync_function_attrs();
        }
        if let Some(name) = self
            .options
            .disabled
            .iter()
            .find(|&name| find_pass(name).is_none() && !contains_pass(&self.passes, name))
        {
            return Err(OptError::UnknownPass(name.clone()));
        }
        let mut stderr = std::io::stderr();
        let out: Option<&mut dyn std::io::Write> = match self.trace.take() {
            Some(out) => Some(&mut *out),
            None if self.options.traces() => Some(&mut stderr),
            None => None,
        };
        let mut trace = Trace {
            options: &self.options,
            out,
            invocations: 0,
            inline_allowance: self.inline_allowance,
            inline_round_growth: self.inline_round_growth,
            inline_limits: self.inline_limits,
            workers: self.workers,
            batch_schedule,
        };
        let result = match function_policy::run(
            module,
            &self.passes,
            self.context,
            self.report.as_deref_mut(),
            &mut trace,
        ) {
            Some(result) => result,
            None => execute_pipeline(module, &self.passes, self.context, self.report, &mut trace),
        };
        result?;
        // Passes leave removed instructions and spare room behind; drop
        // them before code generation reads the functions.
        for function in &mut module.functions {
            function.compact();
            function.shrink_to_fit();
        }
        Ok(())
    }
}

/// Runs [`DEFAULT_PIPELINE`].
pub fn optimize(module: &mut Module) -> Result<(), OptError> {
    run_passes(module, DEFAULT_PIPELINE)
}

/// Runs the named passes, in order, on every function in `module`.
pub fn run_passes(module: &mut Module, names: &[&str]) -> Result<(), OptError> {
    Pipeline::named(names)?.run(module)
}

/// Runs named passes with target SIMD capabilities; ordinary passes ignore the target.
pub fn run_passes_for_target(
    module: &mut Module,
    names: &[&str],
    target: VectorTarget,
) -> Result<(), OptError> {
    Pipeline::named(names)?.context(target.into()).run(module)
}

/// Observed counterpart to [`run_passes_for_target`].
pub fn run_passes_for_target_with_report(
    module: &mut Module,
    names: &[&str],
    target: VectorTarget,
    report: &mut OptimizationReport,
) -> Result<(), OptError> {
    Pipeline::named(names)?
        .context(target.into())
        .report(report)
        .run(module)
}

/// Runs custom or built-in passes with the portable context.
pub fn run_pipeline(module: &mut Module, passes: &[&dyn Pass]) -> Result<(), OptError> {
    Pipeline::new(passes).run(module)
}

// One bit per deterministic pass instance on each function. Reserve two bits
// for canonical form and for content unchanged since the repeated round
// began. Long custom pipelines can span more than one word.
#[derive(Clone, Copy)]
struct Slot(usize);

const CANONICAL: Slot = Slot(0);
const SETTLED: Slot = Slot(1);

struct PassState<'a>(&'a mut [u64]);

impl PassState<'_> {
    fn has(&self, slot: Slot) -> bool {
        self.0[slot.0 / 64] & (1 << (slot.0 % 64)) != 0
    }

    fn mark(&mut self, slot: Slot) {
        self.0[slot.0 / 64] |= 1 << (slot.0 % 64);
    }

    fn invalidate(&mut self, arrangement_only: bool) {
        let settled = arrangement_only && self.has(SETTLED);
        self.0.fill(0);
        if settled {
            self.mark(SETTLED);
        }
    }

    fn record(&mut self, pass: &dyn Pass, slot: Option<Slot>, changed: bool) {
        if changed {
            self.invalidate(pass.arranges_values());
        } else if let Some(slot) = slot {
            self.mark(slot);
        }
        if pass.produces_canonical_form() {
            self.mark(CANONICAL);
        }
    }
}

struct PassStates {
    slots: Vec<Option<Slot>>,
    words: usize,
    bits: Vec<u64>,
    changed: Vec<bool>,
}

impl PassStates {
    fn new(functions: usize, passes: &[&dyn Pass]) -> Self {
        // Names describe passes. Configured instances have independent slots.
        let mut unique: Vec<&dyn Pass> = Vec::new();
        let slots = passes
            .iter()
            .map(|&pass| {
                if !pass.deterministic() {
                    return None;
                }
                let index = unique
                    .iter()
                    .position(|&other| std::ptr::eq(other, pass))
                    .unwrap_or_else(|| {
                        unique.push(pass);
                        unique.len() - 1
                    });
                Some(Slot(index + 2))
            })
            .collect();
        let words = (unique.len() + 2).div_ceil(64);
        Self {
            slots,
            words,
            bits: vec![0; functions * words],
            changed: Vec::new(),
        }
    }

    fn functions(&mut self) -> impl Iterator<Item = PassState<'_>> {
        self.bits.chunks_exact_mut(self.words).map(PassState)
    }

    // A module pass can change the function count. New rows start clear.
    fn module_changed(&mut self) {
        self.bits.resize(self.words * self.changed.len(), 0);
        for (bits, &changed) in self.bits.chunks_exact_mut(self.words).zip(&self.changed) {
            if changed {
                bits.fill(0);
            }
        }
    }
}

/// The longest run of passes that the same passes precede, or an empty range.
fn repeated_round(passes: &[&dyn Pass]) -> std::ops::Range<usize> {
    for length in (2..=passes.len() / 2).rev() {
        for start in length..=passes.len() - length {
            let round = start..start + length;
            if round
                .clone()
                .all(|i| std::ptr::eq(passes[i], passes[i - length]))
            {
                return round;
            }
        }
    }
    0..0
}

/// Panics, naming the pass, when a pass that reported no change modified
/// `func`. The manager skips verification of such a body and the clean cache
/// skips later runs on it, so the lie would otherwise surface far away.
fn assert_unchanged(pass: &str, func: &Function, before: u64) {
    assert!(
        func.fingerprint() == before,
        "pass `{pass}` reported no change but modified @{}",
        func.name
    );
}

fn name_key(name: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = keel_ir::fxhash::FxHasher::default();
    name.hash(&mut h);
    h.finish()
}

/// Releases reusable scratch when a pipeline ends, however it ends.
struct ClearScratch;

impl Drop for ClearScratch {
    fn drop(&mut self) {
        scratch::clear();
    }
}

/// Validates cleanup graphs before any invocation can mutate the module.
fn validate_cleanup(passes: &[&dyn Pass], parents: &[&dyn Pass]) {
    for &pass in passes {
        assert!(
            !parents.iter().any(|&parent| std::ptr::eq(parent, pass)),
            "cyclic cleanup sequence"
        );
        assert!(
            parents.is_empty() || !pass.uses_inline_budget(),
            "cleanup cannot charge an inlining allowance"
        );
        if !pass.cleanup_passes().is_empty() {
            let mut nested = parents.to_vec();
            nested.push(pass);
            validate_cleanup(pass.cleanup_passes(), &nested);
        }
    }
}

fn contains_pass(passes: &[&dyn Pass], name: &str) -> bool {
    passes
        .iter()
        .any(|pass| pass.name() == name || contains_pass(pass.cleanup_passes(), name))
}

/// One mutation/verification state machine; observation only measures its boundaries.
fn execute_pipeline(
    module: &mut Module,
    passes: &[&dyn Pass],
    context: OptimizationContext,
    report: Option<&mut OptimizationReport>,
    trace: &mut Trace<'_, '_, '_>,
) -> Result<(), OptError> {
    execute_sequence(module, passes, context, report, trace, None, None)
}

fn execute_sequence(
    module: &mut Module,
    passes: &[&dyn Pass],
    context: OptimizationContext,
    mut report: Option<&mut OptimizationReport>,
    trace: &mut Trace<'_, '_, '_>,
    parent_index: Option<usize>,
    scope: Option<&(dyn Fn(&Function) -> bool + Sync)>,
) -> Result<(), OptError> {
    // Preserve opaque entry/return bodies until target-specific lowering can
    // establish their register, frame and control-flow contracts.
    if module.special_entry_contract().is_some() {
        return Ok(());
    }
    use std::time::Instant;
    let target = context.target;
    let reporting = report.is_some();
    let options = trace.options;
    let verification_enabled = options.verification.enabled();
    // Check the no-change contract wherever verification is on, and in every
    // debug build even when a caller disabled verification.
    let audit_unchanged = verification_enabled || cfg!(debug_assertions);
    // Each function's name key and fingerprint, by index, as of its last
    // check; `None` once a pass may have changed it. A function a pass leaves
    // unchanged keeps its entry, so each function is hashed about once per
    // pass run instead of once per pipeline entry.
    let mut prints: Vec<Option<(u64, u64)>> = Vec::new();
    profiling::scope!("optimization");
    let _clear = ClearScratch;
    let _analyses = analysis::Session::new();
    let mut states = PassStates::new(module.functions.len(), passes);
    let uses_inline_budget = passes.iter().any(|pass| pass.uses_inline_budget());
    let mut inline_budget = if uses_inline_budget {
        let mut budget = InlineBudget::new(module);
        budget.limits = trace.inline_limits;
        budget
    } else {
        InlineBudget::default()
    };
    inline_budget.set_merged_allowance(trace.inline_allowance, trace.inline_round_growth);
    let parallel_workers = trace.workers.get().min(parallel::MAX_WORKERS);
    let can_batch = parallel_workers > 1
        && !audit_unchanged
        && !reporting
        && trace.out.is_none()
        && options.bisect_limit.is_none()
        && !options.traces()
        && !cfg!(feature = "profile-with-tracy");
    let instructions = if can_batch {
        module.functions.iter().map(Function::num_insts).sum()
    } else {
        0
    };
    let min_functions = if instructions >= parallel::MIN_INSTRUCTIONS {
        32
    } else {
        parallel::MIN_FUNCTIONS
    };
    // Many functions repay every worker, whatever their size.
    let fixed_workers = if module.functions.len() >= parallel::MIN_FUNCTIONS {
        parallel_workers
    } else {
        parallel_workers.min(instructions / parallel::INSTRUCTIONS_PER_WORKER)
    };
    let repeated = repeated_round(passes);
    let first_round = repeated.start - repeated.len();
    let mut remaining = passes.iter().copied().enumerate().peekable();
    while let Some((index, pass)) = remaining.next() {
        let pipeline_index = parent_index.unwrap_or(index);
        if index == first_round && !repeated.is_empty() {
            for mut state in states.functions() {
                state.mark(SETTLED);
            }
        }
        let repeats = repeated.contains(&index);
        if trace.exhausted() {
            break;
        }
        if options.disabled.iter().any(|name| name == pass.name()) {
            continue;
        }
        if can_batch
            && module.functions.len() >= min_functions
            && pass.parallel_function_pass()
            && (target != VectorTarget::X86Sse2
                || module
                    .functions
                    .iter()
                    .all(|func| !func.attrs.x86_no_sse && func.attrs.target_features.is_empty()))
        {
            let slot = |index: usize| states.slots[index].expect("deterministic parallel pass");
            let mut batch = vec![(pass, slot(index))];
            while remaining.peek().is_some_and(|(next, pass)| {
                pass.parallel_function_pass()
                    && ![first_round, repeated.start, repeated.end].contains(next)
            }) {
                let (next, pass) = remaining.next().expect("batch lookahead succeeded");
                if !options.disabled.iter().any(|name| name == pass.name()) {
                    batch.push((pass, slot(next)));
                }
            }
            let slots = trace
                .batch_schedule
                .map(|borrow| borrow(parallel_workers - 1));
            let workers = match &slots {
                Some(slots) => {
                    parallel::Workers::Borrowed(1 + slots.count().min(parallel_workers - 1))
                }
                None => parallel::Workers::Fixed(fixed_workers.max(1)),
            };
            parallel::run_batch(
                &mut module.functions,
                &mut states,
                parallel::Batch {
                    passes: &batch,
                    repeats,
                    scope,
                },
                context,
                workers,
            );
            continue;
        }
        profiling::scope!("pass", pass.name());
        let before = reporting.then(|| IrCounts::module(module));
        let mut inline_sites = reporting.then(Vec::new);
        if audit_unchanged {
            prints.resize(module.functions.len(), None);
            for (print, func) in prints.iter_mut().zip(&module.functions) {
                print.get_or_insert_with(|| (name_key(&func.name), func.fingerprint()));
            }
        }
        if reporting {
            report::clear_rule_hits();
        }
        let start = reporting.then(Instant::now);
        states.changed.clear();
        let module_changed = pass.run_module(
            module,
            &mut ModuleContext {
                enabled: &|f| pass.enabled_for(f) && scope.is_none_or(|enabled| enabled(f)),
                sites: inline_sites.as_mut(),
                changed: &mut states.changed,
                budget: &mut inline_budget,
                layout: context.layout,
                target: context.target,
            },
        );
        let pass_ns = start.map_or(0, |start| start.elapsed().as_nanos());
        if let Some(changed) = module_changed {
            states.changed.resize(module.functions.len(), changed);
        }
        if uses_inline_budget && let Some(report) = report.as_deref_mut() {
            report.inline_budget = Some(inline_budget.clone());
        }
        if let Some(changed) = module_changed {
            trace.admit(pass.name(), None);
            let old_len = states.bits.len() / states.words;
            states.module_changed();
            #[cfg(debug_assertions)]
            module
                .functions
                .iter()
                .for_each(analysis::debug_check_stamp);
            if audit_unchanged {
                // Functions keep their names across module passes; indices
                // shift when a pass removes one.
                let old = std::mem::take(&mut prints);
                prints = module
                    .functions
                    .iter()
                    .enumerate()
                    .map(|(index, func)| {
                        if index >= old_len || states.changed.get(index) != Some(&false) {
                            return None;
                        }
                        let key = name_key(&func.name);
                        let before = old
                            .get(index)
                            .copied()
                            .flatten()
                            .filter(|&(k, _)| k == key)
                            .or_else(|| old.iter().flatten().find(|&&(k, _)| k == key).copied());
                        if let Some((_, before)) = before {
                            assert_unchanged(pass.name(), func, before);
                        }
                        before
                    })
                    .collect();
            }
            for (index, func) in module.functions.iter().enumerate() {
                if index >= old_len || states.changed.get(index) != Some(&false) {
                    trace.changed(pass.name(), func);
                }
            }
            // The last verification still covers every unchanged body.
            let (result, verification_ns) =
                observe_verification(verification_enabled, reporting, || {
                    module
                        .functions
                        .iter()
                        .enumerate()
                        .filter(|&(index, _)| {
                            index >= old_len || states.changed.get(index) != Some(&false)
                        })
                        .try_for_each(|(_, func)| {
                            verify_after(func, pass.name(), verification_enabled)
                        })
                });
            if let Some(report) = report.as_deref_mut() {
                report.invocations.push(PassObservation {
                    pipeline_index,
                    pass: pass.name(),
                    target,
                    function: None,
                    changed,
                    pass_ns,
                    verification_enabled,
                    verification_ns,
                    restoration_ns: 0,
                    restoration_verification_ns: 0,
                    restoration_changed: None,
                    before: before.expect("reporting captured module counts"),
                    after: IrCounts::module(module),
                    inline_sites: inline_sites.expect("reporting enabled module observations"),
                    rules: report::take_rule_hits(),
                });
            }
            result?;
            if changed && !pass.cleanup_passes().is_empty() {
                execute_sequence(
                    module,
                    pass.cleanup_passes(),
                    context,
                    report.as_deref_mut(),
                    trace,
                    Some(pipeline_index),
                    Some(&|f| pass.enabled_for(f) && scope.is_none_or(|enabled| enabled(f))),
                )?;
                states.changed = vec![true; module.functions.len()];
                states.module_changed();
                prints.resize(module.functions.len(), None);
                prints.fill(None);
            }
            continue;
        }
        let slot = states.slots[index];
        for (index, (func, mut state)) in module
            .functions
            .iter_mut()
            .zip(states.functions())
            .enumerate()
        {
            if !pass.enabled_for(func) || scope.is_some_and(|enabled| !enabled(func)) {
                continue;
            }
            let scalar_x86 = context.target == VectorTarget::X86Sse2 && func.attrs.x86_no_sse;
            // The portable target below still has 128-bit vectors.
            if scalar_x86 && pass.family() == PassFamily::Vectorize {
                continue;
            }
            let before = reporting.then(|| IrCounts::function(func));
            let clean = slot.is_some_and(|slot| state.has(slot));
            if clean && (pass.requires_canonical_form() || pass.produces_canonical_form()) {
                state.mark(CANONICAL);
            }
            if clean || repeats && slot.is_some() && state.has(SETTLED) {
                if let Some(report) = report.as_deref_mut() {
                    let before = before.expect("reporting captured function counts");
                    report.invocations.push(PassObservation {
                        pipeline_index,
                        pass: pass.name(),
                        target,
                        function: Some(func.name.clone()),
                        changed: false,
                        pass_ns: 0,
                        verification_enabled,
                        verification_ns: 0,
                        restoration_ns: 0,
                        restoration_verification_ns: 0,
                        restoration_changed: None,
                        after: before.clone(),
                        before,
                        inline_sites: Vec::new(),
                        rules: Vec::new(),
                    });
                }
                continue;
            }
            if !trace.admit(pass.name(), Some(&func.name)) {
                break;
            }
            // No module hook ran, so the function is as fingerprinted.
            let mut before_run = prints.get(index).copied().flatten().map(|(_, print)| print);
            let mut restoration_ns = 0;
            let mut restoration_verification_ns = 0;
            let mut restoration_changed = None;
            if pass.requires_canonical_form() && !state.has(CANONICAL) {
                let start = reporting.then(Instant::now);
                let restored = canonicalize::run(func);
                if restored {
                    state.invalidate(true);
                    trace.changed("canonicalize", func);
                    before_run = audit_unchanged.then(|| func.fingerprint());
                } else if let Some(before) = before_run {
                    assert_unchanged("canonicalize", func, before);
                }
                restoration_changed = Some(restored);
                restoration_ns = start.map_or(0, |start| start.elapsed().as_nanos());
                let (result, ns) = observe_verification(verification_enabled, reporting, || {
                    verify_after(func, "canonicalize", verification_enabled)
                });
                restoration_verification_ns = ns;
                // Failed restoration stops before the requested pass; it has no
                // completed invocation to append to the report.
                result?;
                state.mark(CANONICAL);
            }
            if reporting {
                report::clear_rule_hits();
            }
            let start = reporting.then(Instant::now);
            let function_context = OptimizationContext {
                canonical: pass.requires_canonical_form(),
                target: if scalar_x86 {
                    VectorTarget::Portable
                } else {
                    context.target
                },
                scalar_memory_expansion: scalar_x86 || context.scalar_memory_expansion,
                capabilities: if context.target == VectorTarget::X86Sse2 {
                    func.attrs
                        .target_features
                        .vector_capabilities(context.capabilities)
                        .map_err(|message| OptError::FunctionPolicy {
                            func: func.name.clone(),
                            message,
                        })?
                } else {
                    context.capabilities
                },
                ..context
            };
            let changed = pass.run(func, &function_context);
            let pass_ns = start.map_or(0, |start| start.elapsed().as_nanos());
            #[cfg(debug_assertions)]
            analysis::debug_check_stamp(func);
            if !changed && let Some(before) = before_run {
                assert_unchanged(pass.name(), func, before);
            }
            if let Some(print) = prints.get_mut(index) {
                *print = before_run
                    .filter(|_| !changed)
                    .map(|before| (name_key(&func.name), before));
            }
            if changed {
                trace.changed(pass.name(), func);
            }
            state.record(pass, slot, changed);
            // An unchanged body is the one verified after its last change.
            let (result, verification_ns) =
                observe_verification(verification_enabled && changed, reporting, || {
                    verify_after(func, pass.name(), verification_enabled)
                });
            if let Some(report) = report.as_deref_mut() {
                report.invocations.push(PassObservation {
                    pipeline_index,
                    pass: pass.name(),
                    target,
                    function: Some(func.name.clone()),
                    changed,
                    pass_ns,
                    verification_enabled,
                    verification_ns,
                    restoration_ns,
                    restoration_verification_ns,
                    restoration_changed,
                    before: before.expect("reporting captured function counts"),
                    after: IrCounts::function(func),
                    inline_sites: Vec::new(),
                    rules: report::take_rule_hits(),
                });
            }
            result?;
        }
    }
    Ok(())
}
