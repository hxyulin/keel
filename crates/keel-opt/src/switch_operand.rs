//! Read a switch's operand in its cases instead of a second copy of it.
//!
//! An interpreter passes each opcode to its dispatch block twice: widened to
//! index the jump table, and in the opcode's own type for the few handlers
//! that read it. The second parameter then lives across every handler and
//! every dispatch writes it. A handler reached by one case knows its value,
//! and any other can narrow the operand on entry, so the parameter can go.

use crate::analysis::Analysis;
use crate::incoming_edges::{IncomingEdges, prune_params};
use crate::ir_edit::substitute_inputs;
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{
    Block, BlockCall, ConvertOp, Function, InsertPoint, Inst, InstData, Type, Value, ValueDef,
};

pub(crate) static SWITCH_OPERAND: crate::BuiltinPass = crate::BuiltinPass::new(
    "switch-operand",
    "replace a second copy of a switch's operand with each case's value",
    |f, _| run(f),
);

/// Smaller switches rarely repeat their dispatch.
const MIN_CASES: usize = 8;
/// The most blocks that receive the value from several handlers.
const MAX_JOINS: usize = 16;

fn run(f: &mut Function) -> bool {
    if !f.debug_vars.is_empty() {
        return false;
    }
    let mut changed = false;
    for block in f.blocks().skip(1).collect::<Vec<_>>() {
        if let Some(operand) = operand_param(f, block) {
            changed |= drop_copies(f, block, operand);
        }
    }
    changed
}

fn drop_copies(f: &mut Function, block: Block, operand: usize) -> bool {
    let analysis = crate::analysis::get(f);
    if !analysis.dom.is_reachable(block) {
        return false;
    }
    let incoming = IncomingEdges::new(f, |_| {});
    let edges = incoming.get(block);
    let mut changed = false;
    prune_params(f, block, edges, |f, index, param| {
        // One edit can split edges, which outdates the analysis.
        let drop = !changed
            && index != operand
            && f.resolve(param) == param
            && copies_operand(f, block, edges, operand, index)
            && replace_uses(f, &analysis, block, operand, param, &operand_uses(f, param));
        changed |= drop;
        drop
    })
}

/// The parameter a large enough switch ending `block` branches on.
fn operand_param(f: &Function, block: Block) -> Option<usize> {
    let &term = f.block_insts(block).last()?;
    let InstData::Switch { arg, cases, .. } = f.inst_data(term) else {
        return None;
    };
    let ValueDef::Param(home, index) = f.value_def(f.resolve(*arg)) else {
        return None;
    };
    (home == block && cases.len() >= MIN_CASES && f.block_params(block).len() > 1)
        .then_some(index as usize)
}

fn bits(ty: Type) -> Option<u32> {
    matches!(ty, Type::I8 | Type::I16 | Type::I32 | Type::I64)
        .then(|| ty.bytes())?
        .map(|n| n * 8)
}

/// Whether every edge passes the low bits of parameter `operand` as `index`.
fn copies_operand(
    f: &Function,
    block: Block,
    edges: &[(Inst, usize)],
    operand: usize,
    index: usize,
) -> bool {
    let params = f.block_params(block);
    let (wide, narrow) = (params[operand], params[index]);
    let (Some(from), Some(to)) = (bits(f.value_type(wide)), bits(f.value_type(narrow))) else {
        return false;
    };
    to <= from
        && edges.iter().all(|&(branch, edge)| {
            let args = &f.inst_data(branch).branch_dests()[edge].args;
            let (a, b) = (f.resolve(args[operand]), f.resolve(args[index]));
            (a, b) == (wide, narrow) || a == b || same_low_bits(f, a, b)
        })
}

fn same_low_bits(f: &Function, wide: Value, narrow: Value) -> bool {
    let convert = |value| match f.value_def(value) {
        ValueDef::Result(inst, 0) => match *f.inst_data(inst) {
            InstData::Convert { op, arg, .. } => Some((op, f.resolve(arg))),
            _ => None,
        },
        _ => None,
    };
    if convert(narrow) == Some((ConvertOp::Trunc, wide)) {
        return true;
    }
    // Extending one value the same way gives the same low bits.
    convert(wide).is_some_and(|(op, source)| {
        matches!(op, ConvertOp::Uext | ConvertOp::Sext)
            && (source == narrow || convert(narrow) == Some((op, source)))
    })
}

fn operand_uses(f: &Function, value: Value) -> Vec<Inst> {
    f.layout_insts()
        .map(|(_, inst)| inst)
        .filter(|&inst| {
            let mut found = false;
            f.inst_data(inst)
                .for_each_operand(|v| found |= f.resolve(v) == value);
            found
        })
        .collect()
}

/// The blocks between the switch and the uses of a removed parameter.
struct Region {
    /// Entered only by the switch, so the value is known on entry.
    cases: Vec<Block>,
    /// Blocks where several paths meet.
    joins: Vec<Block>,
}

impl Region {
    fn find(f: &Function, analysis: &Analysis, block: Block, uses: &[Inst]) -> Option<Self> {
        let mut region = Self {
            cases: Vec::new(),
            joins: Vec::new(),
        };
        let mut seen = FxHashSet::default();
        let mut work: Vec<Block> = uses.iter().map(|&inst| f.inst_block(inst)).collect();
        while let Some(next) = work.pop() {
            // The dispatch block itself has no copy to read. A path around
            // the switch would have come from an unreachable block.
            if next == block || !analysis.dom.is_reachable(next) {
                return None;
            }
            if !seen.insert(next) {
                continue;
            }
            let preds = analysis.cfg.preds(next);
            if preds.iter().all(|&pred| pred == block) {
                region.cases.push(next);
                continue;
            }
            if preds.iter().any(|&pred| pred != preds[0]) {
                if region.joins.len() == MAX_JOINS
                    || !preds.iter().all(|&pred| takes_arguments(f, pred))
                {
                    return None;
                }
                region.joins.push(next);
            }
            work.extend(preds.iter().filter(|&&pred| pred != block));
        }
        Some(region)
    }
}

fn takes_arguments(f: &Function, block: Block) -> bool {
    f.block_insts(block).last().is_some_and(|&term| {
        matches!(
            f.inst_data(term),
            InstData::Jump { .. } | InstData::Brif { .. } | InstData::Switch { .. }
        )
    })
}

/// Give each case that leads to a use of `param` its own copy of the value,
/// and pass it on where cases meet.
fn replace_uses(
    f: &mut Function,
    analysis: &Analysis,
    block: Block,
    operand: usize,
    param: Value,
    uses: &[Inst],
) -> bool {
    let Some(region) = Region::find(f, analysis, block, uses) else {
        return false;
    };
    let wide = f.block_params(block)[operand];
    let ty = f.value_type(param);
    let mut values = FxHashMap::default();
    for &case in &region.cases {
        let value = match case_value(f, block, case, wide, ty) {
            Some(data) => {
                let inst = f.insert_inst(InsertPoint::Before(f.block_insts(case)[0]), data);
                f.first_result(inst)
            }
            None => wide,
        };
        values.insert(case, value);
    }
    for &join in &region.joins {
        values.insert(join, f.append_block_param(join, ty));
    }
    // Other blocks between have one predecessor each.
    let value_in = |mut at: Block| loop {
        if let Some(&value) = values.get(&at) {
            return value;
        }
        at = analysis.cfg.preds(at)[0];
    };
    for &join in &region.joins {
        let mut preds = analysis.cfg.preds(join).to_vec();
        preds.sort_unstable();
        preds.dedup();
        for pred in preds {
            if pred == block {
                enter_join(f, block, join, wide, ty);
                continue;
            }
            let value = value_in(pred);
            let term = *f.block_insts(pred).last().expect("a branch ends the block");
            for dest in f.inst_data_mut(term).branch_dests_mut() {
                if dest.block == join {
                    dest.args.push(value);
                }
            }
        }
    }
    for &inst in uses {
        let value = value_in(f.inst_block(inst));
        substitute_inputs(f, inst, &[(param, value)]);
    }
    true
}

/// Compute the value on the switch's edges to `join`, in blocks of their own.
fn enter_join(f: &mut Function, block: Block, join: Block, wide: Value, ty: Type) {
    let term = *f
        .block_insts(block)
        .last()
        .expect("a switch ends the block");
    for edge in 0..f.inst_data(term).branch_dests().len() {
        if f.inst_data(term).branch_dests()[edge].block != join {
            continue;
        }
        let split = f.create_block();
        let dest = &mut f.inst_data_mut(term).branch_dests_mut()[edge];
        let cold = dest.cold;
        let mut onward = std::mem::replace(
            dest,
            BlockCall {
                cold,
                block: split,
                args: Vec::new(),
            },
        );
        onward
            .args
            .push(match case_value(f, block, split, wide, ty) {
                Some(data) => {
                    let inst = f.append_inst(split, data);
                    f.first_result(inst)
                }
                None => wide,
            });
        f.append_inst(split, InstData::Jump { dest: onward });
    }
}

/// The instruction computing the operand's low bits on entry to `case`, or
/// `None` when the operand itself has the right type.
fn case_value(f: &Function, block: Block, case: Block, wide: Value, ty: Type) -> Option<InstData> {
    let term = *f
        .block_insts(block)
        .last()
        .expect("a switch ends the block");
    let InstData::Switch { cases, dests, .. } = f.inst_data(term) else {
        unreachable!("the block still ends in its switch");
    };
    let mut keys = cases
        .iter()
        .zip(&dests[1..])
        .filter(|(_, dest)| dest.block == case);
    if let (Some((&key, _)), None) = (keys.next(), keys.next())
        && dests[0].block != case
    {
        let shift = 64 - bits(ty).expect("copies are integers");
        return Some(InstData::Iconst {
            ty,
            imm: key << shift >> shift,
        });
    }
    (ty != f.value_type(wide)).then_some(InstData::Convert {
        op: ConvertOp::Trunc,
        ty,
        arg: wide,
    })
}
