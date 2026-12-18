//! Peel a loop's first tag test when every continuing path sets the tag
//! or preserves it after a successful test.
use super::thread;
use crate::analysis::Analysis;
use crate::incoming_edges::IncomingEdges;
use crate::ir_match::{def, guard_integer, int_const};
use keel_ir::{Block, Function, InsertPoint, Inst, InstData as D, IntCC, Type, Value, ValueDef};

struct Peel {
    entry: Inst,
    edge: usize,
    guard: Option<usize>,
    tag: Value,
}

fn candidate(
    f: &Function,
    analysis: &Analysis,
    incoming: &IncomingEdges,
    header: Block,
    test: Block,
) -> Option<Peel> {
    let (cfg, dom) = (&analysis.cfg, &analysis.dom);
    let guard = if header == test {
        None
    } else {
        if cfg.preds(test) != [header] || !f.block_params(test).is_empty() {
            return None;
        }
        let D::Brif { dests, .. } = f.inst_data(*f.block_insts(header).last()?) else {
            return None;
        };
        if dests[0].block == dests[1].block {
            return None;
        }
        Some(dests.iter().position(|d| d.block == test)?)
    };
    let D::Brif { cond, dests } = f.inst_data(*f.block_insts(test).last()?) else {
        return None;
    };
    let tag = match def(f, *cond).map(|i| f.inst_data(i)) {
        Some(D::Icmp {
            cond: IntCC::Eq,
            args: [tag, one],
        }) if int_const(f, *one) == Some(1) => f.resolve(*tag),
        None => f.resolve(*cond),
        _ => return None,
    };
    let ValueDef::Param(owner, index) = f.value_def(tag) else {
        return None;
    };
    let hot = dests[0].block;
    if owner != header
        || f.value_type(tag) != Type::I8
        || hot == dests[1].block
        || hot == header
        || cfg.preds(hot) != [test]
        || !dom.dominates(header, hot)
    {
        return None;
    }
    let mut entry = None;
    let mut set = false;
    let mut check = |pred: Block, arg: Value| {
        if int_const(f, arg) == Some(1) {
            set = true;
            return true;
        }
        // Only the true arm can forward the old tag. It cannot do so on
        // the first iteration, when the tag is zero.
        f.resolve(arg) == tag && dom.dominates(hot, pred)
    };
    for &(source, edge) in incoming.get(header) {
        let pred = f.inst_block(source);
        let arg = f.resolve(f.inst_data(source).branch_dests()[edge].args[index as usize]);
        if !dom.dominates(header, pred) {
            if entry.is_some()
                || int_const(f, arg) != Some(0)
                || !matches!(f.inst_data(source), D::Brif { .. } | D::Jump { .. })
            {
                return None;
            }
            entry = Some((source, edge));
        } else if let ValueDef::Param(latch, n) = f.value_def(arg)
            && latch == pred
            && pred != header
        {
            // Rotation may merge several latches into a single block.
            for &(i, k) in incoming.get(latch) {
                if !check(
                    f.inst_block(i),
                    f.inst_data(i).branch_dests()[k].args[n as usize],
                ) {
                    return None;
                }
            }
        } else if !check(pred, arg) {
            return None;
        }
    }
    let (entry, edge) = entry?;
    set.then_some(Peel {
        entry,
        edge,
        guard,
        tag,
    })
}

pub(crate) fn peel_loop_tag(f: &mut Function) -> bool {
    if f.num_insts() > 8192
        || f.attrs.optnone
        || f.attrs.interrupt
        || f.attrs.naked
        || crate::loop_ir::has_debug(f)
        || !f.blocks().any(|b| {
            f.block_params(b)
                .iter()
                .any(|&p| f.value_type(p) == Type::I8)
        })
    {
        return false;
    }
    let analysis = crate::analysis::get(f);
    let loops = analysis.loops(f);
    if analysis.dom.rpo().len() != f.blocks().count() || loops.loops().next().is_none() {
        return false;
    }
    let incoming = IncomingEdges::new(f, |_| {});
    let copyable = |block| {
        let insts = f.block_insts(block);
        insts.len() <= 12
            && insts.iter().all(|&i| {
                let d = f.inst_data(i);
                guard_integer(d)
                    || d.is_lifetime_marker()
                    || matches!(d, D::StackAddr { .. } | D::Brif { .. })
                    || matches!(d, D::Load { flags, .. } if !flags.volatile)
            })
    };
    let Some(Peel {
        entry,
        edge,
        guard,
        tag,
    }) = loops.loops().find_map(|lp| {
        let h = lp.header;
        if Some(h) == f.entry_block() || !copyable(h) {
            return None;
        }
        std::iter::once(h)
            .chain(analysis.cfg.succs(h).iter().copied())
            .filter(|&test| copyable(test))
            .find_map(|test| candidate(f, &analysis, &incoming, h, test))
    })
    else {
        return false;
    };
    // A lifetime marker must retain a direct stack_addr operand, which
    // cannot be replaced by a parameter at a merge after the copy.
    if f.layout_insts().any(|(block, inst)| {
        let data = f.inst_data(inst);
        f.inst_loc(inst).is_some()
            || matches!(data, D::Invoke { .. } | D::InlineAsm { .. })
            || crate::gcm::observes_x86_flags(data)
            || matches!(data, D::Intrinsic { args, .. } if data.is_lifetime_marker()
                && def(f, args[0]).is_none_or(|addr| f.inst_block(addr) != block))
    }) {
        return false;
    }
    // Copy any range guard with both exits intact, then the test with
    // only its false arm. Threading repairs live values at both joins.
    let mut trial = crate::analysis::TrialGuard::clone_of(f);
    let (source, edge) = if let Some(next) = guard {
        let Some(copy) = thread::peel(&mut trial, entry, edge, None) else {
            return false;
        };
        (*trial.block_insts(copy).last().expect("copied guard"), next)
    } else {
        (entry, edge)
    };
    if thread::peel(&mut trial, source, edge, Some(1)).is_none() {
        return false;
    }
    let one = trial.ins(InsertPoint::Before(entry)).iconst(Type::I8, 1);
    trial.replace_all_uses(tag, one);
    crate::phi_simplify::run(&mut trial);
    crate::const_fold::run(&mut trial);
    crate::simplify_cfg::run(&mut trial);
    crate::dce::run(&mut trial);
    // Peeling separates the entry and backedge bounds at a rotated header.
    crate::range_checks::fold_guarded_casts(&mut trial);
    trial.commit(f);
    true
}
