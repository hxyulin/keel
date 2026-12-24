//! CFG cleanup, repeated until nothing changes:
//!
//! 1. A `brif` or `switch` on a constant, or whose targets are all the
//!    same, becomes a `jump`.
//! 2. Bypass jump-only blocks, substituting incoming arguments for their
//!    parameters. A parameter used outside the forwarding block prevents
//!    bypassing it: that definition must still dominate its external uses.
//! 3. Unreachable blocks are removed.
//! 4. A block whose only predecessor ends in a `jump` to it is merged into
//!    that predecessor: its parameters become the jump's arguments.

use crate::const_fold::constant;
use crate::scratch::Scratch;
use keel_ir::{
    BinaryOp, Block, BlockCall, Clause, DataRef, EntityRef, Function, Inst, InstData, IntCC, Type,
    ValueDef,
};

pub fn run(func: &mut Function) -> bool {
    let mut changed = false;
    loop {
        if func.blocks().nth(1).is_none()
            && func
                .entry_block()
                .and_then(|block| func.block_insts(block).last())
                .is_none_or(|&term| func.inst_data(term).branch_dests().is_empty())
        {
            return changed;
        }
        let round = crate::if_convert::fold_count_guards(func)
            | fold_branches(func)
            | skip_forwarding_blocks(func);
        let round = round | merge_blocks(func);
        if !round {
            return changed;
        }
        changed = true;
    }
}

/// Drop a now-empty countdown after its memory effects have been eliminated.
/// Subtracting one modulo the integer width always reaches zero.
pub(crate) fn fold_empty_countdowns(f: &mut Function) -> bool {
    let candidates: Vec<_> = f
        .blocks()
        .filter_map(|block| {
            let &[count] = f.block_params(block) else {
                return None;
            };
            let &[literal, step, term] = f.block_insts(block) else {
                return None;
            };
            let InstData::Iconst { imm: 1, .. } = f.inst_data(literal) else {
                return None;
            };
            let InstData::Binary {
                op: BinaryOp::Isub,
                args,
            } = f.inst_data(step)
            else {
                return None;
            };
            let InstData::Brif { cond, dests } = f.inst_data(term) else {
                return None;
            };
            let [repeat, done] = &**dests;
            let delta = f.first_result(literal);
            let next = f.first_result(step);
            (f.resolve(*cond) == count
                && args.map(|v| f.resolve(v)) == [count, delta]
                && repeat.block == block
                && repeat.args.len() == 1
                && f.resolve(repeat.args[0]) == next
                && done.block != block
                && done.args.is_empty())
            .then(|| (block, [literal, step, term], done.clone()))
        })
        .collect();
    if candidates.is_empty() {
        return false;
    }
    let mut escapes = Scratch::filled(f.num_blocks(), false);
    for (block, inst) in f.layout_insts() {
        let data = f.inst_data(inst);
        if matches!(data, InstData::InlineAsm { .. }) || crate::gcm::observes_x86_flags(data) {
            return false;
        }
        data.for_each_operand(|v| {
            let defined = match f.value_def(f.resolve(v)) {
                ValueDef::Param(b, _) => b,
                ValueDef::Result(i, _) => f.inst_block(i),
                ValueDef::Alias(_) => unreachable!("resolved operand"),
            };
            if defined != block {
                escapes[defined.index()] = true;
            }
        });
    }
    let mut changed = false;
    for (block, [literal, step, term], exit) in candidates {
        if !escapes[block.index()] {
            f.replace_inst(term, InstData::Jump { dest: exit });
            f.remove_insts(block, &[literal, step]);
            changed = true;
        }
    }
    if changed {
        skip_forwarding_blocks(f);
        remove_unreachable(f);
        crate::dce::run(f);
    }
    changed
}

/// Step 1 alone, then step 3 for the blocks it disconnected. No block is
/// bypassed or merged.
pub(crate) fn fold_tests(func: &mut Function) -> bool {
    let changed = fold_branches(func);
    if changed {
        remove_unreachable(func);
    }
    changed
}

pub(crate) fn fold_branches(func: &mut Function) -> bool {
    let mut changed = false;
    let mut blocks: Scratch<Block> = Scratch::new();
    blocks.extend(func.blocks());
    for &block in &blocks {
        let Some(&term) = func.block_insts(block).last() else {
            continue;
        };
        let taken = match func.inst_data(term) {
            InstData::Brif { cond, dests } => match constant(func, *cond) {
                Some(c) if c.is_zero() => Some(&dests[1]),
                Some(_) => Some(&dests[0]),
                None => None,
            },
            InstData::Switch { arg, dests, cases } => constant(func, *arg).map(|c| {
                let hit = cases.iter().position(|&case| c.same_bits(case));
                &dests[hit.map_or(0, |i| i + 1)]
            }),
            _ => continue,
        };
        let dests = func.inst_data(term).branch_dests();
        let taken = taken.or_else(|| {
            dests[1..]
                .iter()
                .all(|d| same_call(func, &dests[0], d))
                .then_some(&dests[0])
        });
        if let Some(dest) = taken {
            let dest = dest.clone();
            func.replace_inst(term, InstData::Jump { dest });
            changed = true;
        } else if crate::if_convert::fold_same_destination(func, term)
            || fold_comparison_switch(func, block, term)
        {
            changed = true;
        }
    }
    changed
}

/// A match on the result of a three-way comparison branches on the comparison.
fn fold_comparison_switch(func: &mut Function, block: Block, term: Inst) -> bool {
    let Some(found) = crate::instcombine::conditions::switch(func, term) else {
        return false;
    };
    let args = found.args;
    let test = |func: &mut Function, block, cond, dests| {
        let icmp = func.append_inst(block, InstData::Icmp { cond, args });
        func.set_inst_loc(icmp, func.inst_loc(term));
        let cond = func.first_result(icmp);
        let dests = Box::new(dests);
        func.append_inst(block, InstData::Brif { cond, dests });
    };
    let [less, equal, greater] = found.dests;
    let (cond, dests) = if same_call(func, &equal, &greater) {
        (found.less, [less, greater])
    } else if same_call(func, &less, &greater) {
        (IntCC::Eq, [equal, greater])
    } else if same_call(func, &less, &equal) {
        (found.less.swapped(), [greater, less])
    } else {
        let rest = func.create_block();
        test(func, rest, IntCC::Eq, [equal, greater]);
        let rest = BlockCall {
            cold: false,
            block: rest,
            args: Vec::new(),
        };
        (found.less, [less, rest])
    };
    func.remove_inst(term);
    test(func, block, cond, dests);
    true
}

/// Whether two block calls go to the same block with the same arguments.
fn same_call(func: &Function, a: &BlockCall, b: &BlockCall) -> bool {
    a.block == b.block
        && a.args.len() == b.args.len()
        && a.args
            .iter()
            .zip(&b.args)
            .all(|(&x, &y)| func.resolve(x) == func.resolve(y))
}

/// Bypass the common path of a status check when the entry's fast edge
/// supplies a constant and the other edge computes the status with a call.
pub(crate) fn thread_entry_status(f: &mut Function) -> bool {
    let Some(branch) = f
        .entry_block()
        .and_then(|entry| f.block_insts(entry).last())
        .copied()
    else {
        return false;
    };
    let InstData::Brif { dests, .. } = f.inst_data(branch) else {
        return false;
    };
    let [slow, fast] = &**dests;
    if !fast.args.is_empty() {
        return false;
    }
    let [call, slow_jump] = f.block_insts(slow.block) else {
        return false;
    };
    let [literal, fast_jump] = f.block_insts(fast.block) else {
        return false;
    };
    let InstData::Iconst { imm, .. } = *f.inst_data(*literal) else {
        return false;
    };
    let (InstData::Jump { dest: join }, InstData::Jump { dest: from_slow }) =
        (f.inst_data(*fast_jump), f.inst_data(*slow_jump))
    else {
        return false;
    };
    if !matches!(f.inst_data(*call), InstData::Call { .. })
        || join.block != from_slow.block
        || join.args.as_slice() != f.inst_results(*literal)
        || from_slow.args.as_slice() != f.inst_results(*call)
    {
        return false;
    }
    let [status] = f.block_params(join.block) else {
        return false;
    };
    let [check] = f.block_insts(join.block) else {
        return false;
    };
    let InstData::Brif { cond, dests } = f.inst_data(*check) else {
        return false;
    };
    let result = f.first_result(*literal);
    let dest = &dests[usize::from(imm == 0)];
    if f.resolve(*cond) != *status || !dest.args.is_empty() || dest.block == join.block {
        return false;
    }
    let mut uses = 0;
    for (_, inst) in f.layout_insts() {
        f.inst_data(inst).for_each_operand(|v| {
            let v = f.resolve(v);
            uses += usize::from(v == *status || v == result);
        });
    }
    if uses != 2 {
        return false;
    }
    let dest = dest.clone();
    f.replace_branch_dest_preserving_contracts(branch, 1, dest);
    remove_unreachable(f);
    true
}

/// Compose one incoming block call with a jump-only block's outgoing call.
/// Substitution is simultaneous, so permutations and repeated arguments work.
fn forwarding_target(func: &Function, incoming: &BlockCall) -> Option<BlockCall> {
    let block = incoming.block;
    match func.block_insts(block) {
        [only] => match func.inst_data(*only) {
            InstData::Jump { dest } if dest.block != block => {
                let mut target = dest.clone();
                for arg in &mut target.args {
                    *arg = func.resolve(*arg);
                    if let ValueDef::Param(def, n) = func.value_def(*arg)
                        && def == block
                    {
                        *arg = incoming.args[n as usize];
                    }
                }
                Some(target)
            }
            _ => None,
        },
        _ => None,
    }
}

pub(crate) fn skip_forwarding_blocks(func: &mut Function) -> bool {
    // Removing a forwarding block's parameters is only legal when all
    // their uses are in that block's jump. Resolve aliases before checking.
    let mut eligible = Scratch::filled(func.num_blocks(), false);
    let mut any = false;
    let mut has_params = false;
    for block in func.blocks() {
        if let [only] = func.block_insts(block)
            && let InstData::Jump { dest } = func.inst_data(*only)
            && dest.block != block
        {
            eligible[block.index()] = true;
            any = true;
            has_params |= !func.block_params(block).is_empty();
        }
    }
    if !any {
        return false;
    }
    if has_params {
        for (block, inst) in func.layout_insts() {
            func.inst_data(inst).for_each_operand(|value| {
                if let ValueDef::Param(def, _) = func.value_def(func.resolve(value))
                    && def != block
                {
                    eligible[def.index()] = false;
                }
            });
        }
    }
    let mut changed = false;
    let mut blocks: Scratch<Block> = Scratch::new();
    blocks.extend(func.blocks());
    for &block in &blocks {
        let Some(&term) = func.block_insts(block).last() else {
            continue;
        };
        for i in 0..func.inst_data(term).branch_dests().len() {
            let dest = &func.inst_data(term).branch_dests()[i];
            // A block that forwards to itself through others would loop
            // forever here; one step per round is enough.
            if dest.block == block || !eligible[dest.block.index()] {
                continue;
            }
            // No pass gives arguments to an invoke edge that has none, so a
            // module that does not use them keeps its blocks.
            let bare_invoke =
                dest.args.is_empty() && matches!(func.inst_data(term), InstData::Invoke { .. });
            if let Some(target) = forwarding_target(func, dest)
                && !(bare_invoke && !target.args.is_empty())
            {
                func.replace_branch_dest_preserving_contracts(term, i, target);
                changed = true;
            }
        }
    }
    changed
}

/// Count incoming edges during the reachability walk. A merge needs exactly
/// one, so duplicate destinations count separately.
fn remove_unreachable(func: &mut Function) -> (bool, Scratch<u32>) {
    let mut edges = Scratch::filled(func.num_blocks(), 0u32);
    let Some(entry) = func.entry_block() else {
        return (false, edges);
    };
    edges[entry.index()] = 1;
    let mut reachable = 1;
    let mut stack: Scratch<Block> = Scratch::new();
    stack.push(entry);
    while let Some(block) = stack.pop() {
        if let Some(&term) = func.block_insts(block).last() {
            for dest in func.inst_data(term).branch_dests() {
                let count = &mut edges[dest.block.index()];
                if *count == 0 {
                    stack.push(dest.block);
                    reachable += 1;
                }
                *count = count.saturating_add(1);
            }
        }
    }
    if reachable == func.blocks().count() {
        return (false, edges);
    }
    let mut dead: Scratch<Block> = Scratch::new();
    dead.extend(func.blocks().filter(|&b| edges[b.index()] == 0));
    let mut lost = Vec::new();
    for &block in &dead {
        if let Some(&first) = func.block_insts(block).first()
            && let InstData::LandingPad { clauses } = func.inst_data(first)
        {
            lost.extend(clauses.iter().filter_map(|clause| match clause {
                Clause::Catch(typeinfo) => *typeinfo,
                Clause::Cleanup => None,
            }));
        }
    }
    func.remove_blocks(&dead);
    if !lost.is_empty() {
        retire_typeids(func, lost);
    }
    (true, edges)
}

/// Keep each `eh_typeid` valid after the landing pads that caught `lost`
/// left the function. The instruction needs a pad that catches its type.
/// When the last one is gone, no remaining pad gives that type's selector,
/// so the instruction becomes a constant that no selector equals: a selector
/// is 0 for a cleanup or the 1-based table index of a caught type, and never
/// negative, because a landing pad has no filter clause.
fn retire_typeids(func: &mut Function, mut lost: Vec<DataRef>) {
    for (_, inst) in func.layout_insts() {
        if let InstData::LandingPad { clauses } = func.inst_data(inst) {
            lost.retain(|&typeinfo| !clauses.contains(&Clause::Catch(Some(typeinfo))));
        }
    }
    if lost.is_empty() {
        return;
    }
    let stranded: Vec<Inst> = func
        .layout_insts()
        .filter(|&(_, inst)| {
            matches!(func.inst_data(inst), InstData::EhTypeid { typeinfo } if lost.contains(typeinfo))
        })
        .map(|(_, inst)| inst)
        .collect();
    for inst in stranded {
        func.replace_inst(inst, InstData::iconst(Type::I32, -1));
    }
}

fn merge_blocks(func: &mut Function) -> bool {
    merge_small_blocks(func, usize::MAX)
}

/// Remove unreachable blocks, then merge chains up to the pipeline's limit.
pub(crate) fn merge_small_blocks(func: &mut Function, max_insts: usize) -> bool {
    let (mut changed, mut edges) = remove_unreachable(func);
    // Merged blocks leave the layout together at the end; until then they
    // are empty, which is all the walk below observes of them.
    let mut merged: Scratch<Block> = Scratch::new();
    // Only the absorbing predecessor acquires a new terminator. Incoming
    // counts for every surviving block stay unchanged, so earlier rejected
    // predecessors cannot become candidates. Retry pred before advancing to
    // preserve the old first-eligible-layout order without restarting a scan.
    let mut blocks: Scratch<Block> = Scratch::new();
    blocks.extend(func.blocks());
    for &pred in &blocks {
        // A block consumed from later in the snapshot has no instructions.
        while let Some(&term) = func.block_insts(pred).last() {
            let block = match func.inst_data(term) {
                InstData::Jump { dest }
                    if dest.block != pred
                        && edges[dest.block.index()] == 1
                        && Some(dest.block) != func.entry_block() =>
                {
                    dest.block
                }
                _ => break,
            };
            if func
                .block_insts(pred)
                .len()
                .saturating_add(func.block_insts(block).len())
                > max_insts
            {
                break;
            }
            for i in 0..func.block_params(block).len() {
                let param = func.block_params(block)[i];
                let arg = func.inst_data(term).branch_dests()[0].args[i];
                func.replace_all_uses(param, arg);
            }
            func.remove_inst(term);
            // This is the only deleted edge. Parameter aliases affect values,
            // not block destinations, and moving instructions preserves all
            // their outgoing edges (including edges back to pred). The removed
            // block cannot have a self-edge: its sole incoming edge was jump.
            edges[block.index()] -= 1;
            func.move_insts_to_end(block, 0, pred);
            merged.push(block);
            changed = true;
        }
    }
    func.remove_blocks(&merged);
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threading_constant_status_preserves_the_slow_call_and_live_status() {
        use keel_ir_interp::{Interpreter, Outcome, Val};

        let source = "func @run(i32, i32) -> i32 {
        block0(v0: i32, v1: i32):
            brif v0, block1, block2
        block1:
            v2 = call @slow(v1)
            jump block3(v2)
        block2:
            v3 = iconst.i32 0
            jump block3(v3)
        block3(v4: i32):
            brif v4, block4, block5
        block4:
            v5 = iconst.i32 17
            return v5
        block5:
            v6 = iconst.i32 31
            return v6
        }
        func @slow(i32) -> i32 local {
        block0(v0: i32):
            return v0
        }";
        let mut module = keel_ir::parse(source).unwrap();
        assert!(thread_entry_status(&mut module.functions[0]));
        assert!(!thread_entry_status(&mut module.functions[0]));
        keel_ir::verify_module(&module).unwrap();
        for (needs_call, status, expected) in [(0, 1, 31), (1, 0, 31), (1, 1, 17)] {
            assert_eq!(
                Interpreter::new(&module).call("run", &[Val::I32(needs_call), Val::I32(status)]),
                Outcome::Return(vec![Val::I32(expected)]),
            );
        }

        let mut observed = keel_ir::parse(&source.replace("return v6", "return v4")).unwrap();
        assert!(!thread_entry_status(&mut observed.functions[0]));
        keel_ir::verify_module(&observed).unwrap();
    }

    #[test]
    fn merging_cycle_preserves_entry_and_stops_at_the_new_self_edge() {
        let mut module = keel_ir::parse(
            "func @f() {
block0:
    jump block1
block1:
    v0 = iconst.i64 1
    jump block2
block2:
    v1 = iconst.i64 2
    jump block1
}",
        )
        .unwrap();
        keel_ir::verify_module(&module).unwrap();
        let f = &mut module.functions[0];
        let entry = f.entry_block().unwrap();
        let entry_jump = f.block_insts(entry)[0];
        let cycle = f.inst_data(entry_jump).branch_dests()[0].block;
        let first = f.block_insts(cycle)[0];
        let other = f.blocks().last().unwrap();
        let expected = vec![first, f.block_insts(other)[0], f.block_insts(other)[1]];
        assert!(merge_blocks(f));
        keel_ir::verify(f).unwrap();
        assert_eq!(f.blocks().collect::<Vec<_>>(), [entry, cycle]);
        assert_eq!(f.block_insts(entry), [entry_jump]);
        assert_eq!(f.inst_data(entry_jump).branch_dests()[0].block, cycle);
        assert_eq!(f.block_insts(cycle), expected);
        let term = *f.block_insts(cycle).last().unwrap();
        assert_eq!(f.inst_data(term).branch_dests()[0].block, cycle);
        assert!(!merge_blocks(f));
    }

    #[test]
    fn merging_snapshot_handles_both_consumed_and_already_visited_blocks() {
        // No outer cleanup round may repair an incomplete candidate walk.
        // Every layout permutation includes an earlier rejected return and/or
        // a later consumed snapshot entry. The entry's brif prevents it from
        // absorbing the chain, leaving an unchanged prefix on each old rescan.
        for order in [
            [1, 2, 3],
            [1, 3, 2],
            [2, 1, 3],
            [2, 3, 1],
            [3, 1, 2],
            [3, 2, 1],
        ] {
            let mut src = String::from(
                "func @f(i64, i8) -> i64 {\n\
                 block0(v0: i64, v1: i8):\n brif v1, block3(v0), block4(v0)\n",
            );
            for block in order {
                src.push_str(match block {
                    1 => "block1(v2: i64):\n return v2\n",
                    2 => "block2(v3: i64):\n v4 = iadd v3, v0\n jump block1(v4)\n",
                    3 => "block3(v5: i64):\n v6 = isub v5, v0\n jump block2(v6)\n",
                    _ => unreachable!(),
                });
            }
            src.push_str("block4(v7: i64):\n return v7\n}");
            let mut module = keel_ir::parse(&src).unwrap();
            keel_ir::verify_module(&module).unwrap();
            let f = &mut module.functions[0];
            let entry = f.entry_block().unwrap();
            let term = *f.block_insts(entry).last().unwrap();
            let start = f.inst_data(term).branch_dests()[0].block;
            let other = f.inst_data(term).branch_dests()[1].block;
            let middle_term = *f.block_insts(start).last().unwrap();
            let middle = f.inst_data(middle_term).branch_dests()[0].block;
            let tail_term = *f.block_insts(middle).last().unwrap();
            let tail = f.inst_data(tail_term).branch_dests()[0].block;
            let expected = vec![
                f.block_insts(start)[0],
                f.block_insts(middle)[0],
                f.block_insts(tail)[0],
            ];
            assert!(merge_blocks(f), "layout {order:?}");
            keel_ir::verify(f).unwrap();
            assert_eq!(f.blocks().collect::<Vec<_>>(), [entry, start, other]);
            assert_eq!(f.block_insts(start), expected);
            assert!(f.block_insts(middle).is_empty());
            assert!(f.block_insts(tail).is_empty());
            assert!(!merge_blocks(f), "layout {order:?} needs another walk");
        }
    }

    #[test]
    fn merging_refreshes_aliased_arguments_and_preserves_instruction_locations() {
        let mut module = keel_ir::parse(
            "func @f(i64) -> i64 {
block0(v0: i64):
    v1 = iadd v0, v0
    jump block2(v1)
block1(v2: i64):
    v3 = isub v2, v0
    return v3
block2(v4: i64):
    v5 = iadd v4, v0
    jump block1(v5)
}",
        )
        .unwrap();
        module.files.push("cfg-worklist.c".into());
        let f = &mut module.functions[0];
        let entry = f.entry_block().unwrap();
        let first = f.block_insts(entry)[0];
        let original = f.first_result(first);
        let arg = f.block_params(entry)[0];
        // Retain an actual in-memory alias; printing/reparsing loses it.
        f.replace_all_uses(original, arg);
        let jump = *f.block_insts(entry).last().unwrap();
        let middle = f.inst_data(jump).branch_dests()[0].block;
        let middle_param = f.block_params(middle)[0];
        let middle_inst = f.block_insts(middle)[0];
        let jump = *f.block_insts(middle).last().unwrap();
        let tail = f.inst_data(jump).branch_dests()[0].block;
        let tail_param = f.block_params(tail)[0];
        let tail_insts = f.block_insts(tail).to_vec();
        let expected = vec![first, middle_inst, tail_insts[0], tail_insts[1]];
        for (line, &inst) in expected.iter().enumerate() {
            f.set_inst_loc(
                inst,
                Some(keel_ir::SourceLoc {
                    file: keel_ir::SourceFile::new(0),
                    line: line as u32 + 1,
                    col: 7,
                    scope: None,
                }),
            );
        }
        let locations: Vec<_> = expected.iter().map(|&inst| f.inst_loc(inst)).collect();
        keel_ir::verify(f).unwrap();
        assert!(merge_blocks(f));
        keel_ir::verify(f).unwrap();
        assert_eq!(f.blocks().collect::<Vec<_>>(), [entry]);
        assert_eq!(f.block_insts(entry), expected);
        assert_eq!(f.resolve(original), arg);
        assert_eq!(f.resolve(middle_param), arg);
        assert_eq!(f.resolve(tail_param), f.first_result(middle_inst));
        assert_eq!(
            expected
                .iter()
                .map(|&inst| f.inst_loc(inst))
                .collect::<Vec<_>>(),
            locations
        );
        assert!(!merge_blocks(f));
        keel_ir::verify_module(&module).unwrap();
    }
}
