//! Outline repeated single-result diamonds late in the x86 size pipeline.

use std::cmp::Reverse;
use std::hash::{Hash, Hasher};

use keel_ir::dominators::ControlFlowGraph;
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{
    BinaryOp, Block, BlockCall, CallContract, CallConv, ConvertOp, EntityRef, FuncDecl, FuncRef,
    Function, Inst, InstData, Intrinsic, Module, Purpose, Signature, Type, Value, ValueFacts,
};

use crate::{ModuleContext, OptimizationContext, Pass, VectorTarget};

const MIN_SITES: usize = 3;
const MIN_INSTRUCTIONS: usize = 12;
const MAX_BLOCK_INSTRUCTIONS: usize = 18;
const MAX_INPUTS: usize = 3;

pub(super) struct OutlineDiamonds;

impl Pass for OutlineDiamonds {
    fn name(&self) -> &'static str {
        "x86-outline-diamonds"
    }

    fn description(&self) -> &'static str {
        "outline repeated single-result branches into shared x86 helpers"
    }

    fn run(&self, _: &mut Function, _: &OptimizationContext) -> bool {
        false
    }

    fn run_module(&self, module: &mut Module, context: &mut ModuleContext<'_>) -> Option<bool> {
        if context.target != VectorTarget::X86Sse2
            || !module.assembly.is_empty()
            || !module.files.is_empty()
        {
            return Some(false);
        }
        Some(outline(module, context))
    }
}

#[derive(PartialEq, Eq)]
struct Callee(FuncDecl);

impl Hash for Callee {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // A name and ABI usually suffice for the bucket. Equality still
        // checks every declaration attribute before sharing a call.
        self.0.name.hash(state);
        self.0.sig.hash(state);
    }
}

#[derive(PartialEq, Eq, Hash)]
struct Instruction {
    data: InstData,
    result: Option<Value>,
    callee: Option<Callee>,
    contract: Option<CallContract>,
    facts: Option<ValueFacts>,
}

#[derive(PartialEq, Eq, Hash)]
struct Region {
    blocks: [Vec<Instruction>; 3],
    inputs: Vec<(Value, Type)>,
    result: Type,
}

struct Site {
    function: usize,
    head: Block,
    start: usize,
    arms: [Block; 2],
    join: Block,
    args: Vec<Value>,
}

impl Site {
    fn blocks(&self) -> [Block; 3] {
        [self.head, self.arms[0], self.arms[1]]
    }
}

fn scalar(ty: Type) -> bool {
    matches!(ty, Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr)
}

fn eligible(f: &Function) -> bool {
    let attrs = &f.attrs;
    f.num_blocks() >= 4
        && !attrs.alwaysinline
        && !attrs.optnone
        && !attrs.naked
        && !attrs.interrupt
        && !attrs.preserve_memory_faults
        && !attrs.conserve_stack
        && !attrs.x86_no_sse
        && !attrs.x86_no_x87
        && attrs.target_features.is_empty()
        && !f.weak_odr
        && !f.sig.returns_twice
        && f.personality.is_none()
        && f.debug_loc.is_none()
        && f.debug_vars.is_empty()
        && f.layout_insts().all(|(_, inst)| {
            f.inst_loc(inst).is_none()
                && !matches!(
                    f.inst_data(inst),
                    InstData::InlineAsm { .. }
                        | InstData::Invoke { .. }
                        | InstData::LandingPad { .. }
                        | InstData::X86RflagsRegion { .. }
                )
                && !matches!(f.inst_data(inst), InstData::Intrinsic { id, .. }
                    if !matches!(id, Intrinsic::LifetimeStart | Intrinsic::LifetimeEnd))
        })
}

fn movable(f: &Function, inst: Inst) -> bool {
    let valid_results = f
        .inst_results(inst)
        .iter()
        .all(|&v| f.resolve(v) == v && scalar(f.value_type(v)));
    valid_results
        && match f.inst_data(inst) {
            InstData::Iconst { .. } => true,
            InstData::Binary { op, .. } => matches!(
                op,
                BinaryOp::Iadd
                    | BinaryOp::Isub
                    | BinaryOp::Ptradd
                    | BinaryOp::And
                    | BinaryOp::Or
                    | BinaryOp::Xor
                    | BinaryOp::Shl
                    | BinaryOp::Ushr
                    | BinaryOp::Sshr
            ),
            InstData::Convert { op, .. } => {
                matches!(op, ConvertOp::Sext | ConvertOp::Uext | ConvertOp::Trunc)
            }
            InstData::Icmp { args, .. } => scalar(f.value_type(f.resolve(args[0]))),
            InstData::Load { flags, ty, .. } => {
                scalar(*ty) && !flags.volatile && (flags.trap_ub || flags.notrap)
            }
            InstData::Store { flags, value, .. } => {
                scalar(f.value_type(f.resolve(*value)))
                    && !flags.volatile
                    && (flags.trap_ub || flags.notrap)
            }
            InstData::Call { func, args } => {
                let callee = f.callee(*func);
                !callee.sig.returns_twice
                    && !callee.sig.variadic
                    && !callee.attrs.noreturn
                    && !args.has_explicit_abi()
                    && callee.sig.returns.len() <= 1
                    && callee
                        .sig
                        .params
                        .iter()
                        .chain(&callee.sig.returns)
                        .all(|p| scalar(p.ty) && p.purpose == Purpose::Normal)
            }
            _ => false,
        }
}

fn collect(f: &Function, function: usize, groups: &mut FxHashMap<Region, Vec<Site>>) {
    let cfg = ControlFlowGraph::compute(f);
    let mut uses = vec![0usize; f.num_values()];
    for (_, inst) in f.layout_insts() {
        f.inst_data(inst).for_each_operand(|v| {
            uses[f.resolve(v).index()] += 1;
        });
    }
    for head in cfg.reverse_postorder(f) {
        let insts = f.block_insts(head);
        let Some((&term, prefix)) = insts.split_last() else {
            continue;
        };
        let InstData::Brif { dests, .. } = f.inst_data(term) else {
            continue;
        };
        let arms = [dests[0].block, dests[1].block];
        if arms[0] == arms[1]
            || dests.iter().any(|dest| !dest.args.is_empty())
            || arms
                .iter()
                .any(|&arm| arm == head || Some(arm) == f.entry_block() || cfg.preds(arm) != [head])
        {
            continue;
        }
        let [left, right] = arms.map(|block| f.block_insts(block));
        let (Some((&left_term, left_body)), Some((&right_term, right_body))) =
            (left.split_last(), right.split_last())
        else {
            continue;
        };
        let (InstData::Jump { dest: a }, InstData::Jump { dest: b }) =
            (f.inst_data(left_term), f.inst_data(right_term))
        else {
            continue;
        };
        let join = a.block;
        let [param] = f.block_params(join) else {
            continue;
        };
        let result = f.value_type(*param);
        if b.block != join
            || a.args.len() != 1
            || b.args.len() != 1
            || [head, arms[0], arms[1]].contains(&join)
            || !scalar(result)
            || [left_body, right_body].into_iter().any(|body| {
                body.len() > MAX_BLOCK_INSTRUCTIONS || !body.iter().all(|&i| movable(f, i))
            })
        {
            continue;
        }

        let longest = prefix
            .iter()
            .rev()
            .take(MAX_BLOCK_INSTRUCTIONS)
            .take_while(|&&i| movable(f, i))
            .count();
        for start in prefix.len() - longest..prefix.len() {
            let parts = [&insts[start..], left, right];
            if parts.iter().map(|part| part.len()).sum::<usize>() < MIN_INSTRUCTIONS {
                continue;
            }
            let Some((region, args)) = normalize(f, parts, result, &uses) else {
                continue;
            };
            groups.entry(region).or_default().push(Site {
                function,
                head,
                start,
                arms,
                join,
                args,
            });
        }
    }
}

fn normalize(
    f: &Function,
    parts: [&[Inst]; 3],
    result: Type,
    uses: &[usize],
) -> Option<(Region, Vec<Value>)> {
    let mut internal = FxHashMap::default();
    for &i in parts.iter().flat_map(|part| part.iter()) {
        for &v in f.inst_results(i) {
            internal.insert(v, 0usize);
        }
    }
    for &i in parts.iter().flat_map(|part| part.iter()) {
        f.inst_data(i).for_each_operand(|v| {
            if let Some(count) = internal.get_mut(&f.resolve(v)) {
                *count += 1;
            }
        });
    }
    // This includes aliases and uses in unreachable blocks. Only the shared
    // join parameter may carry one of the region's values out.
    if internal.iter().any(|(v, &n)| uses[v.index()] != n) {
        return None;
    }

    let mut region = Region {
        blocks: Default::default(),
        inputs: Vec::new(),
        result,
    };
    let mut args = Vec::new();
    let mut values = FxHashMap::default();
    for (index, (block, part)) in region.blocks.iter_mut().zip(parts).enumerate() {
        for &i in part {
            let mut data = match f.inst_data(i) {
                InstData::Brif { cond, .. } if index == 0 => InstData::Brif {
                    cond: *cond,
                    dests: Box::new([
                        BlockCall {
                            block: Block::new(1),
                            args: vec![],
                        },
                        BlockCall {
                            block: Block::new(2),
                            args: vec![],
                        },
                    ]),
                },
                InstData::Jump { dest } => InstData::Return {
                    args: dest.args.clone(),
                },
                data => data.clone(),
            };
            let mut valid = true;
            data.for_each_operand_mut(|v| {
                let real = f.resolve(*v);
                if let Some(&renamed) = values.get(&real) {
                    *v = renamed;
                } else if !internal.contains_key(&real)
                    && args.len() < MAX_INPUTS
                    && scalar(f.value_type(real))
                {
                    let renamed = Value::new(values.len());
                    values.insert(real, renamed);
                    args.push(real);
                    region.inputs.push((renamed, f.value_type(real)));
                    *v = renamed;
                } else {
                    valid = false;
                }
            });
            if !valid {
                return None;
            }
            let result = match f.inst_results(i) {
                [] => None,
                [real] => {
                    let renamed = Value::new(values.len());
                    values.insert(*real, renamed);
                    Some(renamed)
                }
                _ => return None,
            };
            let callee = if let InstData::Call { func, .. } = &mut data {
                let declaration = f.callee(*func).clone();
                *func = FuncRef::new(0);
                Some(Callee(declaration))
            } else {
                None
            };
            block.push(Instruction {
                data,
                result,
                callee,
                contract: f.call_contract(i).cloned(),
                facts: f.inst_facts(i).copied(),
            });
        }
    }
    Some((region, args))
}

fn helper(region: &Region, name: String) -> Function {
    let params: Vec<_> = region.inputs.iter().map(|&(_, ty)| ty).collect();
    let mut sig = Signature::new(&params, &[region.result]);
    sig.cc = CallConv::Fast;
    let mut func = Function::new(name, sig);
    func.local = true;
    func.attrs.noinline = true;
    let blocks = std::array::from_fn::<_, 3, _>(|_| func.create_block());
    let mut values = FxHashMap::default();
    for &(v, ty) in &region.inputs {
        values.insert(v, func.append_block_param(blocks[0], ty));
    }
    for (block, body) in blocks.into_iter().zip(&region.blocks) {
        for inst in body {
            let mut data = inst.data.clone();
            data.for_each_operand_mut(|v| *v = values[v]);
            if let (InstData::Call { func: callee, .. }, Some(Callee(decl))) =
                (&mut data, &inst.callee)
            {
                *callee = func.import_function(&decl.name, decl.sig.clone());
                func.set_callee_attrs(*callee, decl.attrs.clone());
            }
            let new = func.append_inst(block, data);
            if let Some(v) = inst.result {
                values.insert(v, func.first_result(new));
            }
            if let Some(contract) = &inst.contract {
                func.set_call_contract(new, contract.clone())
                    .expect("outlined call retains its signature");
            }
            if let Some(facts) = inst.facts {
                func.set_inst_facts(new, facts)
                    .expect("outlined instruction retains its result type");
            }
        }
    }
    func
}

fn outline(module: &mut Module, context: &mut ModuleContext<'_>) -> bool {
    let mut groups = FxHashMap::default();
    for (index, func) in module.functions.iter().enumerate() {
        if context.enabled(func) && eligible(func) {
            collect(func, index, &mut groups);
        }
    }
    let mut groups: Vec<_> = groups
        .into_iter()
        .filter(|(_, sites)| sites.len() >= MIN_SITES)
        .collect();
    if groups.is_empty() {
        return false;
    }
    // Consider the larger savings first. The earliest possible source site
    // breaks ties without making the result depend on hash table order.
    groups.sort_unstable_by_key(|(region, sites)| {
        let insts = region.blocks.iter().map(Vec::len).sum::<usize>();
        let first = &sites[0];
        (
            Reverse((sites.len() - 1) * insts),
            first.function,
            first.head,
            first.start,
        )
    });
    let mut reserved: FxHashSet<_> = module
        .functions
        .iter()
        .flat_map(|f| {
            f.callees()
                .map(|(_, d)| d.name.clone())
                .chain(f.data_symbols().map(|(_, name)| name.to_owned()))
        })
        .collect();
    for item in module
        .data
        .iter()
        .filter_map(|d| d.init.as_ref())
        .flat_map(|d| &d.items)
    {
        if let keel_ir::DataItem::Ptr { symbol, .. } | keel_ir::DataItem::RttiName { symbol } = item
        {
            reserved.insert(symbol.clone());
        }
    }

    let mut occupied = FxHashSet::default();
    let mut changed = false;
    let mut serial = 0;
    context.changed.resize(module.functions.len(), false);
    for (region, sites) in groups {
        let mut used = FxHashSet::default();
        let mut selected = Vec::new();
        for site in sites {
            let keys = site.blocks().map(|b| (site.function, b));
            if keys
                .iter()
                .any(|key| occupied.contains(key) || used.contains(key))
            {
                continue;
            }
            used.extend(keys);
            selected.push(site);
        }
        if selected.len() < MIN_SITES {
            continue;
        }
        let name = loop {
            let name = format!(
                "{}.outlined.branch{serial}",
                module.functions[selected[0].function].name
            );
            serial += 1;
            if !reserved.contains(&name) && !module.has_symbol(&name) {
                break name;
            }
        };
        let helper = helper(&region, name);
        for site in selected {
            let f = &mut module.functions[site.function];
            let removed = f.block_insts(site.head)[site.start..].to_vec();
            f.remove_insts(site.head, &removed);
            let callee = f.import_function(&helper.name, helper.sig.clone());
            f.set_callee_attrs(callee, helper.attrs.clone());
            let call = f.append_inst(
                site.head,
                InstData::Call {
                    func: callee,
                    args: site.args.into(),
                },
            );
            let value = f.first_result(call);
            f.append_inst(
                site.head,
                InstData::Jump {
                    dest: BlockCall {
                        block: site.join,
                        args: vec![value],
                    },
                },
            );
            f.remove_blocks(&site.arms);
            context.changed[site.function] = true;
        }
        occupied.extend(used);
        module.functions.push(helper);
        context.changed.push(true);
        changed = true;
    }
    changed
}
