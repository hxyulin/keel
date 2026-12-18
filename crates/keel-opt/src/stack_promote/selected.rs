//! Split an access through a choice of two stack addresses only when
//! promotion proves both fields private and initialized on every path.
use super::promote_private;
use crate::analysis::TrialGuard;
use crate::ir_match::{def, int_const, word_or_pointer};
use crate::user_lists::UserLists;
use keel_ir::{BinaryOp, Function, InsertPoint::Before, Inst, InstData as D, Value};

pub(super) fn promote(f: &mut Function) -> bool {
    if f.num_stack_slots() < 2
        || f.num_insts() > super::INST_LIMIT
        || f.attrs.preserve_memory_faults
    {
        return false;
    }
    let stack = |v| match *f.inst_data(def(f, v)?) {
        D::StackAddr { slot } => Some(slot),
        _ => None,
    };
    let choices: Vec<_> = f
        .layout_insts()
        .filter_map(|(_, i)| match *f.inst_data(i) {
            D::Select { args: [_, a, b] }
                if stack(a)? != stack(b)? && f.resolve(f.first_result(i)) == f.first_result(i) =>
            {
                Some(i)
            }
            _ => None,
        })
        .collect();
    if choices.is_empty() {
        return false;
    }
    let mut users = UserLists::new(f.num_values(), f.num_insts());
    for (_, i) in f.layout_insts() {
        f.inst_data(i)
            .for_each_operand(|v| users.push(f.resolve(v), i));
    }
    let mut trial = TrialGuard::clone_of(f);
    let mut accesses = Vec::new();
    for choice in choices {
        let D::Select { args: [cond, a, b] } = *f.inst_data(choice) else {
            unreachable!()
        };
        if !split(
            &mut trial,
            &users,
            &mut accesses,
            choice,
            cond,
            [a, b],
            true,
        ) {
            return false;
        }
    }
    // A conditional store reads the previous value on the unchosen arm.
    // Discard the entire trial if even one of these accesses stays in memory.
    // Disable pointer-word unification. It can replace a load with a
    // different load, so removal alone would no longer prove promotion.
    if accesses.is_empty()
        || !promote_private(&mut trial, None, true, false, None)
        || !accesses.iter().all(|&i| trial.is_removed(i))
    {
        return false;
    }
    trial.commit(f);
    true
}

fn split(
    f: &mut Function,
    users: &UserLists<Inst>,
    accesses: &mut Vec<Inst>,
    choice: Inst,
    cond: Value,
    arms: [Value; 2],
    allow_offset: bool,
) -> bool {
    let selected = f.first_result(choice);
    for i in users.get(selected) {
        let at = Before(i);
        let (ty, stored) = match *f.inst_data(i) {
            D::Binary {
                op: BinaryOp::Ptradd,
                args: [_, offset],
            } if allow_offset
                && int_const(f, offset).is_some()
                && f.resolve(f.first_result(i)) == f.first_result(i) =>
            {
                let bases = arms.map(|base| f.ins(at).binary(BinaryOp::Ptradd, base, offset));
                if !split(f, users, accesses, i, cond, bases, false) {
                    return false;
                }
                continue;
            }
            D::Load { ty, flags, .. }
                if !flags.volatile && f.resolve(f.first_result(i)) == f.first_result(i) =>
            {
                (ty, None)
            }
            D::Store { value, flags, addr }
                if !flags.volatile
                    && f.resolve(addr) == selected
                    && f.resolve(value) != selected =>
            {
                (f.value_type(value), Some(value))
            }
            _ => return false,
        };
        if !word_or_pointer(ty) {
            return false;
        }
        let [a, b] = arms.map(|addr| {
            let load = f.insert_inst(
                at,
                D::Load {
                    ty,
                    addr,
                    flags: Default::default(),
                },
            );
            accesses.push(load);
            f.first_result(load)
        });
        if let Some(value) = stored {
            let left = f.ins(at).select(cond, value, a);
            let right = f.ins(at).select(cond, b, value);
            accesses.push(f.ins(at).store(left, arms[0]));
            accesses.push(f.ins(at).store(right, arms[1]));
            f.remove_inst(i);
        } else {
            f.replace_inst(i, D::Select { args: [cond, a, b] });
        }
    }
    f.remove_inst(choice);
    true
}
