//! Branches, selections and comparisons on a value chosen between literals.
//!
//! `a.cmp(b) == Less` arrives as `icmp.eq (select (icmp.ult a, b), -1, (select
//! (icmp.eq a, b), 0, 1)), -1`. Evaluating it for every way in which `a` and
//! `b` can compare shows that it is `icmp.ult a, b`.
use crate::ir_match::int_const;
use crate::relation::{self, Relation};
use keel_ir::{
    BinaryOp, BlockCall, ConvertOp, Function, InsertPoint, Inst, InstData, IntCC, Type, Value,
    ValueDef,
};

const DEPTH: u32 = 6;

/// What everything else in the expression follows from.
#[derive(Clone, Copy, PartialEq)]
enum Subject {
    /// How two values compare.
    Pair([Value; 2]),
    /// Whether a value is nonzero. Its states are `FALSE` and `TRUE`.
    Truth(Value),
}
const FALSE: Relation = 1;
const TRUE: Relation = 2;

impl Subject {
    fn states(self) -> impl Iterator<Item = Relation> {
        let all = match self {
            Self::Pair(_) => relation::ANY,
            Self::Truth(_) => FALSE | TRUE,
        };
        (0..5)
            .map(|bit| 1 << bit)
            .filter(move |state| all & state != 0)
    }
}

fn data(f: &Function, value: Value) -> Option<&InstData> {
    match f.value_def(f.resolve(value)) {
        ValueDef::Result(i, 0) => Some(f.inst_data(i)),
        _ => None,
    }
}

fn scalar(f: &Function, value: Value) -> bool {
    let ty = f.value_type(value);
    ty.is_int() && ty.bytes().is_some_and(|n| n <= 8)
}

fn subject(f: &Function, value: Value, depth: u32) -> Option<Subject> {
    let depth = depth.checked_sub(1)?;
    match *data(f, value)? {
        InstData::Select { args: [cond, ..] } => {
            subject(f, cond, depth).or_else(|| Some(Subject::Truth(f.resolve(cond))))
        }
        InstData::Icmp { args, .. } => args
            .into_iter()
            .find_map(|arg| scalar(f, arg).then(|| subject(f, arg, depth)).flatten())
            .or(Some(Subject::Pair(args.map(|arg| f.resolve(arg))))),
        InstData::Binary {
            op: BinaryOp::And | BinaryOp::Or | BinaryOp::Xor,
            args: [arg, literal],
        } if int_const(f, literal).is_some() => subject(f, arg, depth),
        InstData::Convert {
            op: ConvertOp::Uext | ConvertOp::Sext | ConvertOp::Trunc,
            arg,
            ..
        } => subject(f, arg, depth),
        _ => None,
    }
}

fn sign_extended(bits: i64, ty: Type) -> Option<i64> {
    let unused = 64 - 8 * ty.bytes().filter(|&n| n <= 8)?;
    Some(bits << unused >> unused)
}

/// The value as an `iconst` immediate when `subject` is in `state`.
fn evaluate(
    f: &Function,
    value: Value,
    subject: Subject,
    state: Relation,
    depth: u32,
) -> Option<i64> {
    let depth = depth.checked_sub(1)?;
    let value = f.resolve(value);
    if let Some(literal) = int_const(f, value) {
        return Some(literal);
    }
    if subject == Subject::Truth(value) {
        return (state == FALSE).then_some(0);
    }
    let eval = |value| evaluate(f, value, subject, state, depth);
    match *data(f, value)? {
        InstData::Select { args: [cond, a, b] } => {
            let taken = truth(f, cond, subject, state, depth)?;
            eval(if taken { a } else { b })
        }
        InstData::Icmp { cond, args } => {
            let args = args.map(|arg| f.resolve(arg));
            let found = match subject {
                Subject::Pair(pair) if pair == args => state,
                Subject::Pair([a, b]) if [b, a] == args => relation::mirrored(state),
                _ => relation::of_constants(eval(args[0])?, eval(args[1])?),
            };
            Some(i64::from(relation::of(cond) & found != 0))
        }
        InstData::Binary { op, args: [a, b] } => {
            let (a, b) = (eval(a)?, eval(b)?);
            match op {
                BinaryOp::And => Some(a & b),
                BinaryOp::Or => Some(a | b),
                BinaryOp::Xor => Some(a ^ b),
                _ => None,
            }
        }
        InstData::Convert { op, ty, arg } => {
            let from = f.value_type(arg).bytes().filter(|&n| n <= 8)?;
            let bits = eval(arg)?;
            match op {
                ConvertOp::Uext => sign_extended(bits & (u64::MAX >> (64 - 8 * from)) as i64, ty),
                ConvertOp::Sext | ConvertOp::Trunc => sign_extended(bits, ty),
                _ => None,
            }
        }
        _ => None,
    }
}

fn truth(f: &Function, cond: Value, subject: Subject, state: Relation, depth: u32) -> Option<bool> {
    if subject == Subject::Truth(f.resolve(cond)) {
        return Some(state == TRUE);
    }
    Some(evaluate(f, cond, subject, state, depth)? != 0)
}

/// An equivalent test of the subject itself.
enum Test {
    Compare(IntCC, [Value; 2]),
    Nonzero(Value),
    Zero(Value),
}

fn test(f: &Function, cond: Value) -> Option<Test> {
    let found = subject(f, cond, DEPTH)?;
    if let Some(&InstData::Icmp { args, .. }) = data(f, cond)
        && found == Subject::Pair(args.map(|arg| f.resolve(arg)))
    {
        return None;
    }
    let mut holds = 0;
    for state in found.states() {
        if truth(f, cond, found, state, DEPTH)? {
            holds |= state;
        }
    }
    match found {
        Subject::Pair(args) => relation::condition(holds).map(|cond| Test::Compare(cond, args)),
        Subject::Truth(value) => match holds {
            TRUE => Some(Test::Nonzero(value)),
            FALSE => Some(Test::Zero(value)),
            _ => None,
        },
    }
}

/// Conditions this module can improve: a plain comparison already is one.
fn indirect(f: &Function, cond: Value) -> bool {
    match data(f, cond) {
        Some(InstData::Select { .. } | InstData::Convert { .. }) => true,
        Some(InstData::Binary { op, .. }) => {
            matches!(op, BinaryOp::And | BinaryOp::Or | BinaryOp::Xor)
        }
        Some(InstData::Icmp { args, .. }) => args.iter().any(|&arg| {
            matches!(
                data(f, arg),
                Some(
                    InstData::Select { .. }
                        | InstData::Convert { .. }
                        | InstData::Icmp { .. }
                        | InstData::Binary { .. }
                )
            )
        }),
        _ => false,
    }
}

/// `cond` as a direct test before `at`, and whether its meaning is inverted.
fn direct(f: &mut Function, at: Inst, cond: Value) -> Option<(Value, bool)> {
    if !scalar(f, cond) || !indirect(f, cond) {
        return None;
    }
    Some(match test(f, cond)? {
        Test::Nonzero(value) => (value, false),
        Test::Zero(value) => (value, true),
        Test::Compare(cc, args) => {
            let icmp = f.insert_inst(InsertPoint::Before(at), InstData::Icmp { cond: cc, args });
            f.set_inst_loc(icmp, f.inst_loc(at));
            (f.first_result(icmp), false)
        }
    })
}

pub(super) fn run(f: &mut Function) -> bool {
    let mut changed = false;
    for block in f.blocks().collect::<Vec<_>>() {
        for index in (0..f.block_insts(block).len()).rev() {
            let inst = f.block_insts(block)[index];
            match *f.inst_data(inst) {
                InstData::Select { args: [cond, a, b] } => {
                    if let Some((cond, inverted)) = direct(f, inst, cond) {
                        let args = if inverted { [cond, b, a] } else { [cond, a, b] };
                        *f.inst_data_mut(inst) = InstData::Select { args };
                        changed = true;
                    }
                }
                InstData::Brif { cond, .. } => {
                    if let Some((source, inverted)) = direct(f, inst, cond)
                        && let InstData::Brif { cond, dests } = f.inst_data_mut(inst)
                    {
                        *cond = source;
                        if inverted {
                            dests.swap(0, 1);
                        }
                        changed = true;
                    }
                }
                InstData::Icmp { .. } => {
                    let result = f.first_result(inst);
                    if scalar(f, result)
                        && indirect(f, result)
                        && let Some(Test::Compare(cond, args)) = test(f, result)
                    {
                        *f.inst_data_mut(inst) = InstData::Icmp { cond, args };
                        changed = true;
                    }
                }
                _ => {}
            }
        }
    }
    changed
}

/// A `switch` whose targets follow from one comparison, as that comparison:
/// the targets for less, equal and greater.
pub(crate) struct Comparison {
    pub args: [Value; 2],
    pub less: IntCC,
    pub dests: [BlockCall; 3],
}

pub(crate) fn switch(f: &Function, inst: Inst) -> Option<Comparison> {
    let InstData::Switch { arg, dests, cases } = f.inst_data(inst) else {
        return None;
    };
    if !scalar(f, *arg) {
        return None;
    }
    let found @ Subject::Pair(args) = subject(f, *arg, DEPTH)? else {
        return None;
    };
    let ty = f.value_type(*arg);
    let target = |state| {
        let value = evaluate(f, *arg, found, state, DEPTH)?;
        let hit = cases
            .iter()
            .position(|&case| sign_extended(case, ty) == Some(value));
        Some(hit.map_or(0, |i| i + 1))
    };
    [IntCC::Ult, IntCC::Slt].into_iter().find_map(|less| {
        let pick = |cond| {
            let states = relation::of(cond);
            let mut targets = (0..5)
                .map(|bit| 1 << bit)
                .filter(|s| states & s != 0)
                .map(target);
            let first = targets.next()??;
            targets
                .all(|other| other == Some(first))
                .then(|| dests[first].clone())
        };
        let dests = [pick(less)?, pick(IntCC::Eq)?, pick(less.swapped())?];
        Some(Comparison { args, less, dests })
    })
}
