//! Re-form dense switches after separate equality tests survive CFG cleanup.
use keel_ir::fxhash::FxHashSet;
use keel_ir::{
    Block, BlockCall, EntityRef, Function, Inst, InstData, IntCC, StackSlot, Type, Value, ValueDef,
};

const MIN_CASES: usize = 8;
const MAX_CASES: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Key {
    Value(Value),
    Stack(StackSlot, Type),
}

struct Test<'a> {
    key: Key,
    value: Value,
    bits: u64,
    hit: &'a BlockCall,
    miss: &'a BlockCall,
    stack_load: Option<Inst>,
    other_instructions: [Option<Inst>; 3],
}

fn definition(f: &Function, value: Value) -> Option<Inst> {
    match f.value_def(f.resolve(value)) {
        ValueDef::Result(inst, _) => Some(inst),
        _ => None,
    }
}

fn literal(f: &Function, value: Value) -> Option<(Inst, i64)> {
    let inst = definition(f, value)?;
    match *f.inst_data(inst) {
        InstData::Iconst { imm, .. } => Some((inst, imm)),
        _ => None,
    }
}

fn test(f: &Function, term: Inst) -> Option<Test<'_>> {
    let (value, constant, hit, miss, compare, literal) = match f.inst_data(term) {
        InstData::Brif { cond, dests } => {
            let compare = definition(f, *cond)?;
            let InstData::Icmp { cond, args } = *f.inst_data(compare) else {
                return None;
            };
            let (hit, miss) = match cond {
                IntCC::Eq => (&dests[0], &dests[1]),
                IntCC::Ne => (&dests[1], &dests[0]),
                _ => return None,
            };
            if let Some((literal, constant)) = literal(f, args[1]) {
                (args[0], constant, hit, miss, Some(compare), Some(literal))
            } else {
                let (literal, constant) = literal(f, args[0])?;
                (args[1], constant, hit, miss, Some(compare), Some(literal))
            }
        }
        InstData::Switch { arg, dests, cases } if cases.len() == 1 => {
            (*arg, cases[0], &dests[1], &dests[0], None, None)
        }
        _ => return None,
    };
    let value = f.resolve(value);
    let ty = f.value_type(value);
    let width = match ty {
        Type::I8 => 8,
        Type::I16 => 16,
        Type::I32 => 32,
        Type::I64 => 64,
        _ => return None,
    };
    let mut key = Key::Value(value);
    let mut load = None;
    let mut address = None;
    if let Some(inst) = definition(f, value)
        && let InstData::Load { addr, flags, .. } = *f.inst_data(inst)
        && flags.notrap
        && !flags.volatile
        && let Some(addr_inst) = definition(f, addr)
        && let InstData::StackAddr { slot } = *f.inst_data(addr_inst)
    {
        key = Key::Stack(slot, ty);
        load = Some(inst);
        address = Some(addr_inst);
    }
    Some(Test {
        key,
        value,
        bits: constant as u64 & (u64::MAX >> (64 - width)),
        hit,
        miss,
        stack_load: load,
        other_instructions: [compare, literal, address],
    })
}

fn can_bypass(f: &Function, block: Block, term: Inst, test: &Test<'_>, uses: &[u8]) -> bool {
    f.block_params(block).is_empty()
        && test
            .stack_load
            .is_none_or(|load| f.inst_block(load) == block)
        && test.hit.args.is_empty()
        && test.miss.args.is_empty()
        && f.block_insts(block).iter().all(|&inst| {
            f.inst_loc(inst).is_none()
                && (inst == term
                    || ((test.stack_load == Some(inst)
                        || test.other_instructions.contains(&Some(inst)))
                        && uses[f.first_result(inst).index()] == 1))
        })
}

/// A test on a single SSA byte. A table may bypass later tests only
/// when their definitions feed just the comparison and its hit edge.
pub(super) fn byte_case<'a>(
    f: &'a Function,
    term: Inst,
    bypass: Option<&[u8]>,
) -> Option<(Value, u8, &'a BlockCall, &'a BlockCall)> {
    let t = test(f, term)?;
    if f.value_type(t.value) != Type::I8 || !t.miss.args.is_empty() || f.inst_loc(term).is_some() {
        return None;
    }
    if let Some(uses) = bypass {
        let block = f.inst_block(term);
        if !f.block_params(block).is_empty() {
            return None;
        }
        for &inst in f.block_insts(block) {
            if inst == term {
                continue;
            }
            let [result] = f.inst_results(inst) else {
                return None;
            };
            let hit_constant = matches!(f.inst_data(inst), InstData::Iconst { .. })
                && t.hit.args.iter().any(|&arg| f.resolve(arg) == *result);
            if f.inst_loc(inst).is_some()
                || uses[result.index()] != 1
                || !(t.other_instructions[..2].contains(&Some(inst)) || hit_constant)
            {
                return None;
            }
        }
    }
    Some((t.value, t.bits as u8, t.hit, t.miss))
}

pub(super) fn count_uses(f: &Function) -> Vec<u8> {
    let mut uses = vec![0u8; f.num_values()];
    for (_, inst) in f.layout_insts() {
        f.inst_data(inst).for_each_operand(|value| {
            let count = &mut uses[f.resolve(value).index()];
            *count = count.saturating_add(1);
        });
    }
    uses
}

pub(crate) fn run(f: &mut Function) -> bool {
    if f.num_blocks() < MIN_CASES || !f.debug_vars.is_empty() {
        return false;
    }
    let mut uses = None;
    let blocks: Vec<_> = f.blocks().collect();
    let mut consumed = vec![false; f.num_blocks()];
    let mut changed = false;
    for block in blocks {
        if consumed[block.index()] {
            continue;
        }
        let Some(&term) = f.block_insts(block).last() else {
            continue;
        };
        let Some(first) = test(f, term) else {
            continue;
        };
        // Later tests can reuse the first load only if the slot still
        // contains the same value when the first branch executes.
        if let Some(load) = first.stack_load
            && (f.inst_block(load) != block
                || f.block_insts(block)[f.inst_index(load) + 1..]
                    .iter()
                    .any(|&inst| f.inst_data(inst).memory_effects().may_write()))
        {
            continue;
        }
        let mut cases = vec![first.bits as i64];
        let mut targets = vec![first.hit.clone()];
        let mut seen = FxHashSet::default();
        seen.insert(first.bits);
        let mut bypassed = Vec::new();
        let (mut min, mut max) = (first.bits, first.bits);
        let mut next = first.miss;
        while cases.len() < MAX_CASES
            && next.args.is_empty()
            && next.block != block
            && !consumed[next.block.index()]
        {
            let Some(&next_term) = f.block_insts(next.block).last() else {
                break;
            };
            let Some(candidate) = test(f, next_term) else {
                break;
            };
            if candidate.key != first.key
                || !can_bypass(
                    f,
                    next.block,
                    next_term,
                    &candidate,
                    uses.get_or_insert_with(|| count_uses(f)),
                )
                || !seen.insert(candidate.bits)
            {
                break;
            }
            let new_min = min.min(candidate.bits);
            let new_max = max.max(candidate.bits);
            if new_max - new_min >= 4096 {
                break;
            }
            (min, max) = (new_min, new_max);
            cases.push(candidate.bits as i64);
            targets.push(candidate.hit.clone());
            bypassed.push(next.block);
            next = candidate.miss;
        }
        if cases.len() < MIN_CASES || max - min >= 2 * cases.len() as u64 {
            continue;
        }
        let mut dests = vec![next.clone()];
        dests.extend(targets);
        f.replace_inst(
            term,
            InstData::Switch {
                arg: first.value,
                dests,
                cases: Box::new(cases),
            },
        );
        for block in bypassed {
            consumed[block.index()] = true;
        }
        changed = true;
    }
    // Keep the CFG and dead-code work local to functions where we bypassed
    // tests. Running both passes unconditionally can change unrelated code.
    if changed {
        crate::simplify_cfg::run(f);
        crate::dce::run(f);
    }
    changed
}
