//! Compute thread-local addresses outside loops, after the last code motion.
//! GCM copies every operand-free instruction to its users, because most cost
//! an instruction or two. A thread-local address can be a call.
use crate::analysis;
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{Function, Inst, InstData, Symbol};

pub(crate) static LOOP_ADDRESSES: crate::ModulePass = crate::ModulePass::scoped(
    "loop-addresses",
    "compute thread-local addresses outside loops",
    |module, context| {
        let names: FxHashSet<_> = module
            .data
            .iter()
            .filter(|d| d.thread_local)
            .map(|d| d.name.as_str())
            .collect();
        if names.is_empty() {
            return Some(false);
        }
        let mut changed = false;
        for f in &mut module.functions {
            let hoisted = context.enabled(f) && hoist(f, &names);
            context.changed.push(hoisted);
            changed |= hoisted;
        }
        Some(changed)
    },
);

fn hoist(f: &mut Function, names: &FxHashSet<&str>) -> bool {
    if !f.data_symbols().any(|(_, name)| names.contains(name))
        || f.layout_insts()
            .any(|(_, i)| crate::gcm::observes_x86_flags(f.inst_data(i)))
    {
        return false;
    }
    let analysis = analysis::get(f);
    let loops = analysis.loops(f);
    let candidates: Vec<(Inst, Symbol, _)> = f
        .layout_insts()
        .filter_map(|(block, inst)| {
            let InstData::SymbolAddr { symbol } = *f.inst_data(inst) else {
                return None;
            };
            if !analysis.dom.is_reachable(block)
                || loops.depth(block) == 0
                || !names.contains(f.symbol_name(symbol))
            {
                return None;
            }
            let mut dest = block;
            while loops.depth(dest) != 0 {
                dest = analysis.dom.idom(dest)?;
            }
            Some((inst, symbol, dest))
        })
        .collect();
    let mut addresses = FxHashMap::default();
    for &(inst, symbol, dest) in &candidates {
        let address = f.first_result(inst);
        if let Some(&first) = addresses.get(&(symbol, dest)) {
            f.replace_all_uses(address, first);
            f.remove_inst(inst);
            continue;
        }
        let terminator = *f.block_insts(dest).last().expect("a terminated block");
        let at = crate::gcm::before_branch(f, terminator);
        f.move_inst(inst, at);
        addresses.insert((symbol, dest), address);
    }
    !candidates.is_empty()
}
