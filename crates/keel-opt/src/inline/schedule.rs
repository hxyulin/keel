//! Freezes templates and call sites, orders the sites and applies budgets.
use super::clone::{inline_call, two_functions};
use super::cost::{
    CHEAP_MODULE_GROWTH, CHEAP_MODULE_SITES, CHEAP_SITE_GROWTH, CallerLedger, HARD_STACK,
    LARGE_WRAPPER_GROWTH, LARGE_WRAPPER_SITE_STACK, LARGE_WRAPPER_STACK, MAX_MODULE_GROWTH,
    MAX_SCC_CALLER_INSTRUCTIONS, MAX_STACK, MERGED_LARGE_CALLER_BLOCKS,
    MERGED_LARGE_CALLER_SITE_GROWTH, ModuleLedger, SiteCost, Verdict, budget_verdict, charge,
    cheap_helper, code_insts, code_size, inline_cost, merged_callee_fits, profitability_reason,
    small_scc_wrapper, tiny_priority_leaf,
};
use super::eligibility::eligibility_reason;
use super::guard;
use super::{
    InlineBudget, InlineCost, InlinePolicy, InlineReport, InlineSkip, call_graph,
    expandable_cycles, recursive_members,
};
use crate::InlineSite;
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{Function, Inst, InstData, Module};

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
    callers: Option<&FxHashSet<String>>,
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
    callers: Option<&FxHashSet<String>>,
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
    // Freeze original sites and caller-size decisions before either phase.
    // The ledgers span both phases: priority changes order, never capacity.
    // Full counts references only for large cursor helpers. Most modules
    // need neither an extra traversal of call sites nor a symbol-root scan.
    let check_cursors =
        cheap_reserve && !merged && !flatten && target != crate::VectorTarget::Portable;
    let mut calls = FxHashMap::<String, usize>::default();
    let original_sites: Vec<Vec<_>> = module
        .functions
        .iter()
        .map(|caller| {
            if check_cursors && super::cost::stack_cursor_helper(caller, limits) {
                calls.insert(caller.name.clone(), 0);
            }
            caller
                .layout_insts()
                .filter_map(|(_, i)| {
                    matches!(
                        caller.inst_data(i),
                        InstData::Call { .. }
                            | InstData::Invoke { .. }
                            | InstData::ReturnCall { .. }
                    )
                    .then_some(i)
                })
                .collect()
        })
        .collect();
    let count_all = cost_policy == InlineCost::Size || merged;
    if count_all || !calls.is_empty() {
        for (caller, sites) in module.functions.iter().zip(&original_sites) {
            for &i in sites {
                let reference = match caller.inst_data(i) {
                    InstData::Call { func, .. }
                    | InstData::Invoke { func, .. }
                    | InstData::ReturnCall { func, .. } => *func,
                    _ => unreachable!(),
                };
                let name = &caller.callee(reference).name;
                if count_all {
                    *calls.entry(name.clone()).or_default() += 1;
                } else if let Some(count) = calls.get_mut(name) {
                    if *count == 0 && super::cost::stack_cursor_call(caller, i) {
                        *count = 1;
                    } else {
                        calls.remove(name);
                    }
                }
            }
        }
    }
    let roots = if count_all || calls.values().any(|&count| count == 1) {
        crate::assembly_symbols::roots(module)
    } else {
        FxHashSet::default()
    };
    let removable =
        |f: &Function| f.local && calls.get(&f.name) == Some(&1) && !roots.contains(&f.name);
    let mut graph = call_graph(module, &original_sites);
    let (recursive, callee_first) = recursive_members(&graph);
    let expandable = expandable_cycles(module, &mut graph);
    let cyclic = expandable.as_deref().unwrap_or(&recursive);
    drop(graph);
    // Use the entire structural candidate set for edge checks, including
    // candidates outside an SCC or without legal binding. Binding changes must
    // not turn a formerly opaque small wrapper into a second expansion level.
    let wrapper_bodies: FxHashSet<_> = module
        .functions
        .iter()
        .filter(|f| admit_noninterposable && small_scc_wrapper(f))
        .map(|f| f.name.clone())
        .collect();
    let recursive_bodies: FxHashSet<_> = module
        .functions
        .iter()
        .enumerate()
        .filter(|(i, f)| cyclic[*i] && wrapper_bodies.contains(&f.name))
        .map(|(_, f)| f.name.clone())
        .collect();
    let wrappers: FxHashSet<_> = module
        .functions
        .iter()
        .enumerate()
        .filter(|(i, f)| {
            cyclic[*i]
                && wrapper_bodies.contains(&f.name)
                && eligibility_reason(f, true).is_none()
                && !f.layout_insts().any(|(_, inst)| match f.inst_data(inst) {
                    InstData::Call { func, .. } => wrapper_bodies.contains(&f.callee(*func).name),
                    _ => false,
                })
        })
        .map(|(_, f)| f.name.clone())
        .collect();
    let explicit_definitions = sites.as_ref().map(|_| {
        module
            .functions
            .iter()
            .filter(|f| f.attrs.alwaysinline)
            .map(|f| f.name.clone())
            .collect::<FxHashSet<_>>()
    });
    // Freeze both templates and their rejection decisions at pass entry.
    // Keep the existing diagnostic precedence (noinline, recursion, legality,
    // profitability); the event stream uses these decisions, not a later probe.
    let mut templates = FxHashMap::default();
    let mut rejected = FxHashMap::default();
    let mut specialization_only = FxHashSet::default();
    let mut expanded_removable = FxHashSet::default();
    let mut specialized = super::specialize::Cache::new(merged);
    for (index, f) in module.functions.iter().enumerate() {
        if cost_policy == InlineCost::LateRecordCopy && !super::cost::late_record_copy(f) {
            continue;
        }
        let legality = eligibility_reason(f, admit_noninterposable);
        // A local body with one direct reference can disappear after inlining.
        // Even in an SCC, contracting this edge leaves the other calls out of
        // line. Self-calls and the normal stack and growth limits still apply.
        let merged_single_use = merged && removable(f) && merged_callee_fits(f, true);
        if merged_single_use {
            expanded_removable.insert(index);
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
                        if check_cursors && reason == "profitability_blocks" && removable(f) {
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
                            && removable(f)
                            && code_insts(f).take(removable_limit + 1).count() <= removable_limit
                            && f.stack_slots()
                                .map(|(_, slot)| u64::from(slot.size))
                                .sum::<u64>()
                                <= MAX_STACK;
                        if expand {
                            expanded_removable.insert(index);
                        }
                        !expand
                    })
            } else {
                None
            };
        let recursion = !f.attrs.noinline && cyclic[index];
        let reason = if f.attrs.noinline {
            Some("noinline")
        } else if recursion && !wrappers.contains(&f.name) && !merged_single_use {
            Some("recursive_callee")
        } else {
            legality.or(profitability)
        };
        if let Some(reason) = reason {
            if (cheap_reserve || merged)
                && matches!(
                    reason,
                    "profitability_blocks" | "profitability_instructions"
                )
                && super::specialize::eligible(f)
            {
                templates.insert(f.name.clone(), index);
                specialization_only.insert(index);
            }
            rejected.insert(f.name.clone(), reason);
        } else {
            templates.insert(f.name.clone(), index);
        }
    }
    // A template is copied only just before its first change as a caller;
    // until then the module's own definition is the pass-entry body.
    let mut frozen: Vec<Option<Box<Function>>> = Vec::new();
    frozen.resize_with(module.functions.len(), || None);
    // Templates retain their pass-entry bodies even when used as callers.
    // Only their immutable cost is cached; caller ledgers stay live below.
    let mut template_costs: Vec<Option<(usize, u64)>> = vec![None; module.functions.len()];
    let mut report = InlineReport::default();
    let tiny_templates: FxHashSet<_> = templates
        .values()
        .map(|&index| &module.functions[index])
        .filter(|f| admit_noninterposable && tiny_priority_leaf(f))
        .map(|f| f.name.as_str())
        .collect();
    let priority_sites: Vec<FxHashSet<_>> = module
        .functions
        .iter()
        .zip(&original_sites)
        .map(|(caller, calls)| {
            // Only a tiny template can be a priority site.
            if tiny_templates.is_empty() {
                return FxHashSet::default();
            }
            calls
                .iter()
                .copied()
                .filter(|&call| {
                    let InstData::Call { func, .. } = caller.inst_data(call) else {
                        return false;
                    };
                    let decl = caller.callee(*func);
                    admit_noninterposable
                        && templates.get(&decl.name).is_some_and(|&index| {
                            let f = &module.functions[index];
                            (decl.attrs.alwaysinline
                                || f.attrs.alwaysinline
                                || (cheap_reserve && (decl.attrs.inlinehint || f.attrs.inlinehint)))
                                && tiny_templates.contains(f.name.as_str())
                        })
                })
                .collect()
        })
        .collect();
    // The remaining alwaysinline sites, which run after the priority sites
    // with callees before callers.
    let required_sites: Vec<FxHashSet<_>> = module
        .functions
        .iter()
        .zip(&original_sites)
        .zip(&priority_sites)
        .map(|((caller, calls), priority)| {
            if !admit_noninterposable {
                return FxHashSet::default();
            }
            calls
                .iter()
                .copied()
                .filter(|call| {
                    let InstData::Call { func, .. } = caller.inst_data(*call) else {
                        return false;
                    };
                    let decl = caller.callee(*func);
                    !priority.contains(call)
                        && (decl.attrs.alwaysinline
                            || templates
                                .get(&decl.name)
                                .is_some_and(|&index| module.functions[index].attrs.alwaysinline))
                })
                .collect()
        })
        .collect();
    let large_scc_callers: Vec<_> = module
        .functions
        .iter()
        .map(|caller| !wrappers.is_empty() && code_size(caller) > MAX_SCC_CALLER_INSTRUCTIONS)
        .collect();
    let mut ledgers = vec![CallerLedger::default(); module.functions.len()];
    // Keep the large-caller exception within its own per-round growth budget.
    let mut wrapper_growth = vec![(0usize, 0u64); module.functions.len()];
    // Priority sites, then the remaining alwaysinline sites, then ordinary
    // ones. Only sites denied solely by module growth enter the separate retry
    // queue; cloned calls never enter it.
    let scheduled =
        |index: usize| callers.is_none_or(|names| names.contains(&module.functions[index].name));
    let mut schedule = Vec::new();
    let mut ordinary_start = 0;
    for phase in 0..if admit_noninterposable { 2 } else { 1 } {
        if phase == 1 {
            for &index in &callee_first {
                if scheduled(index) {
                    schedule.extend(
                        original_sites[index]
                            .iter()
                            .filter(|call| required_sites[index].contains(call))
                            .map(|&call| (index, call, false)),
                    );
                }
            }
            ordinary_start = schedule.len();
        }
        let mut queues: std::collections::VecDeque<_> = original_sites
            .iter()
            .enumerate()
            .filter(|(index, _)| scheduled(*index))
            .map(|(index, calls)| {
                (
                    index,
                    calls
                        .iter()
                        .copied()
                        .filter(|call| {
                            !admit_noninterposable
                                || (priority_sites[index].contains(call) == (phase == 0)
                                    && !required_sites[index].contains(call))
                        })
                        .collect::<std::collections::VecDeque<_>>(),
                )
            })
            .filter(|(_, calls)| !calls.is_empty())
            .collect();
        while let Some((index, mut calls)) = queues.pop_front() {
            if cheap_reserve {
                schedule.push((
                    index,
                    calls.pop_front().expect("nonempty caller queue"),
                    false,
                ));
            } else {
                schedule.extend(calls.drain(..).map(|call| (index, call, false)));
            }
            if !calls.is_empty() {
                queues.push_back((index, calls));
            }
        }
    }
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
                if templates.get(&f.name) == Some(&index)
                    && let Some(reason) = eligibility_reason(f, admit_noninterposable)
                {
                    templates.remove(&f.name);
                    rejected.insert(f.name.clone(), reason);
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
                if templates.contains_key(&caller.name) && frozen[index].is_none() {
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
            let mut callers: std::collections::VecDeque<_> = deferred
                .iter_mut()
                .enumerate()
                .filter(|(_, calls)| !calls.is_empty())
                .map(|(index, calls)| (index, std::mem::take(calls).into_iter()))
                .collect();
            while let Some((index, mut calls)) = callers.pop_front() {
                schedule.push((index, calls.next().unwrap(), true));
                if calls.len() != 0 {
                    callers.push_back((index, calls));
                }
            }
            if balanced_reserve {
                // Give the reserve to the smallest bodies first. Ties keep
                // the caller rotation, so a single caller cannot take all of it.
                schedule[ordinary_end..].sort_by_cached_key(|&(index, call, _)| {
                    let caller = &module.functions[index];
                    let InstData::Call { func, .. } = caller.inst_data(call) else {
                        unreachable!("only direct calls enter the reserve")
                    };
                    let callee = templates[&caller.callee(*func).name];
                    template_costs[callee]
                        .expect("queued reserve site has a template cost")
                        .0
                });
            }
        }
        if cursor == schedule.len() {
            break;
        }
        let (index, call, retry) = schedule[cursor];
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
            || templates
                .get(&decl.name)
                .is_some_and(|&t| template(&frozen, &module.functions, t).attrs.alwaysinline);
        let specialization = templates.get(&decl.name).copied().and_then(|t| {
            (specialization_only.contains(&t)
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
            && wrappers.contains(&decl.name)
            && templates.get(&decl.name).is_some_and(|&t| {
                let callee = template(&frozen, &module.functions, t);
                let (cost, stack) = inline_cost(callee);
                cheap_helper(callee, cost, stack)
                    && stack <= LARGE_WRAPPER_SITE_STACK
                    && wrapper_growth[index].0 + cost <= LARGE_WRAPPER_GROWTH
                    && wrapper_growth[index].1 + stack <= LARGE_WRAPPER_STACK
            });
        let reason = if caller.sig.returns_twice || caller.personality.is_some() {
            Some((
                "unsupported caller",
                if caller.sig.returns_twice {
                    "returns_twice_caller"
                } else {
                    "caller_personality"
                },
            ))
        } else if !matches!(caller.inst_data(call), InstData::Call { .. }) {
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
        } else if recursive_bodies.contains(&caller.name) {
            Some(("frozen recursive wrapper body", "recursive_wrapper_body"))
        } else if large_scc_caller && wrappers.contains(&decl.name) && !bounded_wrapper {
            Some((
                "recursive wrapper caller size",
                "recursive_wrapper_caller_size",
            ))
        } else if let Some(&t) = templates.get(&decl.name) {
            let callee = specialization.map_or_else(
                || template(&frozen, &module.functions, t),
                |s| specialized.bodies[s].function.as_ref(),
            );
            if !requested && large_dispatch_caller && expanded_removable.contains(&t) {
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
                    InstData::Call { args, .. } => args.iter().any(|&argument| {
                        match caller.value_def(caller.resolve(argument)) {
                            keel_ir::ValueDef::Result(instruction, _) => matches!(
                                caller.inst_data(instruction),
                                InstData::Iconst { .. } | InstData::Fconst { .. }
                            ),
                            _ => false,
                        }
                    }),
                    _ => false,
                };
                let removable = removable(callee);
                let limit = if removable && !large_dispatch_caller {
                    removable_limit
                } else {
                    128
                };
                let keep_stack_argument = target != crate::VectorTarget::Portable
                    && calls.get(&callee.name).is_some_and(|&count| count >= 3)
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
            } else if (!caller.attrs.flatten && flatten) || specialization_only.contains(&t) {
                profitability_reason(callee, admit_noninterposable, admit_aarch64_helpers, limits)
                    .map(|r| ("profitability threshold", r))
            } else {
                None
            }
        } else {
            Some({
                let detail = rejected.get(&decl.name).copied().unwrap_or("no_definition");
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
                && let Some(&t) = templates.get(&decl.name)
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
                    requested
                        || explicit_definitions
                            .as_ref()
                            .is_some_and(|names| names.contains(&decl.name)),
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
        let callee_index = templates[&decl.name];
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
        let InstData::Call { args, .. } = caller.inst_data(call) else {
            unreachable!("only direct calls reach the budget check")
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
                && !wrappers.contains(&callee.name)
                && cheap_helper(callee, cost, stack_cost),
            requested,
        };
        let verdict = if balanced_retry {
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
                deferred[index].push(call);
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
                        | "caller_instruction_growth_budget" => deferred[index].push(call),
                        "recursive_caller_stack_budget"
                            if wrapper_bodies.contains(&callee.name) =>
                        {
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
                            || explicit_definitions
                                .as_ref()
                                .is_some_and(|names| names.contains(&decl.name)),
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
        if !live_templates && templates.get(&caller.name) == Some(&index) && frozen[index].is_none()
        {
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
    callee.local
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
