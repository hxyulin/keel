//! Freezes templates and call sites, orders the sites and applies budgets.
use super::clone::{inline_call, two_functions};
use super::cold_site::ColdBlocks;
use super::cost::{
    CHEAP_MODULE_GROWTH, CHEAP_MODULE_SITES, CHEAP_SITE_GROWTH, CallerLedger, HARD_STACK,
    LARGE_WRAPPER_GROWTH, LARGE_WRAPPER_SITE_STACK, LARGE_WRAPPER_STACK, MAX_MODULE_GROWTH,
    MAX_SCC_CALLER_INSTRUCTIONS, MAX_STACK, MERGED_LARGE_CALLER_BLOCKS,
    MERGED_LARGE_CALLER_SITE_GROWTH, ModuleLedger, SiteCost, Verdict, budget_verdict, charge,
    cheap_helper, code_insts, code_size, inline_cost, merged_callee_fits, profitability_reason,
    small_scc_wrapper, tiny_priority_leaf,
};
use super::eligibility::{ExceptionUse, InvokeSite, eligibility_reason, exception_site_reason};
use super::guard;
use super::{
    InlineBudget, InlineCost, InlinePolicy, InlineReport, InlineSkip, definition_indices,
    direct_calls, expandable_cycles, recursive_members,
};
use crate::InlineSite;
use keel_ir::fxhash::FxHashMap;
use keel_ir::{Function, Inst, InstData, Module};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Template {
    Body,
    StackWriter,
    Specialize,
    Rejected(&'static str),
}

impl Template {
    fn available(self) -> bool {
        !matches!(self, Self::Rejected(_))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Priority,
    Required,
    Ordinary,
}

#[derive(Clone, Copy)]
struct Call {
    inst: Inst,
    definition: Option<usize>,
    phase: Phase,
    /// The site's block is cold at pass entry.
    cold: bool,
}

// The cheap reserve gives each caller one site per sweep. Other policies
// keep all sites of a caller together in layout order.
fn append_calls(
    schedule: &mut Vec<(usize, Call)>,
    callers: impl Iterator<Item = (usize, impl Iterator<Item = Call>)>,
    rotate: bool,
) {
    if !rotate {
        for (index, calls) in callers {
            schedule.extend(calls.map(|call| (index, call)));
        }
        return;
    }
    let mut queues: std::collections::VecDeque<_> = callers.collect();
    while let Some((index, mut calls)) = queues.pop_front() {
        if let Some(call) = calls.next() {
            schedule.push((index, call));
            queues.push_back((index, calls));
        }
    }
}

pub(super) fn run_observed(
    module: &mut Module,
    sites: Option<&mut Vec<InlineSite>>,
) -> InlineReport {
    run_observed_policy(module, sites, false, false)
}

fn run_observed_policy(
    module: &mut Module,
    sites: Option<&mut Vec<InlineSite>>,
    admit_noninterposable: bool,
    cheap_reserve: bool,
) -> InlineReport {
    run_observed_policy_scoped(
        module,
        sites,
        InlinePolicy {
            admit_noninterposable,
            cheap_reserve,
            cost: InlineCost::Default,
            ..InlinePolicy::DEFAULT
        },
        None,
    )
}

pub(super) fn run_observed_policy_scoped(
    module: &mut Module,
    sites: Option<&mut Vec<InlineSite>>,
    policy: InlinePolicy,
    callers: Option<&[bool]>,
) -> InlineReport {
    let mut budget = if policy.cheap_reserve {
        InlineBudget::new(module)
    } else {
        InlineBudget::default()
    };
    run_observed_policy_budgeted(module, sites, policy, callers, &mut budget)
}

pub(super) fn run_observed_policy_budgeted(
    module: &mut Module,
    mut sites: Option<&mut Vec<InlineSite>>,
    policy: InlinePolicy,
    callers: Option<&[bool]>,
    shared: &mut InlineBudget,
) -> InlineReport {
    let InlinePolicy {
        admit_noninterposable,
        cheap_reserve,
        balanced_reserve,
        cost: cost_policy,
        target,
    } = policy;
    let merged = shared.merged_round_limit != 0 && cost_policy == InlineCost::Default;
    let balanced_reserve = balanced_reserve && !merged && target != crate::VectorTarget::Portable;
    let limits = shared.limits;
    let admit_aarch64_helpers = cheap_reserve && target == crate::VectorTarget::Aarch64Neon;
    let flatten = module.functions.iter().any(|f| f.attrs.flatten);
    let removable_limit = match target {
        crate::VectorTarget::X86Sse2 => 256,
        crate::VectorTarget::Aarch64Neon => 512,
        crate::VectorTarget::Portable => 128,
    };
    // Growing an interpreter's dispatch function can change register
    // pressure and edge copies throughout its hot loop.
    let large_dispatch = (merged || (cost_policy == InlineCost::Size && removable_limit > 128)).then(|| {
        module
            .functions
            .iter()
            .map(|f| {
                f.num_blocks() >= 64
                    && f.layout_insts().any(|(_, i)| {
                        matches!(f.inst_data(i), InstData::Switch { cases, .. } if cases.len() >= 64)
                    })
            })
            .collect::<Vec<_>>()
    });
    // Freeze direct sites before rewriting any bodies. Include all definitions
    // in the graph: a cycle may pass through an ineligible body. The indices
    // stay stable even as inlining imports more declarations into the caller.
    let count_all = cost_policy == InlineCost::Size || merged;
    let native_full =
        cheap_reserve && !merged && !flatten && target != crate::VectorTarget::Portable;
    let mut removable: Vec<_> = module
        .functions
        .iter()
        .map(|f| {
            f.local && (count_all || native_full && super::cost::stack_cursor_helper(f, limits))
        })
        .collect();
    let mut calls = vec![0u8; module.functions.len()];
    let definitions = definition_indices(module);
    let mut graph = vec![Vec::new(); module.functions.len()];
    let mut original_sites = Vec::with_capacity(module.functions.len());
    for (edges, caller) in graph.iter_mut().zip(&module.functions) {
        let mut sites = Vec::new();
        for (inst, decl) in direct_calls(caller) {
            let definition = definitions.get(decl.name.as_str()).copied();
            if let Some(index) = definition {
                edges.push(index);
                // Size only distinguishes 0, 1, 2 and 3+ references.
                calls[index] = calls[index].saturating_add(1);
                if !count_all && removable[index] {
                    removable[index] =
                        calls[index] == 1 && super::cost::stack_cursor_call(caller, inst);
                }
            }
            sites.push(Call {
                inst,
                definition,
                phase: Phase::Ordinary,
                cold: false,
            });
        }
        original_sites.push(sites);
    }
    drop(definitions);
    let (mut recursive, callee_first) = recursive_members(&graph);
    let mut cyclic = expandable_cycles(module, &mut graph).unwrap_or_else(|| recursive.clone());
    for (i, f) in module.functions.iter().enumerate() {
        recursive[i] |= f.program_cycle != keel_ir::ProgramCycle::None;
        cyclic[i] |= f.program_cycle == keel_ir::ProgramCycle::Expandable;
    }
    drop(graph);
    // A private helper on a recursive edge can pass an aggregate through
    // several frames. Contract its only call so the caller can use the
    // results directly or forward its return slot. Share the address
    // escape check with the other single-use candidates.
    for (i, candidate) in removable.iter_mut().enumerate() {
        if native_full && cyclic[i] {
            let f = &module.functions[i];
            *candidate = f.local
                && f.attrs.inlinehint
                && f.sig.cc == keel_ir::CallConv::Fast
                && (f.sig.returns.len() > 1
                    || f.sig
                        .params
                        .iter()
                        .any(|p| matches!(p.purpose, keel_ir::Purpose::Sret(_))));
        }
        *candidate &= calls[i] == 1;
    }
    if removable.contains(&true) {
        let roots = crate::assembly_symbols::roots(module);
        for (candidate, f) in removable.iter_mut().zip(&module.functions) {
            if *candidate {
                *candidate = !roots.contains(f.name.as_str());
            }
        }
    }
    // Use the entire structural candidate set for edge checks, including
    // candidates outside an SCC or without legal binding. Binding changes must
    // not turn a formerly opaque small wrapper into a second expansion level.
    let wrapper_bodies: Vec<_> = module
        .functions
        .iter()
        .map(|f| admit_noninterposable && small_scc_wrapper(f))
        .collect();
    let wrappers: Vec<_> = module
        .functions
        .iter()
        .enumerate()
        .map(|(i, f)| {
            cyclic[i]
                && wrapper_bodies[i]
                && eligibility_reason(f, true).is_none()
                && !original_sites[i].iter().any(|call| {
                    matches!(f.inst_data(call.inst), InstData::Call { .. })
                        && call.definition.is_some_and(|target| wrapper_bodies[target])
                })
        })
        .collect();
    // Freeze both templates and their rejection decisions at pass entry.
    // Keep the existing diagnostic precedence (noinline, recursion, legality,
    // profitability); the event stream uses these decisions, not a later probe.
    let mut templates = vec![Template::Rejected("no_definition"); module.functions.len()];
    let mut expanded_removable = vec![false; module.functions.len()];
    let mut specialized = super::specialize::Cache::new(merged);
    for (index, f) in module.functions.iter().enumerate() {
        if cost_policy == InlineCost::LateRecordCopy && !super::cost::late_record_copy(f) {
            continue;
        }
        let legality = eligibility_reason(f, admit_noninterposable);
        // A local body with one direct reference can disappear after inlining.
        // Even in an SCC, contracting this edge leaves the other calls out of
        // line. Self-calls and the normal stack and growth limits still apply.
        let single_use_cycle = native_full && cyclic[index] && removable[index];
        let merged_single_use = merged && removable[index] && merged_callee_fits(f, true);
        if merged_single_use {
            expanded_removable[index] = true;
        }
        let profitability =
            if legality.is_none() && !flatten && cost_policy != InlineCost::LateRecordCopy {
                profitability_reason(f, admit_noninterposable, admit_aarch64_helpers, limits)
                    .filter(|&reason| {
                        if merged {
                            return !(merged_single_use
                                || matches!(
                                    reason,
                                    "profitability_blocks" | "profitability_instructions"
                                ) && merged_callee_fits(f, false));
                        }
                        if native_full
                            && !cyclic[index]
                            && reason == "profitability_blocks"
                            && removable[index]
                        {
                            return false;
                        }
                        // A private body with one unaliased call site can
                        // disappear after expansion. Give it a larger native
                        // instruction allowance while retaining the stack cap.
                        let expand = cost_policy == InlineCost::Size
                            && removable_limit > 128
                            && matches!(
                                reason,
                                "profitability_blocks" | "profitability_instructions"
                            )
                            && removable[index]
                            && code_insts(f).take(removable_limit + 1).count() <= removable_limit
                            && f.stack_slots()
                                .map(|(_, slot)| u64::from(slot.size))
                                .sum::<u64>()
                                <= MAX_STACK;
                        if expand {
                            expanded_removable[index] = true;
                        }
                        !expand
                    })
            } else {
                None
            };
        let recursion = !f.attrs.noinline && cyclic[index];
        let reason = if f.attrs.noinline {
            Some("noinline")
        } else if recursion && !wrappers[index] && !merged_single_use && !single_use_cycle {
            Some("recursive_callee")
        } else {
            legality.or(profitability)
        };
        templates[index] = match reason {
            None => Template::Body,
            Some("profitability_blocks" | "profitability_instructions")
                if admit_aarch64_helpers
                    && !merged
                    && calls[index] <= 4
                    && super::cost::float_buffer_writer(f) =>
            {
                Template::StackWriter
            }
            Some("profitability_blocks" | "profitability_instructions")
                if (cheap_reserve || merged) && super::specialize::eligible(f) =>
            {
                Template::Specialize
            }
            Some(reason) => Template::Rejected(reason),
        };
    }
    // A template is copied only just before its first change as a caller;
    // until then the module's own definition is the pass-entry body.
    let mut frozen: Vec<Option<Box<Function>>> = Vec::new();
    frozen.resize_with(module.functions.len(), || None);
    // Templates retain their pass-entry bodies even when used as callers.
    // Only their immutable cost is cached; caller ledgers stay live below.
    let mut template_costs: Vec<Option<(usize, u64)>> = vec![None; module.functions.len()];
    // Invoke sites are ordinary sites, so they only see frozen templates.
    let mut invoke_sites: Vec<Option<InvokeSite>> = vec![None; module.functions.len()];
    // A callee with a personality is never specialized, so it is a template.
    let mut exception_uses: Vec<Option<ExceptionUse>> = Vec::new();
    exception_uses.resize_with(module.functions.len(), || None);
    let mut report = InlineReport::default();
    if admit_noninterposable {
        // A body needs a priority cost only if some caller requests it.
        let mut tiny = vec![None; module.functions.len()];
        for (caller, calls) in module.functions.iter().zip(&mut original_sites) {
            for call in calls {
                let InstData::Call { func, .. } = caller.inst_data(call.inst) else {
                    continue;
                };
                let decl = caller.callee(*func);
                let mut required = decl.attrs.alwaysinline;
                if let Some(i) = call.definition.filter(|&i| templates[i].available()) {
                    let callee = &module.functions[i];
                    required |= callee.attrs.alwaysinline;
                    let hinted =
                        cheap_reserve && (decl.attrs.inlinehint || callee.attrs.inlinehint);
                    if (required || hinted)
                        && *tiny[i].get_or_insert_with(|| tiny_priority_leaf(callee))
                    {
                        call.phase = Phase::Priority;
                        continue;
                    }
                }
                if required {
                    call.phase = Phase::Required;
                }
            }
        }
    }
    // A site is cold by its place in the pass-entry body. Bodies copied in
    // later move the site to another block and leave its paths as they were.
    for (index, (caller, calls)) in module.functions.iter().zip(&mut original_sites).enumerate() {
        if caller.attrs.flatten || !callers.is_none_or(|enabled| enabled[index]) {
            continue;
        }
        let mut blocks = None;
        for call in calls {
            if call.definition.is_some_and(|i| templates[i].available())
                && call.phase != Phase::Required
            {
                call.cold = blocks
                    .get_or_insert_with(|| ColdBlocks::new(caller))
                    .contains(caller, caller.inst_block(call.inst));
            }
        }
    }
    let has_wrappers = wrappers.contains(&true);
    let large_scc_callers: Vec<_> = module
        .functions
        .iter()
        .map(|caller| has_wrappers && code_size(caller) > MAX_SCC_CALLER_INSTRUCTIONS)
        .collect();
    let mut ledgers = vec![CallerLedger::default(); module.functions.len()];
    // Keep the large-caller exception within its own per-round growth budget.
    let mut wrapper_growth = vec![(0usize, 0u64); module.functions.len()];
    // Priority sites, then the remaining alwaysinline sites, then ordinary
    // ones. Only sites denied solely by module growth enter the separate retry
    // queue; cloned calls never enter it.
    let scheduled = |index: usize| callers.is_none_or(|enabled| enabled[index]);
    let by_phase = |phase| {
        original_sites
            .iter()
            .enumerate()
            .filter(|(i, calls)| scheduled(*i) && !calls.is_empty())
            .map(move |(i, calls)| {
                (
                    i,
                    calls
                        .iter()
                        .copied()
                        .filter(move |site| site.phase == phase),
                )
            })
    };
    let mut schedule = Vec::new();
    if admit_noninterposable {
        append_calls(&mut schedule, by_phase(Phase::Priority), cheap_reserve);
        for &index in &callee_first {
            if scheduled(index) {
                schedule.extend(
                    original_sites[index]
                        .iter()
                        .copied()
                        .filter(|site| site.phase == Phase::Required)
                        .map(|call| (index, call)),
                );
            }
        }
    }
    let ordinary_start = schedule.len();
    append_calls(&mut schedule, by_phase(Phase::Ordinary), cheap_reserve);
    drop(original_sites);
    let ordinary_end = schedule.len();
    let mut deferred = vec![Vec::new(); module.functions.len()];
    let mut guarded: Vec<(usize, Inst, usize)> = Vec::new();
    let mut module_ledger = if cheap_reserve {
        ModuleLedger {
            growth: shared.used,
            limit: if merged {
                // Leave the later guard-only pass its full allowance.
                shared.limit.saturating_sub(super::guard::MAX_MODULE_GROWTH)
            } else {
                shared.limit
            },
            reserve_growth: shared.reserve_used,
            reserve_sites: shared.reserve_sites,
            limits,
        }
    } else {
        ModuleLedger {
            growth: 0,
            limit: if merged {
                shared.merged_round_limit
            } else {
                MAX_MODULE_GROWTH
            },
            reserve_growth: 0,
            reserve_sites: 0,
            limits,
        }
    };
    let mut cursor = 0;
    // Before the ordinary sites, templates are the live bodies: a priority
    // callee has no calls, and a required callee precedes its callers. Then
    // the callers changed so far get fresh legality and costs, and templates
    // freeze.
    let mut live_templates = true;
    loop {
        if live_templates && cursor == ordinary_start {
            live_templates = false;
            let mut changed = vec![false; module.functions.len()];
            for &index in &report.callers {
                if std::mem::replace(&mut changed[index], true) {
                    continue;
                }
                let f = &module.functions[index];
                template_costs[index] = None;
                if templates[index].available()
                    && let Some(reason) = eligibility_reason(f, admit_noninterposable)
                {
                    templates[index] = Template::Rejected(reason);
                }
            }
        }
        if (cheap_reserve || balanced_reserve) && cursor == ordinary_end {
            // A proven empty edge can save a call without growing a recursive frame.
            let mut summaries = FxHashMap::default();
            let mut caller_growth = FxHashMap::default();
            for (index, call, callee_index) in guarded.drain(..) {
                let callee = template(&frozen, &module.functions, callee_index);
                let Some(guard) = summaries
                    .entry(callee_index)
                    .or_insert_with(|| guard::summarize(callee))
                else {
                    continue;
                };
                let added = guard.growth();
                let used = caller_growth.entry(index).or_insert(0);
                if *used + added > guard::MAX_CALLER_GROWTH
                    || module_ledger.reserve_growth + added > CHEAP_MODULE_GROWTH
                    || module_ledger.reserve_sites >= CHEAP_MODULE_SITES
                {
                    continue;
                }
                let caller = &module.functions[index];
                let Some(arguments) = guard::reserve_arguments(caller, guard, call) else {
                    continue;
                };
                if let Some(sites) = sites.as_deref_mut() {
                    sites.push(InlineSite::new(
                        caller,
                        &callee.name,
                        call,
                        false,
                        "guard_prefix_inlined",
                    ));
                }
                if templates[index].available() && frozen[index].is_none() {
                    frozen[index] = Some(Box::new(caller.clone()));
                }
                guard.apply(&mut module.functions[index], call, &arguments);
                *used += added;
                module_ledger.reserve_growth += added;
                module_ledger.reserve_sites += 1;
                report.changed = true;
                report.callers.push(index);
            }
            // One site per caller per sweep, so a high-fanout early caller
            // cannot spend the entire reserve ahead of late callers.
            let callers = deferred
                .iter_mut()
                .enumerate()
                .filter(|(_, sites)| !sites.is_empty())
                .map(|(i, sites)| (i, std::mem::take(sites).into_iter()));
            append_calls(&mut schedule, callers, true);
            if balanced_reserve {
                // Give the reserve to the smallest bodies first. Ties keep
                // the caller rotation, so a single caller cannot take all of it.
                schedule[ordinary_end..].sort_by_cached_key(|(_, site)| {
                    let callee = site
                        .definition
                        .expect("queued reserve site has a definition");
                    template_costs[callee]
                        .expect("queued reserve site has a template cost")
                        .0
                });
            }
        }
        if cursor == schedule.len() {
            break;
        }
        let retry = cursor >= ordinary_end;
        let (index, scheduled_call) = schedule[cursor];
        let Call {
            inst: call,
            definition,
            cold,
            ..
        } = scheduled_call;
        let body_index = definition.filter(|&i| templates[i].available());
        cursor += 1;
        let caller = &module.functions[index];
        let large_scc_caller = large_scc_callers[index];
        let large_dispatch_caller = large_dispatch.as_ref().is_some_and(|flags| flags[index]);
        let reference = match caller.inst_data(call) {
            InstData::Call { func, .. }
            | InstData::Invoke { func, .. }
            | InstData::ReturnCall { func, .. } => *func,
            _ => unreachable!(),
        };
        let decl = caller.callee(reference);
        let requested = decl.attrs.alwaysinline
            || body_index
                .is_some_and(|t| template(&frozen, &module.functions, t).attrs.alwaysinline);
        // A cold site keeps a call to a body of this size, so it tries no
        // literal template.
        let specialization = body_index.and_then(|t| {
            (templates[t] == Template::Specialize
                && !cold
                && !caller.attrs.optnone
                && !decl.attrs.noinline
                && !decl.attrs.optnone
                && keel_ir::FunctionPolicy::resolve(&caller.attrs)
                    .is_ok_and(|p| p.permits_inlining()))
            .then(|| specialized.get(t, template(&frozen, &module.functions, t), caller, call))
            .flatten()
        });
        let balanced_retry = balanced_reserve && retry;
        let bounded_wrapper = cheap_reserve
            && large_scc_caller
            && definition.is_some_and(|t| wrappers[t])
            && body_index.is_some_and(|t| {
                let callee = template(&frozen, &module.functions, t);
                let (cost, stack) = inline_cost(callee);
                cheap_helper(callee, cost, stack)
                    && stack <= LARGE_WRAPPER_SITE_STACK
                    && wrapper_growth[index].0 + cost <= LARGE_WRAPPER_GROWTH
                    && wrapper_growth[index].1 + stack <= LARGE_WRAPPER_STACK
            });
        // A copy at a plain call lets an exception pass through the caller's
        // frame as it passed through the callee's. An invoke site constrains
        // the body (`InvokeSite`), and a body with landing pads of
        // its own constrains the caller (`exception_site_reason`).
        let invoked = matches!(caller.inst_data(call), InstData::Invoke { .. });
        let reason = if caller.sig.returns_twice {
            Some(("unsupported caller", "returns_twice_caller"))
        } else if !matches!(
            caller.inst_data(call),
            InstData::Call { .. } | InstData::Invoke { .. }
        ) {
            Some((
                "unsupported call instruction",
                "unsupported_call_instruction",
            ))
        } else if caller.attrs.optnone
            || keel_ir::FunctionPolicy::resolve(&caller.attrs).is_ok_and(|p| {
                p.disabled()
                    || p.inline == Some(false)
                    || (!p.permits_inlining()
                        && !caller.attrs.flatten
                        && cost_policy != InlineCost::Size)
            })
        {
            Some(("caller optimization policy", "caller_optimization_policy"))
        } else if decl.attrs.noinline || decl.attrs.optnone {
            Some(("noinline policy", "noinline"))
        } else if cyclic[index] && wrapper_bodies[index] {
            Some(("frozen recursive wrapper body", "recursive_wrapper_body"))
        } else if large_scc_caller && definition.is_some_and(|t| wrappers[t]) && !bounded_wrapper {
            Some((
                "recursive wrapper caller size",
                "recursive_wrapper_caller_size",
            ))
        } else if let Some(t) = body_index {
            let callee = specialization.map_or_else(
                || template(&frozen, &module.functions, t),
                |s| specialized.bodies[s].function.as_ref(),
            );
            if !requested && large_dispatch_caller && expanded_removable[t] {
                Some((
                    "large dispatch caller",
                    if merged {
                        "merged_dispatch_growth"
                    } else {
                        "size_dispatch_growth"
                    },
                ))
            } else if caller.attrs.fast_math != callee.attrs.fast_math {
                Some(("floating math mode mismatch", "math_mode_mismatch"))
            } else if caller.attrs.x86_no_sse != callee.attrs.x86_no_sse
                || caller.attrs.x86_no_x87 != callee.attrs.x86_no_x87
            {
                Some(("x86 FP/SIMD ABI mismatch", "x86_fp_abi_mismatch"))
            } else if decl.sig != callee.sig {
                Some(("ABI signature mismatch", "abi_signature_mismatch"))
            } else if !caller
                .attrs
                .target_features
                .permits_inlining(&callee.attrs.target_features)
            {
                Some(("target feature mismatch", "target_feature_mismatch"))
            } else if callee.name == caller.name {
                Some(("recursive callee", "recursive_callee"))
            } else if let Some(detail) = invoked
                .then(|| *invoke_sites[t].get_or_insert_with(|| InvokeSite::of(callee)))
                .and_then(|sites| sites.reason(caller, call))
            {
                Some(("unsupported callee at an invoke", detail))
            } else if let Some(detail) = callee.personality.as_ref().and_then(|_| {
                let uses = exception_uses[t].get_or_insert_with(|| ExceptionUse::of(callee));
                exception_site_reason(caller, callee, uses)
            }) {
                Some(("exception handling mismatch", detail))
            } else if templates[t] == Template::StackWriter
                && !super::cost::writes_small_slot(caller, call)
            {
                Some(("profitability threshold", "non_stack_buffer"))
            } else if merged
                && !requested
                && (large_dispatch_caller || caller.num_blocks() >= MERGED_LARGE_CALLER_BLOCKS)
                && specialization
                    .map_or_else(
                        || *template_costs[t].get_or_insert_with(|| inline_cost(callee)),
                        |s| specialized.bodies[s].cost,
                    )
                    .0
                    > MERGED_LARGE_CALLER_SITE_GROWTH
            {
                Some(("large caller", "merged_dispatch_growth"))
            } else if !requested && callee.attrs.cold && !caller.attrs.cold && !caller.attrs.flatten
            {
                Some(("cold callee", "cold_callee"))
            } else if cost_policy == InlineCost::Size && !requested && !caller.attrs.flatten && {
                let constant = match caller.inst_data(call) {
                    InstData::Call { args, .. } | InstData::Invoke { args, .. } => {
                        args.iter().any(|&argument| {
                            match caller.value_def(caller.resolve(argument)) {
                                keel_ir::ValueDef::Result(instruction, _) => matches!(
                                    caller.inst_data(instruction),
                                    InstData::Iconst { .. } | InstData::Fconst { .. }
                                ),
                                _ => false,
                            }
                        })
                    }
                    _ => false,
                };
                let removable = removable[t];
                let limit = if removable && !large_dispatch_caller {
                    removable_limit
                } else {
                    128
                };
                let keep_stack_argument = target != crate::VectorTarget::Portable
                    && calls[t] >= 3
                    && super::cost::size_keeps_stack_argument_wrapper(callee);
                let promote_stack_arguments = target != crate::VectorTarget::Portable
                    && constant
                    && super::cost::size_promotes_stack_arguments(caller, call, callee);
                keep_stack_argument
                    || !(super::cost::size_site_fits(callee, target, removable, constant)
                        || promote_stack_arguments
                        || (target == crate::VectorTarget::X86Sse2
                            && caller.attrs.frame_pointer
                            && super::cost::framed_call_forwarder(callee)))
                    || code_insts(callee).take(limit + 1).count() > limit
            } {
                Some(("size profitability", "size_profitability"))
            } else if (!caller.attrs.flatten && flatten) || templates[t] == Template::Specialize {
                profitability_reason(callee, admit_noninterposable, admit_aarch64_helpers, limits)
                    .map(|r| ("profitability threshold", r))
            } else {
                None
            }
        } else {
            Some({
                let detail = match definition.map(|t| templates[t]) {
                    Some(Template::Rejected(reason)) => reason,
                    _ => "no_definition",
                };
                let legacy = match detail {
                    "noinline" => "noinline policy",
                    "recursive_callee" => "recursive callee",
                    "no_definition" => "no private definition",
                    r if r.starts_with("profitability_") => "profitability threshold",
                    _ => "unsupported callee or hard stack bound",
                };
                (legacy, detail)
            })
        };
        if let Some((reason, detail)) = reason {
            if balanced_reserve
                && !retry
                && !requested
                && detail == "recursive_wrapper_caller_size"
                && let Some(t) = body_index
            {
                let callee = template(&frozen, &module.functions, t);
                let (cost, stack) = *template_costs[t].get_or_insert_with(|| inline_cost(callee));
                if balanced_helper(callee, cost, stack) {
                    guarded.push((index, call, t));
                }
            }
            if !balanced_retry && let Some(sites) = sites.as_deref_mut() {
                sites.push(InlineSite::new(
                    caller,
                    &decl.name,
                    call,
                    requested || definition.is_some_and(|t| module.functions[t].attrs.alwaysinline),
                    detail,
                ));
            }
            if requested {
                report.skipped.push(InlineSkip {
                    caller: caller.name.clone(),
                    callee: decl.name.clone(),
                    site: call,
                    reason,
                });
            }
            continue;
        }
        let callee_index = body_index.expect("accepted site has a template");
        let callee = specialization.map_or_else(
            || template(&frozen, &module.functions, callee_index),
            |s| specialized.bodies[s].function.as_ref(),
        );
        // Bound net layout growth before cleanup. The entry jump replaces
        // the removed call; each cloned return becomes one jump. The
        // continuation only receives moved instructions and parameters.
        // Counting all callee instructions also covers unreachable blocks
        // that the dominator traversal may omit. Snapshot IR is additional.
        let (cost, stack_cost) = specialization.map_or_else(
            || *template_costs[callee_index].get_or_insert_with(|| inline_cost(callee)),
            |s| specialized.bodies[s].cost,
        );
        // The continuation of an invoke site adds a jump to the normal
        // destination. A copied call that becomes an invoke adds nothing.
        let cost = cost + usize::from(invoked);
        if caller.attrs.conserve_stack && !requested && stack_cost != 0 {
            let stack_bytes = |function: &Function| {
                function
                    .stack_slots()
                    .map(|(_, slot)| u64::from(slot.size))
                    .sum::<u64>()
            };
            let original_stack = stack_bytes(frozen[index].as_deref().unwrap_or(caller));
            // Adapt GCC's 100-byte floor and 400% growth limit to the IR
            // estimate. Spill space is only known after register allocation.
            let limit = 100.max(original_stack.max(stack_cost).saturating_mul(5));
            if stack_bytes(caller).saturating_add(stack_cost) > limit {
                continue;
            }
        }
        let (InstData::Call { args, .. } | InstData::Invoke { args, .. }) = caller.inst_data(call)
        else {
            unreachable!("only direct calls and invokes reach the budget check")
        };
        let site = SiteCost {
            insts: cost,
            stack: stack_cost,
            operands: args.len() + caller.inst_results(call).len(),
            recursive_caller_stack: (recursive[index] && !bounded_wrapper).then(|| {
                caller
                    .stack_slots()
                    .map(|(_, s)| u64::from(s.size))
                    .sum::<u64>()
            }),
            cheap_helper: cheap_reserve
                && !wrappers[callee_index]
                && cheap_helper(callee, cost, stack_cost),
            requested,
        };
        // A copy in a cold block grows the caller for a path that rarely
        // runs. A callee no larger than its call is still smaller inline, and
        // so is a body that Size removes once its only call is gone.
        if cold
            && !requested
            && site.counts_as_call()
            && !(cost_policy == InlineCost::Size && removable[callee_index])
        {
            if let Some(sites) = sites.as_deref_mut() {
                sites.push(InlineSite::new(
                    caller,
                    &callee.name,
                    call,
                    false,
                    "cold_call_site",
                ));
            }
            continue;
        }
        // Expanding a widely shared non-leaf inside a recursive component
        // duplicates its calls again in later rounds. Keep small helpers
        // and explicit inlining or hotness hints on the ordinary path.
        let verdict = if native_full
            && target == crate::VectorTarget::X86Sse2
            && cyclic[index]
            && !requested
            && !caller.attrs.hot
            && !callee.attrs.hot
            && !callee.attrs.inlinehint
            && calls[callee_index] >= 8
            && cost >= 24
            && site.counts_as_call()
            && direct_calls(callee).next().is_some()
        {
            Verdict::Reject("recursive_caller_shared_helper")
        } else if balanced_retry {
            if wrapper_growth[index].0 + cost > LARGE_WRAPPER_GROWTH
                || wrapper_growth[index].1 + stack_cost > LARGE_WRAPPER_STACK
                || ledgers[index].stack + stack_cost > HARD_STACK
                || (stack_cost != 0
                    && site.recursive_caller_stack.is_some_and(|stack| {
                        stack + stack_cost > super::cost::RECURSIVE_CALLER_STACK
                    }))
                || module_ledger.reserve_growth + cost > CHEAP_MODULE_GROWTH
                || module_ledger.reserve_sites >= CHEAP_MODULE_SITES
            {
                continue;
            }
            Verdict::Inline { reserve: true }
        } else {
            budget_verdict(&site, &ledgers[index], &module_ledger, retry)
        };
        let use_cheap = match verdict {
            Verdict::Inline { reserve } => reserve,
            Verdict::Defer => {
                deferred[index].push(scheduled_call);
                continue;
            }
            Verdict::Reject(detail) => {
                if balanced_reserve
                    && !requested
                    && matches!(
                        detail,
                        "module_instruction_growth_budget"
                            | "caller_call_count_budget"
                            | "caller_instruction_growth_budget"
                            | "recursive_caller_stack_budget"
                    )
                    && balanced_helper(callee, cost, stack_cost)
                {
                    match detail {
                        "module_instruction_growth_budget"
                        | "caller_call_count_budget"
                        | "caller_instruction_growth_budget" => {
                            deferred[index].push(scheduled_call)
                        }
                        "recursive_caller_stack_budget" if wrapper_bodies[callee_index] => {
                            guarded.push((index, call, callee_index));
                        }
                        _ => {}
                    }
                }
                if let Some(sites) = sites.as_deref_mut() {
                    sites.push(InlineSite::new(
                        caller,
                        &callee.name,
                        call,
                        requested
                            || definition.is_some_and(|t| module.functions[t].attrs.alwaysinline),
                        detail,
                    ));
                }
                if requested {
                    report.skipped.push(InlineSkip {
                        caller: caller.name.clone(),
                        callee: callee.name.clone(),
                        site: call,
                        reason: "hard growth safeguard",
                    });
                }
                continue;
            }
        };
        if let Some(sites) = sites.as_deref_mut() {
            sites.push(InlineSite::new(
                caller,
                &callee.name,
                call,
                requested,
                if use_cheap {
                    "cheap_reserve_inlined"
                } else {
                    "inlined"
                },
            ));
        }
        if bounded_wrapper || balanced_retry {
            wrapper_growth[index].0 += cost;
            wrapper_growth[index].1 += stack_cost;
        }
        let before = use_cheap.then(|| code_size(caller));
        if !live_templates && templates[index].available() && frozen[index].is_none() {
            frozen[index] = Some(Box::new(caller.clone()));
        }
        // A recursive call was rejected above, so the callee is another function.
        let (caller, callee) = if let Some(s) = specialization {
            (
                &mut module.functions[index],
                specialized.bodies[s].function.as_ref(),
            )
        } else {
            match frozen[callee_index].as_deref() {
                Some(callee) => (&mut module.functions[index], callee),
                None => two_functions(&mut module.functions, index, callee_index),
            }
        };
        inline_call(caller, call, callee);
        if let Some(before) = before {
            // Fail compilation before codegen on an accounting violation.
            // No recoverable post-mutation fallback or artifact is allowed.
            let actual_net_growth = code_size(caller)
                .checked_sub(before)
                .expect("reserve inlining unexpectedly shrank layout");
            assert!(
                actual_net_growth <= cost && cost <= CHEAP_SITE_GROWTH,
                "reserve emitted net growth exceeds conservative preflight"
            );
            if let Some(site) = sites.as_deref_mut().and_then(|s| s.last_mut()) {
                site.experimental_net_growth = Some(actual_net_growth);
            }
        }
        charge(&site, &mut ledgers[index], &mut module_ledger, use_cheap);
        report.changed = true;
        report.callers.push(index);
    }
    if cheap_reserve {
        let budget = shared;
        budget.used = module_ledger.growth;
        budget.reserve_used = module_ledger.reserve_growth;
        budget.reserve_sites = module_ledger.reserve_sites;
    }
    if frozen.iter().zip(&module.functions).any(|(before, after)| {
        before.as_ref().is_some_and(|before| {
            before.attrs.preserve_memory_faults != after.attrs.preserve_memory_faults
        })
    }) {
        module.sync_function_attrs();
    }
    report
}

fn balanced_helper(callee: &Function, cost: usize, stack: u64) -> bool {
    callee.is_program_private()
        && callee.attrs.inlinehint
        && stack <= LARGE_WRAPPER_SITE_STACK
        && cheap_helper(callee, cost, stack)
}

/// The pass-entry body of template `index`.
fn template<'a>(
    frozen: &'a [Option<Box<Function>>],
    functions: &'a [Function],
    index: usize,
) -> &'a Function {
    frozen[index].as_deref().unwrap_or(&functions[index])
}
