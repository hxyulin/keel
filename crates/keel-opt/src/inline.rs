//! Bounded direct-call inlining of definitions with proven binding. Newly
//! cloned calls are not reconsidered, so growth and recursion cannot
//! recursively reconsider cloned sites. The binding-aware policies first
//! inline bounded tiny alwaysinline leaves (in Full, also tiny hinted leaves),
//! then the remaining alwaysinline sites with callees before callers, so a
//! cloned wrapper already contains its requested callees. Templates are frozen
//! when the ordinary sites start. Each priority and ordinary phase takes turns
//! across callers. Other policies consume budgets in layout order. ABI
//! by-value arguments get a fresh snapshot.
//! Instruction growth bounds the increase in layout instructions before cleanup;
//! the removed call pays for the jump entering the cloned body.
mod clone;
mod cold_site;
mod cost;
mod eligibility;
mod guard;
mod required;
mod schedule;
mod share_regions;
mod specialize;

pub(crate) use guard::INLINE_GUARDS;

pub(crate) use cost::CHEAP_MODULE_GROWTH;
pub use required::{
    InlineBranchHints, finalize_c_constant_queries, required_inline_asm,
    required_inline_asm_with_c_bodies, required_inline_asm_with_c_definitions,
    required_inline_asm_with_shared_regions,
};

use crate::{ModuleContext, Pass, PassFamily};
use cost::{FULL_GROWTH_INPUT_DIVISOR, FULL_MIN_MODULE_GROWTH};
use keel_ir::fxhash::FxHashMap;
use keel_ir::{Function, Inst, InstData, Module};
use schedule::{run_observed, run_observed_policy_budgeted, run_observed_policy_scoped};

/// How large a callee may be, and how far one caller may grow. Functions marked
/// `inlinehint` or `hot` may be twice as large. Optimization may still inline
/// larger callees by rules of their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InlineLimits {
    pub callee_blocks: usize,
    pub callee_instructions: usize,
    /// Calls inlined into one caller, not counting callees as small as a call.
    pub caller_calls: usize,
    /// Instructions inlining may add to one caller.
    pub caller_growth: usize,
}

impl Default for InlineLimits {
    fn default() -> Self {
        Self {
            callee_blocks: cost::MAX_BLOCKS,
            callee_instructions: cost::MAX_INSTS,
            caller_calls: cost::MAX_CALLS,
            caller_growth: cost::MAX_GROWTH,
        }
    }
}

/// Conservative Full expansion allowance shared by one optimization pipeline.
/// Charges cloned IR before cleanup; it is never replenished by simplification.
#[derive(Debug, Clone, Default)]
pub struct InlineBudget {
    /// Ordinary allowance fixed from pipeline-entry IR.
    pub limit: usize,
    /// Ordinary instructions charged so far.
    pub used: usize,
    /// Cheap-helper reserve instructions charged so far.
    pub reserve_used: usize,
    reserve_sites: usize,
    pub(crate) limits: InlineLimits,
    merged_round_limit: usize,
}
impl InlineBudget {
    pub(crate) fn new(module: &Module) -> Self {
        Self {
            limit: Self::allowance(module),
            ..Self::default()
        }
    }

    pub(crate) fn set_merged_allowance(&mut self, allowance: usize, round: Option<usize>) {
        if allowance != 0 {
            self.limit = self.limit.max(allowance);
            self.merged_round_limit = round.unwrap_or_else(|| Self::round_growth(allowance));
        }
    }
}

impl InlineBudget {
    /// The instructions that a Balanced round may add to a merged module with
    /// this `allowance`.
    #[must_use]
    pub fn round_growth(allowance: usize) -> usize {
        (allowance / (FULL_MIN_MODULE_GROWTH / cost::MAX_MODULE_GROWTH))
            .clamp(cost::MAX_MODULE_GROWTH, cost::MAX_MERGED_ROUND_GROWTH)
    }

    /// The ordinary allowance a pipeline starting from `module` gets: a
    /// small-module floor, or half of its instructions.
    pub fn allowance(module: &Module) -> usize {
        let instructions = module
            .functions
            .iter()
            .map(|f| f.layout_insts().count())
            .fold(0usize, usize::saturating_add);
        FULL_MIN_MODULE_GROWTH.max(instructions / FULL_GROWTH_INPUT_DIVISOR)
    }
}

pub(crate) static INLINE: crate::ModulePass = crate::ModulePass::scoped(
    "inline",
    "inline bounded private direct-call functions",
    |module, context| Some(run_scheduled(module, context, InlinePolicy::DEFAULT, false)),
)
.with_family(PassFamily::Inline);
const SIZE_INLINE_CLEANUP: &[&dyn Pass] = &[
    crate::SIMPLIFY_CFG,
    crate::CANONICALIZE,
    crate::INSTCOMBINE,
    crate::CALL_CONTRACTS,
    crate::SIMPLIFY_CFG,
    crate::GVN,
    crate::SMALL_MEMORY,
    crate::STACK_FORWARD,
    crate::STACK_NOTRAP,
    crate::LOAD_REUSE,
    crate::STACK_PROMOTE_LARGE,
    crate::PHI_SIMPLIFY,
    crate::DCE,
    crate::CONSTANT_RETURNS,
    crate::UNUSED_FUNCTIONS,
    // GVN above can merge the local copies that Size gave to each access.
    crate::GCM_SIZE,
    crate::DCE,
];

pub(crate) static INLINE_SIZE: crate::ModulePass = crate::ModulePass::scoped(
    "inline-size",
    "inline bounded hinted, constant-argument or single-use local helpers",
    |module, context| Some(run_scheduled(module, context, InlinePolicy::SIZE, false)),
)
.with_family(PassFamily::Inline);

pub(crate) static INLINE_SIZE_FRAMED: crate::ModulePass = crate::ModulePass::scoped(
    "inline-size-framed",
    "retry Size inlining in x86 callers that require a frame",
    |module, context| {
        if context.target != crate::VectorTarget::X86Sse2 {
            return Some(false);
        }
        let callers = module
            .functions
            .iter()
            .map(|f| context.enabled(f) && f.attrs.frame_pointer && !f.attrs.cold)
            .collect::<Vec<_>>();
        Some(
            callers.contains(&true)
                && run_selected(module, context, InlinePolicy::SIZE, &callers, false),
        )
    },
)
.with_family(PassFamily::Inline)
.with_cleanup(SIZE_INLINE_CLEANUP);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InlineCost {
    Default,
    Size,
    LateRecordCopy,
}

#[derive(Clone, Copy, Debug)]
struct InlinePolicy {
    admit_noninterposable: bool,
    cheap_reserve: bool,
    balanced_reserve: bool,
    cost: InlineCost,
    target: crate::VectorTarget,
}
impl InlinePolicy {
    const DEFAULT: Self = Self {
        admit_noninterposable: false,
        cheap_reserve: false,
        balanced_reserve: false,
        cost: InlineCost::Default,
        target: crate::VectorTarget::Portable,
    };
    const NONINTERPOSABLE: Self = Self {
        admit_noninterposable: true,
        ..Self::DEFAULT
    };
    const SIZE: Self = Self {
        cost: InlineCost::Size,
        ..Self::NONINTERPOSABLE
    };
}

/// Inlines into the enabled callers and records the functions it changed.
fn run_scheduled(
    module: &mut Module,
    context: &mut ModuleContext<'_>,
    policy: InlinePolicy,
    budgeted: bool,
) -> bool {
    let callers = module
        .functions
        .iter()
        .map(|f| context.enabled(f))
        .collect::<Vec<_>>();
    run_selected(module, context, policy, &callers, budgeted)
}

fn run_selected(
    module: &mut Module,
    context: &mut ModuleContext<'_>,
    policy: InlinePolicy,
    callers: &[bool],
    budgeted: bool,
) -> bool {
    let policy = InlinePolicy {
        target: context.target,
        ..policy
    };
    let sites = context.sites.as_deref_mut();
    let merged = context.budget.merged_round_limit != 0
        && policy.cost == InlineCost::Default
        && policy.admit_noninterposable;
    let report = if budgeted || merged {
        run_observed_policy_budgeted(module, sites, policy, Some(callers), context.budget)
    } else {
        run_observed_policy_scoped(module, sites, policy, Some(callers))
    };
    report.changed_callers(module, context.changed)
}

/// Binding-aware Full integration. Shares ordinary legality, growth budgets
/// and cloning, with bounded read-only leaves and one-level SCC wrappers.
/// Exported definitions require an exact-binding or equivalent-body promise.
pub(crate) static INLINE_NONINTERPOSABLE: crate::ModulePass = crate::ModulePass::scoped(
    "inline-noninterposable",
    "inline bounded direct-call functions with exact binding or equivalent bodies",
    |module, context| {
        Some(run_scheduled(
            module,
            context,
            InlinePolicy::NONINTERPOSABLE,
            false,
        ))
    },
)
.with_family(PassFamily::Inline);

pub(crate) static INLINE_BALANCED_RESERVE: crate::ModulePass = crate::ModulePass::scoped(
    "inline-balanced-reserve",
    "inline bounded direct calls, then retry small helpers from a reserve",
    |module, context| {
        Some(run_scheduled(
            module,
            context,
            InlinePolicy {
                balanced_reserve: true,
                ..InlinePolicy::NONINTERPOSABLE
            },
            false,
        ))
    },
)
.with_family(PassFamily::Inline);

/// Full policy: share an input-scaled module allowance, then fairly retry cheap
/// helper sites denied only by module growth. Caller and legality limits match
/// the ordinary policy.
pub(crate) static INLINE_CHEAP_RESERVE: crate::ModulePass = crate::ModulePass::scoped(
    "inline-cheap-reserve",
    "fair bounded cheap-helper reserve",
    |module, context| {
        Some(run_scheduled(
            module,
            context,
            InlinePolicy {
                cheap_reserve: true,
                ..InlinePolicy::NONINTERPOSABLE
            },
            true,
        ))
    },
)
.with_family(PassFamily::Inline)
.with_inline_budget();

pub(crate) static INLINE_LATE_RECORD_COPY: crate::ModulePass = crate::ModulePass::scoped(
    "inline-late-record-copy",
    "inline bounded local record-copy helpers after loop optimization",
    |module, context| {
        if !matches!(
            context.target,
            crate::VectorTarget::X86Sse2 | crate::VectorTarget::Aarch64Neon
        ) || !module.functions.iter().any(cost::late_record_copy)
        {
            return Some(false);
        }
        let changed = run_scheduled(
            module,
            context,
            InlinePolicy {
                cost: InlineCost::LateRecordCopy,
                ..InlinePolicy::NONINTERPOSABLE
            },
            true,
        );
        for (function, &changed) in module.functions.iter_mut().zip(context.changed.iter()) {
            if changed {
                crate::canonicalize::run(function);
                crate::instcombine::run(function);
                crate::simplify_cfg::run(function);
                crate::dce::run(function);
            }
        }
        Some(changed)
    },
)
.with_family(PassFamily::Inline)
.with_inline_budget();

/// Reasons an explicit alwaysinline request could not be honored. No stderr
/// side effects: embedders can display this report alongside their diagnostics.
#[derive(Debug, Default)]
pub struct InlineReport {
    pub changed: bool,
    pub skipped: Vec<InlineSkip>,
    /// Indices of the functions that received an inlined body.
    callers: Vec<usize>,
}

impl InlineReport {
    /// Marks the callers that changed; nothing else in the module does.
    fn changed_callers(&self, module: &Module, changed: &mut Vec<bool>) -> bool {
        changed.clear();
        changed.resize(module.functions.len(), false);
        for &index in &self.callers {
            changed[index] = true;
        }
        self.changed
    }
}
#[derive(Debug, PartialEq, Eq)]
pub struct InlineSkip {
    pub caller: String,
    pub callee: String,
    pub site: Inst,
    pub reason: &'static str,
}

pub fn run_with_report(module: &mut Module) -> InlineReport {
    run_observed(module, None)
}

/// Records on each function the call cycles of the whole program, for a split
/// that will hide some of their calls.
pub fn mark_program_cycles(module: &mut Module) {
    let definitions = definition_indices(module);
    let mut graph: Vec<Vec<usize>> = module
        .functions
        .iter()
        .map(|f| {
            direct_calls(f)
                .filter_map(|(_, decl)| definitions.get(decl.name.as_str()).copied())
                .collect()
        })
        .collect();
    drop(definitions);
    let (recursive, _) = recursive_members(&graph);
    let cyclic = expandable_cycles(module, &mut graph).unwrap_or_else(|| recursive.clone());
    for (i, f) in module.functions.iter_mut().enumerate() {
        f.program_cycle = match (recursive[i], cyclic[i]) {
            (_, true) => keel_ir::ProgramCycle::Expandable,
            (true, false) => keel_ir::ProgramCycle::NoReturn,
            (false, false) => keel_ir::ProgramCycle::None,
        };
    }
}

fn definition_indices(module: &Module) -> FxHashMap<&str, usize> {
    module
        .functions
        .iter()
        .enumerate()
        .map(|(i, f)| (f.name.as_str(), i))
        .collect()
}

fn direct_calls(f: &Function) -> impl Iterator<Item = (Inst, &keel_ir::FuncDecl)> {
    f.layout_insts()
        .filter_map(|(_, inst)| match f.inst_data(inst) {
            InstData::Call { func, .. }
            | InstData::ReturnCall { func, .. }
            | InstData::Invoke { func, .. } => Some((inst, f.callee(*func))),
            _ => None,
        })
}

// A `noinline noreturn` definition is neither expanded nor returned from,
// so calls to it end a path for the expansion check.
fn expandable_cycles(module: &Module, graph: &mut [Vec<usize>]) -> Option<Vec<bool>> {
    let mut removed = false;
    for calls in &mut *graph {
        let count = calls.len();
        calls.retain(|&callee| {
            let attrs = &module.functions[callee].attrs;
            !(attrs.noinline && attrs.noreturn)
        });
        removed |= calls.len() != count;
    }
    removed.then(|| recursive_members(graph).0)
}

// Iterative Kosaraju traversal: no host recursion, even on deep call chains.
// Only SCC members are recursive; an acyclic caller reaching a cycle is not.
// The second result is the first traversal's finish order: callees first.
fn recursive_members(graph: &[Vec<usize>]) -> (Vec<bool>, Vec<usize>) {
    let n = graph.len();
    let mut reverse = vec![Vec::new(); n];
    for (from, tos) in graph.iter().enumerate() {
        for &to in tos {
            reverse[to].push(from);
        }
    }
    let mut seen = vec![false; n];
    let mut order = Vec::with_capacity(n);
    let mut pending = Vec::new();
    for root in 0..n {
        if seen[root] {
            continue;
        }
        seen[root] = true;
        pending.push((root, 0));
        while let Some((node, next)) = pending.last_mut() {
            if let Some(&to) = graph[*node].get(*next) {
                *next += 1;
                if !seen[to] {
                    seen[to] = true;
                    pending.push((to, 0));
                }
            } else {
                order.push(*node);
                pending.pop();
            }
        }
    }
    seen.fill(false);
    let mut recursive = vec![false; n];
    let mut pending = Vec::new();
    let mut component = Vec::new();
    for &root in order.iter().rev() {
        if seen[root] {
            continue;
        }
        seen[root] = true;
        pending.push(root);
        component.clear();
        while let Some(node) = pending.pop() {
            component.push(node);
            for &to in &reverse[node] {
                if !seen[to] {
                    seen[to] = true;
                    pending.push(to);
                }
            }
        }
        if component.len() > 1 || graph[root].contains(&root) {
            for &node in &component {
                recursive[node] = true;
            }
        }
    }
    (recursive, order)
}

#[cfg(test)]
mod recursion_tests {
    use super::recursive_members;

    #[test]
    fn very_deep_graph_does_not_use_the_host_stack() {
        let n = 100_000;
        let mut graph: Vec<Vec<_>> = (0..n)
            .map(|i| if i + 1 < n { vec![i + 1] } else { vec![] })
            .collect();
        let (recursive, order) = recursive_members(&graph);
        assert!(recursive.iter().all(|&r| !r));
        assert!(order.iter().copied().eq((0..n).rev()));
        graph[n - 1].push(1);
        let (recursive, _) = recursive_members(&graph);
        assert!(!recursive[0]);
        assert!(recursive[1..].iter().all(|&r| r));
    }
}
