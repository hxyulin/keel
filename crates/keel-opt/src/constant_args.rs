//! Propagate literal arguments common to every direct call of a contained body.

use keel_ir::fxhash::FxHashMap;
use keel_ir::{Function, InsertPoint, InstData, Module, Purpose, Type, ValueDef};
use std::collections::hash_map::Entry;

pub(crate) static CONSTANT_ARGS: crate::ModulePass = crate::ModulePass::scoped(
    "constant-args",
    "propagate common literal arguments into nonescaping local definitions",
    |module, context| {
        run(module, context.enabled, context.changed);
        Some(context.changed.contains(&true))
    },
);

fn entry_is_branch_target(f: &Function) -> bool {
    let Some(entry) = f.entry_block() else {
        return true;
    };
    f.layout_insts().any(|(_, inst)| {
        f.inst_data(inst)
            .branch_dests()
            .iter()
            .any(|dest| dest.block == entry)
    })
}

fn run(module: &mut Module, enabled: &dyn Fn(&Function) -> bool, changed: &mut Vec<bool>) {
    changed.resize(module.functions.len(), false);
    let roots = crate::assembly_symbols::roots(module);
    let candidates: FxHashMap<_, _> = module
        .functions
        .iter()
        .enumerate()
        .filter(|(_, f)| {
            f.local
                && enabled(f)
                && !f.attrs.weak
                && !f.weak_odr
                && !f.sig.variadic
                && !f.sig.returns_twice
                && !f.sig.params.is_empty()
                && !roots.contains(f.name.as_str())
                && !entry_is_branch_target(f)
                && f.sig.params.iter().all(|p| p.purpose == Purpose::Normal)
        })
        .map(|(index, f)| (f.name.as_str(), (index, &f.sig)))
        .collect();
    if candidates.is_empty() {
        return;
    }
    let mut common: FxHashMap<usize, Vec<Option<InstData>>> = FxHashMap::default();
    for f in &module.functions {
        for (_, inst) in f.layout_insts() {
            let (callee, args, explicit) = match f.inst_data(inst) {
                InstData::Call { func, args } | InstData::Invoke { func, args, .. } => {
                    (*func, &args[..], args.has_explicit_abi())
                }
                InstData::ReturnCall { func, args } => (*func, &args[..], false),
                _ => continue,
            };
            let decl = f.callee(callee);
            let Some(&(index, sig)) = candidates.get(decl.name.as_str()) else {
                continue;
            };
            let valid = !explicit && sig == &decl.sig && args.len() == sig.params.len();
            let literal = |i: usize| {
                let p = &sig.params[i];
                if !valid || !(p.ty.is_int() && p.ty != Type::I128 || p.ty.is_float()) {
                    return None;
                }
                let value = f.resolve(args[i]);
                let ValueDef::Result(inst, _) = f.value_def(value) else {
                    return None;
                };
                match f.inst_data(inst) {
                    data @ (InstData::Iconst { .. } | InstData::Fconst { .. }) => Some(data),
                    _ => None,
                }
            };
            match common.entry(index) {
                Entry::Vacant(first) => {
                    first.insert((0..sig.params.len()).map(|i| literal(i).cloned()).collect());
                }
                Entry::Occupied(mut prior) => {
                    for (i, old) in prior.get_mut().iter_mut().enumerate() {
                        if old.is_some() && old.as_ref() != literal(i) {
                            *old = None;
                        }
                    }
                }
            }
        }
    }
    for (index, constants) in common {
        if constants.iter().all(Option::is_none) {
            continue;
        }
        let f = &mut module.functions[index];
        let Some(entry) = f.entry_block() else {
            continue;
        };
        let params = f.block_params(entry).to_vec();
        let Some(&first) = f.block_insts(entry).first() else {
            continue;
        };
        for (param, constant) in params.into_iter().zip(constants) {
            let Some(constant) = constant else {
                continue;
            };
            if f.resolve(param) != param
                || !f.layout_insts().any(|(_, i)| {
                    let mut used = false;
                    f.inst_data(i)
                        .for_each_operand(|v| used |= f.resolve(v) == param);
                    used
                })
            {
                continue;
            }
            let literal = f.insert_inst(InsertPoint::Before(first), constant);
            f.replace_all_uses(param, f.first_result(literal));
            changed[index] = true;
        }
    }
}
