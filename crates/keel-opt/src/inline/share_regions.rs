//! Share large bodies, decoder tails and cold paths before mandatory inlining.
mod cold;

use super::eligibility::{FrameSemantics, eligibility_reason_with_frames};
use super::required::InlineBranchHints;
use keel_ir::dominators::ControlFlowGraph;
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{
    Block, BlockCall, CallArgs, CallConv, Function, Inst, InstData, Intrinsic, Module, Purpose,
    Type, ValueDef,
};

const MIN_COPIES: usize = 4;
const MIN_REGION: usize = 512;
const MIN_SHARED_BODY: usize = 240;
const MAX_SHARED_BODY: usize = 768;
const MAX_GUARD: usize = 32;
const MAX_BLOCKS: usize = 1024;
const MAX_PARAMS: usize = 12;

enum Plan {
    Guarded(Block, FxHashSet<Block>),
    Cold(cold::Region),
    Body,
}

struct StandaloneSites {
    region: cold::Region,
    calls: Vec<(usize, Inst)>,
    wrapper: Function,
    helper_name: String,
}

pub(super) fn run(
    module: &mut Module,
    sites: &[Vec<Inst>],
    recursive: &FxHashSet<String>,
    hints: &InlineBranchHints,
) {
    if !module.files.is_empty() || !module.assembly.is_empty() {
        return;
    }
    let functions: FxHashMap<_, _> = module
        .functions
        .iter()
        .map(|f| (f.name.as_str(), f))
        .collect();
    let counts = copies(module, sites, recursive);
    let names: FxHashSet<_> = module
        .functions
        .iter()
        .flat_map(|f| {
            f.callees()
                .map(|(_, d)| d.name.as_str())
                .chain(f.data_symbols().map(|(_, s)| s))
        })
        .collect();
    let candidates: Vec<_> = module
        .functions
        .iter()
        .enumerate()
        .filter(|(_, f)| {
            counts.get(f.name.as_str()).copied().unwrap_or(0) >= 2
                && !recursive.contains(&f.name)
                && eligible(f)
        })
        .filter_map(|(index, f)| {
            let count = counts[f.name.as_str()];
            let size = f.layout_insts().take(MAX_SHARED_BODY + 1).count();
            let region = if size >= MIN_REGION {
                if count < MIN_COPIES {
                    return None;
                }
                guarded_tail(f)
                    .map(|(entry, region)| Plan::Guarded(entry, region))
                    .or_else(|| {
                        (f.sig.returns[0].ty == Type::Ptr)
                            .then(|| cold::output_suffix(f))
                            .flatten()
                            .map(Plan::Cold)
                    })
                    .or_else(|| {
                        hints
                            .get(&f.name)
                            .and_then(|hints| cold::find(f, hints))
                            .map(Plan::Cold)
                    })
            } else if f.sig.returns[0].ty == Type::Ptr {
                cold::wide_encoding_path(f, &functions).map(Plan::Cold)
            } else {
                None
            };
            // Keep an existing partial outline when it can leave the
            // validation or dispatch in the mandatory wrapper.
            let plan = region.or_else(|| {
                (count >= MIN_COPIES && (MIN_SHARED_BODY..=MAX_SHARED_BODY).contains(&size))
                    .then_some(Plan::Body)
            })?;
            if !movable(f, &functions) {
                return None;
            }
            let name = format!("{}.outlined", f.name);
            if module.has_symbol(&name) || names.contains(name.as_str()) {
                return None;
            }
            let standalone = (!matches!(plan, Plan::Body))
                .then(|| standalone_sites(module, sites, &names, f))
                .flatten();
            Some((index, plan, name, standalone))
        })
        .collect();

    for (index, plan, name, standalone) in candidates {
        if let Some(StandaloneSites {
            region,
            calls,
            mut wrapper,
            helper_name,
        }) = standalone
        {
            let helper = region.outline(&mut wrapper, helper_name);
            for (index, inst) in calls {
                let caller = &mut module.functions[index];
                let replacement = caller.import_function(&wrapper.name, wrapper.sig.clone());
                caller.set_callee_attrs(replacement, wrapper.attrs.clone());
                let contract = caller.call_contract(inst).cloned();
                let facts = caller.inst_facts(inst).copied();
                let InstData::Call { func, .. } = caller.inst_data_mut(inst) else {
                    unreachable!("standalone site is a direct call")
                };
                *func = replacement;
                if let Some(contract) = contract {
                    caller
                        .set_call_contract(inst, contract)
                        .expect("the replacement has the original ABI");
                }
                if let Some(facts) = facts {
                    caller
                        .set_inst_facts(inst, facts)
                        .expect("the replacement has the original result");
                }
            }
            module.functions.extend([wrapper, helper]);
        }
        let f = &mut module.functions[index];
        let helper = match plan {
            Plan::Guarded(entry, region) => outline(f, entry, &region, name),
            Plan::Cold(region) => region.outline(f, name),
            Plan::Body => share_body(f, name),
        };
        module.functions.push(helper);
    }
}

/// Standalone copies need no nested mandatory specialization. Keep the
/// existing regions for callers that are themselves alwaysinline.
fn standalone_sites(
    module: &Module,
    sites: &[Vec<Inst>],
    names: &FxHashSet<&str>,
    callee: &Function,
) -> Option<StandaloneSites> {
    if callee.layout_insts().take(1024).count() < 1024 {
        return None;
    }
    let mut calls = Vec::new();
    let mut nested = 0;
    for (index, (caller, sites)) in module.functions.iter().zip(sites).enumerate() {
        let start = calls.len();
        for &site in sites {
            if let InstData::Call { func, .. } = caller.inst_data(site)
                && caller.callee(*func).name == callee.name
            {
                if caller.attrs.alwaysinline {
                    nested += 1;
                } else if !caller.attrs.optnone && caller.attrs.optimize.is_empty() {
                    calls.push((index, site));
                }
            }
        }
        // Leave one direct copy in a scanning loop. Calls reachable only
        // once per invocation still share the suffix.
        if calls.len() - start > 1 {
            let cfg = ControlFlowGraph::compute(caller);
            if let Some(site) = calls[start..].iter().position(|&(_, inst)| {
                let block = caller.inst_block(inst);
                cfg.succs(block)
                    .iter()
                    .any(|&succ| cold::successors(&cfg, succ).contains(&block))
            }) {
                calls.remove(start + site);
            }
        }
    }
    if calls.len() < MIN_COPIES || nested < 2 {
        return None;
    }
    let wrapper_name = format!("{}.shared", callee.name);
    let helper_name = format!("{wrapper_name}.outlined");
    if [&wrapper_name, &helper_name]
        .iter()
        .any(|name| module.has_symbol(name) || names.contains(name.as_str()))
    {
        return None;
    }
    let mut wrapper = callee.clone();
    wrapper.name = wrapper_name;
    // Clean the prefix before finding the call boundary so redundant loads
    // and constant initializers stay out of the shared helper's signature.
    crate::simplify_cfg::run(&mut wrapper);
    crate::gvn::run(&mut wrapper);
    crate::LOAD_REUSE.run(&mut wrapper, &crate::OptimizationContext::default());
    crate::gcm::run_size(&mut wrapper);
    crate::dce::run(&mut wrapper);
    let region = cold::large_standalone_suffix(&wrapper)?;
    Some(StandaloneSites {
        region,
        calls,
        wrapper,
        helper_name,
    })
}

/// Count copies through mandatory wrapper chains, saturating at the
/// profitability threshold. The mandatory recursion check owns diagnostics.
fn copies<'a>(
    module: &'a Module,
    sites: &[Vec<Inst>],
    recursive: &FxHashSet<String>,
) -> FxHashMap<&'a str, usize> {
    let bodies: FxHashMap<_, _> = module
        .functions
        .iter()
        .enumerate()
        .filter(|(_, f)| f.attrs.alwaysinline && !recursive.contains(&f.name))
        .map(|(index, f)| (f.name.as_str(), index))
        .collect();
    let mut counts = FxHashMap::<_, usize>::default();
    let mut work: Vec<_> = module
        .functions
        .iter()
        .enumerate()
        .filter(|(_, f)| !f.local || !f.attrs.alwaysinline || f.attrs.used || f.attrs.retain)
        .map(|(index, _)| (index, 1))
        .collect();
    while let Some((index, add)) = work.pop() {
        let f = &module.functions[index];
        for &site in &sites[index] {
            if let InstData::Call { func, .. } = f.inst_data(site) {
                let name = f.callee(*func).name.as_str();
                if let Some(&target) = bodies.get(name) {
                    let count = counts.entry(name).or_default();
                    let delta = add.min(MIN_COPIES - *count);
                    *count += delta;
                    if delta > 0 {
                        work.push((target, delta));
                    }
                }
            }
        }
    }
    counts
}

fn eligible(f: &Function) -> bool {
    f.local
        && !f.weak_odr
        && f.attrs.alwaysinline
        && !f.attrs.frame_pointer
        && !f.attrs.flatten
        && !f.attrs.used
        && !f.attrs.retain
        && !f.attrs.constructor
        && !f.attrs.destructor
        && f.attrs.section.is_none()
        && f.attrs.optimize.is_empty()
        && f.attrs.target_features.is_empty()
        && f.sig.cc == CallConv::C
        && f.sig.x86_vector_abi.is_none()
        && !f.sig.variadic
        && f.sig.params.len() <= MAX_PARAMS
        && f.sig.params.iter().all(|p| {
            p.purpose == Purpose::Normal
                && matches!(
                    p.ty,
                    Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr
                )
        })
        && matches!(f.sig.returns.as_slice(), [r]
            if r.purpose == Purpose::Normal && matches!(r.ty, Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr))
        && f.num_blocks() <= MAX_BLOCKS
        && eligibility_reason_with_frames(f, false, FrameSemantics::Preserve).is_none()
}

// Follow local calls so a nested mandatory body cannot bind an asm operand,
// frame observer, or target permission to the new helper. Unknown callees
// may themselves use a caller's frame or return twice.
fn movable(f: &Function, functions: &FxHashMap<&str, &Function>) -> bool {
    let mut visited = FxHashSet::default();
    let mut work = vec![f];
    while let Some(f) = work.pop() {
        if !visited.insert(f.name.as_str()) {
            continue;
        }
        if !f.local
            || f.attrs.weak
            || f.weak_odr
            || f.sig.returns_twice
            || f.personality.is_some()
            || !f.attrs.target_features.is_empty()
        {
            return false;
        }
        for (_, i) in f.layout_insts() {
            match f.inst_data(i) {
                InstData::Call { func, .. } => {
                    let callee = f.callee(*func);
                    let Some(body) = functions.get(callee.name.as_str()) else {
                        return false;
                    };
                    if callee.sig.returns_twice || callee.attrs.weak || callee.sig != body.sig {
                        return false;
                    }
                    work.push(body);
                }
                InstData::Intrinsic {
                    id:
                        Intrinsic::Memcpy
                        | Intrinsic::Memmove
                        | Intrinsic::Memset
                        | Intrinsic::Memcmp
                        | Intrinsic::LifetimeStart
                        | Intrinsic::LifetimeEnd,
                    ..
                } => {}
                InstData::Intrinsic { .. }
                | InstData::InlineAsm { .. }
                | InstData::X86RflagsRegion { .. }
                | InstData::VaArg { .. }
                | InstData::AggregateVaArg { .. }
                | InstData::CallIndirect { .. }
                | InstData::ReturnCall { .. }
                | InstData::ReturnCallIndirect { .. }
                | InstData::Invoke { .. }
                | InstData::LandingPad { .. }
                | InstData::EhTypeid { .. } => return false,
                _ => {}
            }
        }
    }
    true
}

fn guarded_tail(f: &Function) -> Option<(Block, FxHashSet<Block>)> {
    let entry = f.entry_block()?;
    let cfg = ControlFlowGraph::compute(f);
    // Visit only the shallow validation prefix. A complex prefix needs a
    // profitability model for its live inputs and execution frequency.
    let mut work = vec![entry];
    let mut prefix = FxHashSet::default();
    while let Some(block) = work.pop() {
        if !prefix.insert(block) {
            continue;
        }
        if prefix.len() > MAX_GUARD {
            break;
        }
        if f.block_insts(block).iter().all(|&i| guard_inst(f, i)) {
            work.extend_from_slice(cfg.succs(block));
            continue;
        }
        if !f.block_params(block).is_empty() {
            continue;
        }
        let region = cold::successors(&cfg, block);
        if region.contains(&entry)
            || region
                .iter()
                .any(|&b| b != block && cfg.preds(b).iter().any(|p| !region.contains(p)))
        {
            continue;
        }
        let mut kept = 0;
        let mut return_guard = false;
        let mut size = 0;
        let mut valid = true;
        for (b, i) in f.layout_insts() {
            if !region.contains(&b) {
                kept += 1;
                return_guard |= matches!(f.inst_data(i), InstData::Return { .. });
                valid &= guard_inst(f, i);
                continue;
            }
            size += 1;
            f.inst_data(i).for_each_operand(|v| {
                valid &= match f.value_def(f.resolve(v)) {
                    ValueDef::Param(b, _) => b == entry || region.contains(&b),
                    ValueDef::Result(i, _) => region.contains(&f.inst_block(i)),
                    ValueDef::Alias(_) => false,
                };
            });
        }
        if valid && return_guard && kept <= MAX_GUARD && size >= MIN_REGION {
            return Some((block, region));
        }
    }
    None
}

fn guard_inst(f: &Function, inst: Inst) -> bool {
    match f.inst_data(inst) {
        InstData::Iconst { .. }
        | InstData::Convert { .. }
        | InstData::Icmp { .. }
        | InstData::Jump { .. }
        | InstData::Brif { .. } => true,
        InstData::Return { args } => matches!(
            args.as_slice(),
            [arg] if matches!(f.value_def(f.resolve(*arg)), ValueDef::Result(def, 0)
                if matches!(f.inst_data(def), InstData::Iconst { imm, .. } if *imm < 0))
        ),
        _ => false,
    }
}

fn mark_helper(helper: &mut Function) {
    helper.attrs.alwaysinline = false;
    helper.attrs.inlinehint = false;
    helper.attrs.noinline = true;
}

/// Retain the original entry for address-taken functions and give mandatory
/// sites a wrapper that inlines to the call of a private, shared body.
fn share_body(f: &mut Function, name: String) -> Function {
    let mut wrapper = Function::new(&f.name, f.sig.clone());
    wrapper.attrs = f.attrs.clone();
    wrapper.restrict_params.clone_from(&f.restrict_params);
    wrapper.local = f.local;
    wrapper.hidden = f.hidden;
    let mut helper = std::mem::replace(f, wrapper);
    helper.name = name;
    mark_helper(&mut helper);

    let entry = f.create_block();
    let mut args = Vec::with_capacity(f.sig.params.len());
    for parameter in &helper.sig.params {
        args.push(f.append_block_param(entry, parameter.ty));
    }
    let callee = f.import_function(&helper.name, helper.sig.clone());
    f.set_callee_attrs(callee, helper.attrs.clone());
    let call = f.append_inst(
        entry,
        InstData::Call {
            func: callee,
            args: args.into(),
        },
    );
    let args = f.inst_results(call).to_vec();
    f.append_inst(entry, InstData::Return { args });
    helper
}

fn outline(
    f: &mut Function,
    region_entry: Block,
    region: &FxHashSet<Block>,
    name: String,
) -> Function {
    let entry = f.entry_block().expect("outlined function has an entry");
    let mut helper = f.clone();
    helper.name = name;
    mark_helper(&mut helper);

    for i in helper.block_insts(entry).to_vec() {
        helper.remove_inst(i);
    }
    let removed: Vec<_> = helper
        .blocks()
        .filter(|b| *b != entry && !region.contains(b))
        .collect();
    helper.remove_blocks(&removed);
    helper.append_inst(
        entry,
        InstData::Jump {
            dest: BlockCall {
                block: region_entry,
                args: Vec::new(),
            },
        },
    );
    helper.compact_callees();

    let removed: Vec<_> = f
        .blocks()
        .filter(|b| *b != region_entry && region.contains(b))
        .collect();
    f.remove_blocks(&removed);
    for i in f.block_insts(region_entry).to_vec() {
        f.remove_inst(i);
    }
    let callee = f.import_function(&helper.name, helper.sig.clone());
    f.set_callee_attrs(callee, helper.attrs.clone());
    let args = CallArgs::from(f.block_params(entry).to_vec());
    let call = f.append_inst(region_entry, InstData::Call { func: callee, args });
    let args = vec![f.first_result(call)];
    f.append_inst(region_entry, InstData::Return { args });
    f.compact_callees();
    helper
}
