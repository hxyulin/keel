//! Reuse expensive symbol addresses in loops after the last code motion.
//! GCM copies most operand-free instructions to their users to shorten live
//! ranges. Thread-local addresses can require a call, and x86-64 may need a
//! GOT load for each indexed access to external data.
use crate::ir_match::{def, int_const};
use crate::{VectorTarget, analysis};
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::loops::LoopInfo;
use keel_ir::{BinaryOp, Block, Function, Inst, InstData, Symbol};

pub(crate) static LOOP_ADDRESSES: crate::ModulePass = crate::ModulePass::scoped(
    "loop-addresses",
    "compute expensive symbol addresses outside loops",
    |module, context| {
        let mut tls = FxHashSet::default();
        let mut external = FxHashSet::default();
        for data in &module.data {
            if data.thread_local {
                tls.insert(data.name.as_str());
            } else if context.target == VectorTarget::X86Sse2 && data.init.is_none() {
                external.insert(data.name.as_str());
            }
        }
        if tls.is_empty() && external.is_empty() {
            return Some(false);
        }
        let mut changed = false;
        for f in &mut module.functions {
            let hoisted = context.enabled(f) && hoist(f, &tls, &external);
            context.changed.push(hoisted);
            changed |= hoisted;
        }
        Some(changed)
    },
);

fn hoist(f: &mut Function, tls: &FxHashSet<&str>, external: &FxHashSet<&str>) -> bool {
    let has_tls = !tls.is_empty() && f.data_symbols().any(|(_, name)| tls.contains(name));
    let has_external = !external.is_empty()
        && f.num_blocks() > 1
        && !f.attrs.preserve_memory_faults
        && f.debug_loc.is_none()
        && f.debug_vars.is_empty()
        && f.data_symbols().any(|(_, name)| external.contains(name));
    if !(has_tls || has_external)
        || f.layout_insts()
            .any(|(_, i)| crate::gcm::observes_x86_flags(f.inst_data(i)))
    {
        return false;
    }
    let analysis = analysis::get(f);
    let loops = analysis.loops(f);
    let mut candidates = Vec::new();
    if has_tls {
        candidates.extend(f.layout_insts().filter_map(|(block, inst)| {
            let InstData::SymbolAddr { symbol } = *f.inst_data(inst) else {
                return None;
            };
            if !analysis.dom.is_reachable(block)
                || loops.depth(block) == 0
                || !tls.contains(f.symbol_name(symbol))
            {
                return None;
            }
            let mut dest = block;
            while loops.depth(dest) != 0 {
                dest = analysis.dom.idom(dest)?;
            }
            Some((inst, symbol, dest))
        }));
    }
    if has_external {
        indexed_externals(f, loops, external, &mut candidates);
    }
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

/// Keep one register for a base that code motion duplicated in a loop.
/// A dynamic index already needs a separate x86 base register. Restrict the
/// extra live range to innermost loops with a preheader and no calls.
fn indexed_externals(
    f: &Function,
    loops: &LoopInfo,
    external: &FxHashSet<&str>,
    candidates: &mut Vec<(Inst, Symbol, Block)>,
) {
    let mut indexed = Vec::new();
    let mut seen = FxHashSet::default();
    let mut copies = FxHashMap::default();
    'loops: for loop_ in loops.loops() {
        let Some(preheader) = loop_.preheader else {
            continue;
        };
        let depth = loops.depth(loop_.header);
        indexed.clear();
        seen.clear();
        copies.clear();
        for &block in loop_.blocks {
            if loops.depth(block) != depth {
                continue 'loops;
            }
            for &inst in f.block_insts(block) {
                let data = f.inst_data(inst);
                if data.call_args().is_some()
                    || matches!(data, InstData::InlineAsm { .. })
                    || f.inst_loc(inst).is_some()
                {
                    continue 'loops;
                }
                let InstData::Binary {
                    op: BinaryOp::Ptradd,
                    args: [base, offset],
                } = *data
                else {
                    continue;
                };
                let Some(address) = def(f, base) else {
                    continue;
                };
                let InstData::SymbolAddr { symbol } = *f.inst_data(address) else {
                    continue;
                };
                if f.inst_block(address) == block
                    && external.contains(f.symbol_name(symbol))
                    && int_const(f, offset).is_none()
                    && seen.insert(address)
                {
                    indexed.push((address, symbol));
                    *copies.entry(symbol).or_insert(0) += 1;
                }
            }
        }
        candidates.extend(indexed.iter().filter_map(|&(address, symbol)| {
            (copies[&symbol] > 1).then_some((address, symbol, preheader))
        }));
    }
}
