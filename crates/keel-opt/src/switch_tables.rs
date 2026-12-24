//! Replace switches and byte comparisons that pick constants with table loads.

use keel_ir::{
    Block, BlockCall, DataInit, DataItem, DataObject, Function, InsertPoint, Inst, InstData, IntCC,
    MemoryFlags, Module, Symbol, Type, Value, ValueDef,
};

use crate::ModuleContext;
use keel_ir::fxhash::FxHashSet;
use std::cell::LazyCell;

const MIN_CASES: usize = 5;
/// The largest table, and the largest one that may be sparse.
const MAX_ENTRIES: usize = 512;
const MAX_SPARSE: usize = 64;

pub(crate) static SWITCH_TABLES: crate::ModulePass = crate::ModulePass::scoped(
    "switch-tables",
    "replace switches and byte comparisons that pick constants with table loads",
    |module, context| {
        if context.target == crate::VectorTarget::Portable {
            return Some(false);
        }
        Some(run(module, context))
    },
);

#[derive(Clone, PartialEq)]
enum Constant {
    /// The low bits of an integer, sign-extended, or of a float.
    Bits(i64),
    /// The address of a data object this module defines.
    Address(String),
}

/// Where an edge leads past its block of constants.
#[derive(Clone, Copy, PartialEq)]
enum Target {
    Join(Block),
    Return,
}

struct Plan {
    term: Inst,
    arg: Value,
    miss: BlockCall,
    /// A hole in a byte table resumes the unconverted tail of the chain.
    check_holes: bool,
    target: Target,
    /// The values each case passes on; the table gives number `picked`.
    args: Vec<Value>,
    picked: usize,
    base: i64,
    entries: Vec<Constant>,
}

fn constant(f: &Function, value: Value) -> Option<Constant> {
    let ValueDef::Result(inst, _) = f.value_def(f.resolve(value)) else {
        return None;
    };
    match *f.inst_data(inst) {
        InstData::Iconst { ty, imm } if ty != Type::I128 => {
            let unused = 64 - 8 * ty.bytes()?;
            Some(Constant::Bits(imm << unused >> unused))
        }
        InstData::Fconst {
            ty: Type::F32 | Type::F64,
            bits,
        } => Some(Constant::Bits(bits as i64)),
        InstData::SymbolAddr {
            symbol: symbol @ Symbol::Data(_),
        } => Some(Constant::Address(f.symbol_name(symbol).to_owned())),
        _ => None,
    }
}

/// The target of `edge` and what it passes on, looking through a block that
/// only makes constants.
fn follow(f: &Function, edge: &BlockCall) -> Option<(Target, Vec<Value>)> {
    if !edge.args.is_empty() {
        return Some((Target::Join(edge.block), edge.args.clone()));
    }
    let (&term, body) = f.block_insts(edge.block).split_last()?;
    let makes_constant = |&i: &Inst| matches!(f.inst_results(i), [v] if constant(f, *v).is_some());
    if body.len() > 3 || !body.iter().all(makes_constant) {
        return None;
    }
    match f.inst_data(term) {
        InstData::Jump { dest } => Some((Target::Join(dest.block), dest.args.clone())),
        InstData::Return { args } => Some((Target::Return, args.clone())),
        _ => None,
    }
}

fn plan(f: &Function, term: Inst) -> Option<Plan> {
    let InstData::Switch { arg, cases, dests } = f.inst_data(term) else {
        return None;
    };
    if cases.len() < MIN_CASES {
        return None;
    }
    // The keys wrap around in their type, so a run may cross zero.
    let unused = 64u32.checked_sub(8 * f.value_type(f.resolve(*arg)).bytes()?)?;
    let keys = || cases.iter().map(|&key| key << unused >> unused);
    let offset = |base: i64| move |key: i64| (key.wrapping_sub(base) as u64) << unused >> unused;
    let lowest = [keys().min()?, keys().min_by_key(|&key| key as u64)?];
    let last = |base: i64| keys().map(offset(base)).max();
    let base = *lowest.iter().min_by_key(|&&base| last(base))?;
    let entries = usize::try_from(last(base)?).ok()?.checked_add(1)?;
    if entries > MAX_ENTRIES || entries > MAX_SPARSE.max(3 * cases.len()) {
        return None;
    }
    let (target, args) = follow(f, &dests[1])?;
    let others = dests[2..]
        .iter()
        .map(|dest| follow(f, dest).filter(|(t, a)| *t == target && a.len() == args.len()))
        .collect::<Option<Vec<_>>>()?;
    let differs = |i: usize, other: &[Value]| f.resolve(other[i]) != f.resolve(args[i]);
    // A value that all cases pass on is available at the switch: their
    // different blocks cannot all be dominated by one of them.
    let picked = (0..args.len()).find(|&i| others.iter().any(|(_, a)| differs(i, a)))?;
    let same = |i: usize, other: &[Value]| {
        !differs(i, other)
            || constant(f, args[i]).is_some() && constant(f, args[i]) == constant(f, other[i])
    };
    let fits = |other: &[Value]| (0..args.len()).all(|i| i == picked || same(i, other));
    if !others.iter().all(|(_, a)| fits(a)) {
        return None;
    }
    let miss = follow(f, &dests[0])
        .filter(|(t, a)| *t == target && a.len() == args.len() && fits(a))
        .and_then(|(_, a)| constant(f, a[picked]));
    let mut table = vec![miss; entries];
    let values = std::iter::once(&args).chain(others.iter().map(|(_, a)| a));
    for (key, values) in keys().zip(values) {
        table[offset(base)(key) as usize] = Some(constant(f, values[picked])?);
    }
    let table = table.into_iter().collect::<Option<Vec<_>>>()?;
    table
        .iter()
        .any(|entry| *entry != table[0])
        .then_some(Plan {
            term,
            arg: *arg,
            miss: dests[0].clone(),
            check_holes: false,
            target,
            args,
            picked,
            base,
            entries: table,
        })
}

/// A code and up to two constant payloads passed to a shared join.
fn byte_arm(f: &Function, hit: &BlockCall) -> Option<(Target, Vec<Value>, [i64; 3])> {
    let (target, args) = follow(f, hit)?;
    if !matches!(target, Target::Join(_)) || !(1..=3).contains(&args.len()) {
        return None;
    }
    let mut fields = [0; 3];
    for (i, &arg) in args.iter().enumerate() {
        let ty = f.value_type(f.resolve(arg));
        if !ty.is_int() || ty == Type::I128 {
            return None;
        }
        fields[i] = crate::ir_match::int_const(f, arg)?;
    }
    Some((target, args, fields))
}

/// Keep the original miss path for both out-of-range keys and holes.
/// This also lets a final arm carry a value computed at runtime.
fn byte_chain(
    f: &Function,
    term: Inst,
    uses: &mut Option<Vec<u8>>,
    consumed: &mut FxHashSet<Block>,
) -> Option<Plan> {
    use crate::dense_switch::{byte_case, count_uses};
    const MIN_TESTS: usize = 6;
    const MAX_TESTS: usize = 32;
    if f.num_blocks() < MIN_TESTS
        || !matches!(f.inst_data(term), InstData::Brif { .. })
        || consumed.contains(&f.inst_block(term))
    {
        return None;
    }
    let (arg, first, hit, mut miss) = byte_case(f, term, None)?;
    let (target, args, fields) = byte_arm(f, hit)?;
    let mut cases = vec![(f.inst_block(term), first, fields)];
    let mut picked = None;
    while cases.len() < MAX_TESTS && !consumed.contains(&miss.block) {
        let &branch = f.block_insts(miss.block).last()?;
        let Some((input, key, hit, next)) =
            byte_case(f, branch, Some(uses.get_or_insert_with(|| count_uses(f))))
        else {
            break;
        };
        if input != arg || cases.iter().any(|&(_, k, _)| k == key) {
            break;
        }
        let Some((join, _, row)) = byte_arm(f, hit) else {
            break;
        };
        if join != target {
            break;
        }
        let column = picked.or_else(|| (0..args.len()).find(|&i| row[i] != fields[i]));
        if (0..args.len()).any(|i| Some(i) != column && row[i] != fields[i]) {
            break;
        }
        picked = column;
        cases.push((miss.block, key, row));
        miss = next;
    }
    let picked = picked?;
    // Index directly with the byte. Bound the padding to keep the table
    // comparable in size to the tests and constant moves it replaces.
    let len = usize::from(cases.iter().map(|&(_, k, _)| k).max()?) + 1;
    if cases.len() < MIN_TESTS || len > 20 * cases.len() {
        return None;
    }
    let mut entries = vec![Constant::Bits(-1); len];
    for &(_, key, row) in &cases {
        // All codes fit in a signed byte and leave -1 available for holes.
        if !(0..=127).contains(&row[picked]) {
            return None;
        }
        entries[usize::from(key)] = Constant::Bits(row[picked]);
    }
    consumed.extend(cases.iter().map(|&(b, _, _)| b));
    Some(Plan {
        term,
        arg,
        miss: miss.clone(),
        check_holes: true,
        target,
        args,
        picked,
        base: 0,
        entries,
    })
}

fn run(module: &mut Module, context: &mut ModuleContext<'_>) -> bool {
    context.changed.resize(module.functions.len(), false);
    let mut tables: Vec<DataObject> = Vec::new();
    let mut serial = 0;
    let mut plans: Vec<(usize, Vec<Plan>)> = Vec::new();
    for (index, f) in module.functions.iter().enumerate() {
        if !context.enabled(f)
            || f.attrs.optnone
            || f.attrs.naked
            || f.attrs.interrupt
            || f.debug_loc.is_some()
            || !f.debug_vars.is_empty()
        {
            continue;
        }
        let mut uses = None;
        let mut consumed = FxHashSet::default();
        let found: Vec<_> = f
            .blocks()
            .filter_map(|b| {
                let term = *f.block_insts(b).last()?;
                plan(f, term).or_else(|| byte_chain(f, term, &mut uses, &mut consumed))
            })
            .collect();
        if !found.is_empty() {
            plans.push((index, found));
        }
    }
    let data = LazyCell::new(|| {
        let local = module.data.iter().filter(|data| !data.thread_local);
        local
            .map(|data| data.name.as_str())
            .collect::<FxHashSet<_>>()
    });
    let local = |entry: &Constant| match entry {
        Constant::Bits(_) => true,
        Constant::Address(name) => data.contains(name.as_str()),
    };
    for (_, plans) in &mut plans {
        plans.retain(|plan| plan.entries.iter().all(local));
    }
    for (index, plans) in plans {
        let mut changed = false;
        for plan in plans {
            let (ty, init) = table(
                module.functions[index].value_type(plan.args[plan.picked]),
                &plan,
            );
            // Inlining repeats a switch.
            let known = tables.iter().find(|t| t.init.as_ref() == Some(&init));
            let name = match known {
                Some(table) => table.name.clone(),
                None => loop {
                    let name = format!(".Lkeel.switch.table.{serial}");
                    serial += 1;
                    if !module.has_symbol(&name) {
                        tables.push(DataObject {
                            name: name.clone(),
                            local: true,
                            init: Some(init),
                            ..DataObject::default()
                        });
                        break name;
                    }
                },
            };
            apply(&mut module.functions[index], plan, ty, &name);
            changed = true;
        }
        if changed {
            let f = &mut module.functions[index];
            crate::simplify_cfg::run(f);
            crate::dce::run(f);
            context.changed[index] = true;
        }
    }
    module.data.extend(tables.iter().cloned());
    !tables.is_empty()
}

/// The narrowest table of the entries and the type to load.
fn table(ty: Type, plan: &Plan) -> (Type, DataInit) {
    let fits = |ty: &Type| {
        let unused = 64 - 8 * ty.bytes().unwrap();
        plan.entries.iter().all(|entry| match entry {
            Constant::Bits(v) => v << unused >> unused == *v,
            Constant::Address(_) => false,
        })
    };
    let (load, stored) = match ty {
        Type::Ptr | Type::I8 => (ty, ty),
        Type::F32 => (ty, Type::I32),
        Type::F64 => (ty, Type::I64),
        _ => {
            let narrow = [Type::I8, Type::I16, Type::I32].into_iter().find(fits);
            let narrow = narrow.unwrap_or(Type::I64);
            (narrow, narrow)
        }
    };
    let items = plan.entries.iter().map(|entry| match entry {
        Constant::Bits(value) if ty == Type::Ptr => DataItem::Int {
            ty: Type::I64,
            value: *value,
        },
        Constant::Bits(value) => DataItem::Int {
            ty: stored,
            value: *value,
        },
        Constant::Address(symbol) => DataItem::Ptr {
            symbol: symbol.clone(),
            addend: 0,
        },
    });
    let init = DataInit {
        constant: true,
        align: load.bytes().unwrap_or(8),
        items: items.collect(),
    };
    (load, init)
}

fn apply(f: &mut Function, mut plan: Plan, load: Type, name: &str) {
    let arg = plan.arg;
    let arg_ty = f.value_type(f.resolve(arg));
    let at = InsertPoint::Before(plan.term);
    let index = if plan.base == 0 {
        arg
    } else {
        let base = f.ins(at).iconst(arg_ty, plan.base);
        f.ins(at).isub(arg, base)
    };
    let last = f.ins(at).iconst(arg_ty, plan.entries.len() as i64 - 1);
    let in_range = f.ins(at).icmp(IntCC::Ule, index, last);
    let lookup = f.create_block();
    let tail = InsertPoint::End(lookup);
    let symbol = f.import_data(name);
    let table = f.ins(tail).symbol_addr(Symbol::Data(symbol));
    let mut offset = index;
    if arg_ty != Type::I64 {
        offset = f.ins(tail).uext(Type::I64, offset);
    }
    let size = load.bytes().unwrap_or(8);
    if size > 1 {
        let shift = f.ins(tail).iconst(Type::I64, size.trailing_zeros().into());
        offset = f.ins(tail).shl(offset, shift);
    }
    let addr = f.ins(tail).ptradd(table, offset);
    let flags = MemoryFlags {
        notrap: true,
        align: size,
        ..MemoryFlags::default()
    };
    let ty = f.value_type(plan.args[plan.picked]);
    let entry = f.ins(tail).load_with_flags(load, addr, flags);
    let mut value = entry;
    if load != ty {
        value = if plan.check_holes {
            f.ins(tail).uext(ty, value)
        } else {
            f.ins(tail).sext(ty, value)
        };
    }
    for (i, arg) in plan.args.iter_mut().enumerate() {
        if i == plan.picked {
            *arg = value;
        } else if let ValueDef::Result(inst, 0) = f.value_def(f.resolve(*arg))
            && constant(f, *arg).is_some()
        {
            let data = f.inst_data(inst).clone();
            let copy = f.insert_inst(tail, data);
            *arg = f.first_result(copy);
        }
    }
    let last = match plan.target {
        Target::Join(block) => {
            let dest = BlockCall {
                cold: false,
                block,
                args: plan.args,
            };
            if plan.check_holes {
                let sentinel = f.ins(tail).iconst(Type::I8, -1);
                let found = f.ins(tail).icmp(IntCC::Ne, entry, sentinel);
                InstData::Brif {
                    cond: found,
                    dests: Box::new([dest, plan.miss.clone()]),
                }
            } else {
                InstData::Jump { dest }
            }
        }
        Target::Return => InstData::Return { args: plan.args },
    };
    f.insert_inst(tail, last);
    let lookup = BlockCall {
        cold: false,
        block: lookup,
        args: vec![],
    };
    f.replace_inst(
        plan.term,
        InstData::Brif {
            cond: in_range,
            dests: Box::new([lookup, plan.miss]),
        },
    );
}
