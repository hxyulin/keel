//! Replace repeated constant switch destinations with bounded byte lookups.

use keel_ir::dominators::ControlFlowGraph;
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{
    Block, BlockCall, DataInit, DataItem, DataObject, EntityRef, Function, InsertPoint, Inst,
    InstData, IntCC, MemoryFlags, Module, Symbol, Type, Value, ValueDef,
};

use crate::{ModuleContext, OptimizationContext, Pass, VectorTarget};

const MAX_CASES: usize = 128;
const MAX_TABLE_BYTES: usize = 512;
const MISS: u8 = u8::MAX;
const MIN_SAVINGS: usize = 8;

pub(super) struct SwitchValues;

impl Pass for SwitchValues {
    fn name(&self) -> &'static str {
        "x86-switch-values"
    }

    fn description(&self) -> &'static str {
        "replace repeated constant switch destinations with compact byte lookups"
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
        Some(run(module, context))
    }
}

#[derive(Clone, Copy)]
struct Case {
    slot: usize,
    key: u64,
    value: i64,
    via: Option<Block>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Destination {
    Join(Block),
    Return(Type),
    StoreReturn {
        addr: Value,
        flags: MemoryFlags,
        stored: Type,
        returned: Type,
    },
}

struct Plan {
    term: Inst,
    dest: Destination,
    ty: Type,
    signed: bool,
    cases: Vec<Case>,
    cuts: Vec<usize>,
    savings: usize,
}

fn integer_mask(ty: Type) -> Option<u64> {
    match ty {
        Type::I8 | Type::I16 | Type::I32 | Type::I64 => Some(u64::MAX >> (64 - 8 * ty.bytes()?)),
        _ => None,
    }
}

fn literal(f: &Function, value: Value) -> Option<(Type, i64)> {
    let ValueDef::Result(def, _) = f.value_def(f.resolve(value)) else {
        return None;
    };
    let InstData::Iconst { ty, imm } = *f.inst_data(def) else {
        return None;
    };
    integer_mask(ty)?;
    Some((ty, imm))
}

fn literal_edge(
    f: &Function,
    edge: &BlockCall,
    uses: &[usize],
) -> Option<(Destination, i64, Option<Block>)> {
    if let [arg] = edge.args.as_slice() {
        let (_, imm) = literal(f, *arg)?;
        return Some((Destination::Join(edge.block), imm, None));
    }
    if !edge.args.is_empty() {
        return None;
    }
    let (&term, body) = f.block_insts(edge.block).split_last()?;
    if body.len() > 3 {
        return None;
    }
    let mut store = None;
    for &inst in body {
        match *f.inst_data(inst) {
            InstData::Iconst { .. } => {
                let value = f.first_result(inst);
                let mut local_uses = 0;
                for &user in f.block_insts(edge.block) {
                    f.inst_data(user).for_each_operand(|v| {
                        local_uses += usize::from(f.resolve(v) == value);
                    });
                }
                if f.resolve(value) != value || uses[value.index()] != local_uses {
                    return None;
                }
            }
            InstData::Store { value, addr, flags } if store.is_none() && !flags.volatile => {
                let (ty, imm) = literal(f, value)?;
                if !(0..16).contains(&imm) {
                    return None;
                }
                store = Some((f.resolve(addr), flags, ty, imm));
            }
            _ => return None,
        }
    }
    let (dest, imm) = match f.inst_data(term) {
        InstData::Jump { dest } if store.is_none() => {
            let &[arg] = dest.args.as_slice() else {
                return None;
            };
            (Destination::Join(dest.block), literal(f, arg)?.1)
        }
        InstData::Return { args } => {
            let &[arg] = args.as_slice() else { return None };
            let (returned, ret) = literal(f, arg)?;
            if let Some((addr, flags, stored, value)) = store {
                if !(0..16).contains(&ret) {
                    return None;
                }
                let packed = (value << 4) | ret;
                if packed == i64::from(MISS) {
                    return None;
                }
                (
                    Destination::StoreReturn {
                        addr,
                        flags,
                        stored,
                        returned,
                    },
                    packed,
                )
            } else {
                (Destination::Return(returned), ret)
            }
        }
        _ => return None,
    };
    Some((dest, imm, Some(edge.block)))
}

fn dispatch_cost(keys: &[u64], unique: usize) -> usize {
    if keys.is_empty() {
        return 5;
    }
    let span = keys.iter().max().unwrap_or(&0) - keys.iter().min().unwrap_or(&0);
    let count = keys.len();
    if count >= 4 && span < 3 * count as u64 && span < 4096 {
        let slots = span as usize + 1;
        // A local table normally uses 16-bit offsets, or byte indices into
        // distinct offsets when destinations repeat.
        24 + (slots * 2).min(slots + unique * 2 + 8)
    } else {
        5 + keys
            .iter()
            .map(|&k| if k <= 127 { 5 } else { 8 })
            .sum::<usize>()
    }
}

fn cluster_cost(cases: &[Case]) -> Option<usize> {
    let [first, .., last] = cases else {
        return None;
    };
    let bytes = last.key.checked_sub(first.key)?.checked_add(1)?;
    let bytes = usize::try_from(bytes).ok()?;
    (bytes <= MAX_TABLE_BYTES).then_some(bytes + 28)
}

fn clusters(cases: &[Case]) -> Option<(Vec<usize>, usize)> {
    let mut best = cluster_cost(cases).map(|cost| (vec![cases.len()], cost));
    for split in 3..=cases.len().saturating_sub(3) {
        let (Some(a), Some(b)) = (cluster_cost(&cases[..split]), cluster_cost(&cases[split..]))
        else {
            continue;
        };
        if best.as_ref().is_none_or(|(_, cost)| a + b < *cost) {
            best = Some((vec![split, cases.len()], a + b));
        }
    }
    best
}

fn plan(
    f: &Function,
    cfg: &ControlFlowGraph,
    uses: &[usize],
    head: Block,
    term: Inst,
) -> Option<Plan> {
    let InstData::Switch { arg, cases, dests } = f.inst_data(term) else {
        return None;
    };
    if !(5..=MAX_CASES).contains(&cases.len()) {
        return None;
    }
    let mask = integer_mask(f.value_type(f.resolve(*arg)))?;
    let keys: Vec<_> = cases.iter().map(|&value| value as u64 & mask).collect();
    let estimate = dispatch_cost(&keys, dests.iter().collect::<FxHashSet<_>>().len());

    let mut groups: FxHashMap<Destination, Vec<Case>> = FxHashMap::default();
    for (i, &key) in keys.iter().enumerate() {
        if let Some((dest, value, via)) = literal_edge(f, &dests[i + 1], uses) {
            if let Destination::StoreReturn { addr, .. } = dest {
                // With one incoming block and no local definition, the
                // store address is available at dispatch.
                let arm = dests[i + 1].block;
                if cfg.preds(arm).iter().any(|&pred| pred != head)
                    || f.entry_block() == Some(arm)
                    || matches!(f.value_def(addr), ValueDef::Result(i, _) if f.inst_block(i) == arm)
                {
                    continue;
                }
            }
            groups.entry(dest).or_default().push(Case {
                slot: i + 1,
                key,
                value,
                via,
            });
        }
    }
    groups
        .into_iter()
        .filter_map(|(dest, mut group)| {
            if group.len() < 5
                || group
                    .iter()
                    .map(|c| c.value)
                    .collect::<FxHashSet<_>>()
                    .len()
                    < 3
            {
                return None;
            }
            let (ty, stub_cost, sink_cost) = match dest {
                Destination::Join(join) => {
                    let [param] = *f.block_params(join) else {
                        return None;
                    };
                    (f.value_type(param), 7, 0)
                }
                Destination::Return(ty) => (ty, 6, 4),
                Destination::StoreReturn { .. } => (Type::I8, 12, 14),
            };
            let signed = if group.iter().all(|c| (0..255).contains(&c.value)) {
                false
            } else if group
                .iter()
                .all(|c| (-128..=127).contains(&c.value) && c.value != -1)
            {
                true
            } else {
                return None;
            };
            group.sort_unstable_by_key(|c| c.key);
            let (cuts, cost) = clusters(&group)?;
            let selected: FxHashSet<_> = group.iter().map(|c| c.slot).collect();
            let stubs: FxHashSet<_> = group
                .iter()
                .filter_map(|c| c.via)
                .filter(|&b| {
                    cfg.preds(b).iter().all(|&p| p == head)
                        && dests
                            .iter()
                            .enumerate()
                            .all(|(slot, dest)| dest.block != b || selected.contains(&slot))
                })
                .collect();
            let rest: Vec<_> = keys
                .iter()
                .enumerate()
                .filter_map(|(i, &key)| (!selected.contains(&(i + 1))).then_some(key))
                .collect();
            let unique = dests
                .iter()
                .enumerate()
                .filter_map(|(i, d)| (!selected.contains(&i)).then_some(d))
                .collect::<FxHashSet<_>>()
                .len();
            let savings = (estimate + stubs.len() * stub_cost)
                .saturating_sub(cost + dispatch_cost(&rest, unique) + sink_cost);
            (savings >= MIN_SAVINGS).then_some(Plan {
                term,
                dest,
                ty,
                signed,
                cases: group,
                cuts,
                savings,
            })
        })
        .max_by_key(|p| (p.savings, std::cmp::Reverse(p.cases[0].key)))
}

fn run(module: &mut Module, context: &mut ModuleContext<'_>) -> bool {
    context.changed.resize(module.functions.len(), false);
    let mut serial = 0;
    let mut changed = false;
    for index in 0..module.functions.len() {
        let f = &module.functions[index];
        if !context.enabled(f)
            || f.attrs.optnone
            || f.attrs.preserve_memory_faults
            || f.attrs.naked
            || f.attrs.interrupt
            || f.debug_loc.is_some()
            || !f.debug_vars.is_empty()
            || !f
                .layout_insts()
                .any(|(_, i)| matches!(f.inst_data(i), InstData::Switch { .. }))
            || f.layout_insts().any(|(_, i)| {
                f.inst_loc(i).is_some()
                    || matches!(f.inst_data(i), InstData::InlineAsm { .. })
                    || crate::gcm::observes_x86_flags(f.inst_data(i))
            })
        {
            continue;
        }
        let cfg = ControlFlowGraph::compute(f);
        let mut uses = vec![0usize; f.num_values()];
        for (_, inst) in f.layout_insts() {
            f.inst_data(inst)
                .for_each_operand(|v| uses[f.resolve(v).index()] += 1);
        }
        let plans: Vec<_> = f
            .blocks()
            .filter_map(|b| {
                let &term = f.block_insts(b).last()?;
                plan(f, &cfg, &uses, b, term)
            })
            .collect();
        if plans.is_empty() {
            continue;
        }
        for plan in plans {
            let name = loop {
                let name = format!(".Lkeel.switch.values.{serial}");
                serial += 1;
                if (0..plan.cuts.len()).all(|part| !module.has_symbol(&format!("{name}.{part}"))) {
                    break name;
                }
            };
            let tables = apply(&mut module.functions[index], plan, &name);
            module.data.extend(tables);
        }
        let f = &mut module.functions[index];
        crate::simplify_cfg::run(f);
        crate::dce::run(f);
        context.changed[index] = true;
        changed = true;
    }
    changed
}

fn apply(f: &mut Function, plan: Plan, stem: &str) -> Vec<DataObject> {
    let InstData::Switch { arg, cases, dests } = f.inst_data(plan.term).clone() else {
        unreachable!("a switch value plan still owns its switch");
    };
    let arg_ty = f.value_type(f.resolve(arg));
    let join = destination(f, plan.dest);
    let fallback = f.create_block();
    let selected: FxHashSet<_> = plan.cases.iter().map(|c| c.slot).collect();
    let rest: Vec<_> = cases
        .iter()
        .zip(&dests[1..])
        .enumerate()
        .filter(|(i, _)| !selected.contains(&(i + 1)))
        .map(|(_, pair)| pair)
        .collect();
    if rest.is_empty() {
        let dest = dests[0].clone();
        f.append_inst(fallback, InstData::Jump { dest });
    } else {
        let cases = rest.iter().map(|&(&key, _)| key).collect();
        let mut kept = vec![dests[0].clone()];
        kept.extend(rest.into_iter().map(|(_, dest)| dest.clone()));
        f.append_inst(
            fallback,
            InstData::Switch {
                arg,
                cases: Box::new(cases),
                dests: kept,
            },
        );
    }

    let mut objects = Vec::new();
    let mut start = 0;
    let mut at = InsertPoint::Before(plan.term);
    for (part, &end) in plan.cuts.iter().enumerate() {
        let group = &plan.cases[start..end];
        let base = group[0].key;
        let span = group[group.len() - 1].key - base;
        let mut bytes = vec![MISS; span as usize + 1];
        for case in group {
            bytes[(case.key - base) as usize] = case.value as u8;
        }
        let lookup = f.create_block();
        let next = if end == plan.cases.len() {
            fallback
        } else {
            f.create_block()
        };
        let index = if base == 0 {
            arg
        } else {
            let low = f.ins(at).iconst(arg_ty, base as i64);
            f.ins(at).isub(arg, low)
        };
        let limit = f.ins(at).iconst(arg_ty, span as i64);
        let in_range = f.ins(at).icmp(IntCC::Ule, index, limit);
        if part == 0 {
            f.replace_inst(
                plan.term,
                InstData::Brif {
                    cond: in_range,
                    dests: Box::new([
                        BlockCall {
                            block: lookup,
                            args: vec![],
                        },
                        BlockCall {
                            block: next,
                            args: vec![],
                        },
                    ]),
                },
            );
        } else {
            f.ins(at).brif(in_range, lookup, &[], next, &[]);
        }

        let name = format!("{stem}.{part}");
        let symbol = f.import_data(&name);
        let tail = InsertPoint::End(lookup);
        let ptr = f.ins(tail).symbol_addr(Symbol::Data(symbol));
        let index = if arg_ty == Type::I64 {
            index
        } else {
            f.ins(tail).uext(Type::I64, index)
        };
        let addr = f.ins(tail).ptradd(ptr, index);
        let entry = f.ins(tail).load_with_flags(
            Type::I8,
            addr,
            MemoryFlags {
                notrap: true,
                ..MemoryFlags::default()
            },
        );
        let value = if plan.ty == Type::I8 {
            entry
        } else if plan.signed {
            f.ins(tail).sext(plan.ty, entry)
        } else {
            f.ins(tail).uext(plan.ty, entry)
        };
        if group.len() == bytes.len() {
            f.ins(tail).jump(join, &[value]);
        } else {
            let sentinel = f.ins(tail).iconst(Type::I8, i64::from(MISS));
            let hit = f.ins(tail).icmp(IntCC::Ne, entry, sentinel);
            f.ins(tail).brif(hit, join, &[value], next, &[]);
        }
        objects.push(DataObject {
            name,
            local: true,
            init: Some(DataInit {
                constant: true,
                align: 1,
                items: vec![DataItem::Bytes(bytes)],
            }),
            ..DataObject::default()
        });
        start = end;
        at = InsertPoint::End(next);
    }
    objects
}

fn destination(f: &mut Function, dest: Destination) -> Block {
    let block = match dest {
        Destination::Join(block) => return block,
        _ => f.create_block(),
    };
    let at = InsertPoint::End(block);
    let ret = match dest {
        Destination::Join(_) => unreachable!("join uses its original block"),
        Destination::Return(ty) => f.append_block_param(block, ty),
        Destination::StoreReturn {
            addr,
            flags,
            stored,
            returned,
        } => {
            let packed = f.append_block_param(block, Type::I8);
            let shift = f.ins(at).iconst(Type::I8, 4);
            let value = f.ins(at).ushr(packed, shift);
            let value = if stored == Type::I8 {
                value
            } else {
                f.ins(at).uext(stored, value)
            };
            f.ins(at).store_with_flags(value, addr, flags);

            let mask = f.ins(at).iconst(Type::I8, 15);
            let ret = f.ins(at).and(packed, mask);
            if returned == Type::I8 {
                ret
            } else {
                f.ins(at).uext(returned, ret)
            }
        }
    };
    f.append_inst(block, InstData::Return { args: vec![ret] });
    block
}
