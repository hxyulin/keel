//! Share large decoder tails and cold paths before mandatory inlining.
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
const MAX_GUARD: usize = 32;
const MAX_BLOCKS: usize = 1024;
const MAX_PARAMS: usize = 12;

enum Plan {
    Guarded(Block, FxHashSet<Block>),
    Cold(cold::Region),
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
    let candidates: Vec<_> = module
        .functions
        .iter()
        .enumerate()
        .filter(|(_, f)| {
            counts.get(f.name.as_str()).copied().unwrap_or(0) >= MIN_COPIES
                && !recursive.contains(&f.name)
                && eligible(f)
        })
        .filter_map(|(index, f)| {
            let plan = guarded_tail(f)
                .map(|(entry, region)| Plan::Guarded(entry, region))
                .or_else(|| {
                    hints
                        .get(&f.name)
                        .and_then(|hints| cold::find(f, hints))
                        .map(Plan::Cold)
                })?;
            if !movable(f, &functions) {
                return None;
            }
            let name = format!("{}.outlined", f.name);
            if module.has_symbol(&name)
                || module.functions.iter().any(|f| {
                    f.callees().any(|(_, decl)| decl.name == name)
                        || f.data_symbols().any(|(_, symbol)| symbol == name)
                })
            {
                return None;
            }
            Some((index, plan, name))
        })
        .collect();

    for (index, plan, name) in candidates {
        let f = &mut module.functions[index];
        let helper = match plan {
            Plan::Guarded(entry, region) => outline(f, entry, &region, name),
            Plan::Cold(region) => region.outline(f, name),
        };
        module.functions.push(helper);
    }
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
            if r.purpose == Purpose::Normal && matches!(r.ty, Type::I8 | Type::I16 | Type::I32 | Type::I64))
        && f.num_blocks() <= MAX_BLOCKS
        && f.layout_insts().take(MIN_REGION).count() == MIN_REGION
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
