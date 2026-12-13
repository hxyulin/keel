//! Consume explicit direct-callee contracts, without inferring contracts from bodies.
use keel_ir::fxhash::FxHashSet;
use keel_ir::{Clause, EntityRef, Function, Inst, InstData, ValueDef};

pub fn run(func: &mut Function) -> bool {
    if !func
        .callees()
        .any(|(_, c)| c.attrs.noreturn || c.attrs.nounwind)
    {
        return false;
    }
    let mut sites = Vec::new();
    for block in func.blocks() {
        let insts = func.block_insts(block);
        for (index, &inst) in insts.iter().enumerate() {
            match func.inst_data(inst) {
                InstData::Call { func: callee, .. } if func.callee(*callee).attrs.noreturn => {
                    // Keep an existing defensive trap and its debug location.
                    if !matches!(&insts[index + 1..], [i] if matches!(func.inst_data(*i), InstData::Trap))
                    {
                        sites.push(inst);
                    }
                    // This cut already removes any later sites in the block.
                    break;
                }
                InstData::Invoke { func: callee, .. } if func.callee(*callee).attrs.nounwind => {
                    sites.push(inst);
                }
                _ => {}
            }
        }
    }
    !sites.is_empty() && apply(func, &sites)
}

fn apply(func: &mut Function, sites: &[Inst]) -> bool {
    // Two invokes can each be the last remaining catch for a live type ID.
    // Split only a conflicting batch, validating each half against the new CFG.
    if let Some(changed) = try_batch(func, sites) {
        return changed;
    }
    if sites.len() == 1 {
        return false;
    }
    let (left, right) = sites.split_at(sites.len() / 2);
    let changed = apply(func, left);
    apply(func, right) || changed
}

fn try_batch(func: &mut Function, sites: &[Inst]) -> Option<bool> {
    let mut cuts = vec![None; func.num_blocks()];
    for &inst in sites {
        if !func.is_removed(inst) {
            cuts[func.inst_block(inst).index()] = Some(inst);
        }
    }

    // Follow only the edges that survive. Record retained prefixes before
    // checking uses, which can precede their definitions in layout order.
    let mut reachable = vec![false; func.num_blocks()];
    let mut kept = vec![false; func.num_insts()];
    let mut work = vec![func.entry_block()?];
    let mut changed = false;
    while let Some(block) = work.pop() {
        if std::mem::replace(&mut reachable[block.index()], true) {
            continue;
        }
        let insts = func.block_insts(block);
        let prefix = if let Some(cut) = cuts[block.index()] {
            changed = true;
            if let InstData::Invoke {
                func: callee,
                dests,
                ..
            } = func.inst_data(cut)
                && !func.callee(*callee).attrs.noreturn
            {
                work.push(dests[0].block);
            }
            &insts[..=func.inst_index(cut)]
        } else {
            work.extend(
                func.inst_data(*insts.last()?)
                    .branch_dests()
                    .iter()
                    .map(|d| d.block),
            );
            insts
        };
        for &i in prefix {
            kept[i.index()] = true;
        }
    }
    if !changed {
        return Some(false);
    }

    let mut catches = FxHashSet::default();
    let mut typeids = Vec::new();
    for (_, inst) in func.layout_insts().filter(|(_, i)| kept[i.index()]) {
        let data = func.inst_data(inst);
        let mut valid = true;
        data.for_each_operand(|v| {
            valid &= match func.value_def(func.resolve(v)) {
                ValueDef::Result(def, _) => kept[def.index()],
                ValueDef::Param(block, _) => reachable[block.index()],
                ValueDef::Alias(_) => unreachable!(),
            };
        });
        if !valid {
            return None;
        }
        match data {
            InstData::LandingPad { clauses } => {
                for clause in clauses {
                    if let Clause::Catch(Some(symbol)) = clause {
                        catches.insert(*symbol);
                    }
                }
            }
            InstData::EhTypeid { typeinfo } => typeids.push(*typeinfo),
            _ => {}
        }
    }
    if typeids.iter().any(|id| !catches.contains(id)) {
        return None;
    }

    let dead: Vec<_> = func.blocks().filter(|b| !reachable[b.index()]).collect();
    func.remove_blocks(&dead);
    for &inst in sites {
        if !kept[inst.index()] {
            continue;
        }
        let block = func.inst_block(inst);
        let term = if let InstData::Invoke { func: callee, .. } = func.inst_data(inst) {
            let noreturn = func.callee(*callee).attrs.noreturn;
            let dest = func.lower_nounwind_invoke(inst);
            if noreturn {
                InstData::Trap
            } else {
                InstData::Jump { dest }
            }
        } else {
            let suffix = func.block_insts(block)[func.inst_index(inst) + 1..].to_vec();
            func.remove_insts(block, &suffix);
            InstData::Trap
        };
        let term = func.append_inst(block, term);
        func.set_inst_loc(term, func.inst_loc(inst));
    }
    Some(true)
}
