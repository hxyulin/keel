//! Remove proven empty calls and functions made unreachable by optimization.

use keel_ir::fxhash::FxHashMap;
use keel_ir::{CallConv, FuncDecl, Function, InstData, Module, Purpose};

pub(crate) static EMPTY_CALLS: crate::ModulePass = crate::ModulePass::scoped(
    "empty-calls",
    "remove void calls to bound definitions consisting only of a return",
    |module, context| {
        remove_empty_calls(module, context.enabled, context.changed);
        Some(context.changed.contains(&true))
    },
);

// Prove termination as well as absence of effects. In particular, loops, loads,
// stack operations, assembly and recursive calls cannot inherit this proof.
fn empty(f: &Function) -> bool {
    !f.attrs.weak
        && !f.weak_odr
        && (f.local || f.attrs.noninterposable || f.attrs.no_semantic_interposition)
        && !f.attrs.noreturn
        && !f.sig.returns_twice
        && !f.sig.variadic
        && f.sig.returns.is_empty()
        && f.sig.params.iter().all(|p| p.purpose == Purpose::Normal)
        && f.blocks().count() == 1 && f.entry_block().is_some_and(|b| {
        let instructions = f.block_insts(b);
        instructions.len() == 1
            && matches!(f.inst_data(instructions[0]), InstData::Return { args } if args.is_empty())
    })
}

fn remove_empty_calls(
    module: &mut Module,
    enabled: &dyn Fn(&Function) -> bool,
    changed: &mut Vec<bool>,
) {
    let summaries: FxHashMap<_, _> = module
        .functions
        .iter()
        .filter(|f| empty(f))
        .map(|f| (f.name.clone(), f.sig.clone()))
        .collect();
    changed.resize(module.functions.len(), false);
    for (f, changed) in module.functions.iter_mut().zip(changed) {
        if !enabled(f) {
            continue;
        }
        let dead: Vec<_> = f
            .layout_insts()
            .filter_map(|(_, i)| match f.inst_data(i) {
                InstData::Call { func, args } => {
                    let callee = f.callee(*func);
                    (!args.has_explicit_abi()
                        && !callee.attrs.noreturn
                        && summaries.get(&callee.name) == Some(&callee.sig))
                    .then_some(i)
                }
                _ => None,
            })
            .collect();
        for i in dead {
            // Argument evaluation remains in the caller. DCE may remove only
            // operands that independently satisfy its effect/trap contract.
            f.remove_inst(i);
            *changed = true;
        }
    }
}

pub(crate) static UNUSED_FUNCTIONS: crate::ModulePass = crate::ModulePass::scoped(
    "unused-functions",
    "discard local function bodies unreachable from emitted roots",
    |module, context| Some(remove_unused_functions::<false>(module, context.enabled)),
);

pub(crate) static COMPACT_UNUSED_FUNCTIONS: crate::ModulePass = crate::ModulePass::scoped(
    "compact-unused-functions",
    "compact imports and discard unreachable function bodies, including private Fast definitions",
    |module, context| Some(remove_unused_functions::<true>(module, context.enabled)),
);

fn remove_unused_functions<const COMPACT: bool>(
    module: &mut Module,
    enabled: &dyn Fn(&Function) -> bool,
) -> bool {
    let mut imports_changed = false;
    if COMPACT {
        for function in &mut module.functions {
            imports_changed |= function.compact_callees();
        }
    }
    // Non-local bodies are unconditional roots. Compacting their imports can
    // still change the module, but there are no bodies to trace or remove.
    if module.functions.iter().all(|f| !f.local) {
        if imports_changed {
            module.sync_function_attrs();
        }
        return imports_changed;
    }
    let roots = crate::assembly_symbols::roots(module);
    let functions: FxHashMap<_, _> = module
        .functions
        .iter()
        .enumerate()
        .map(|(index, f)| (f.name.as_str(), index))
        .collect();
    let mut live: Vec<_> = module
        .functions
        .iter()
        .map(|f| {
            // The standard policy preserves Fast imports retained by frontends.
            !enabled(f)
                || (!COMPACT && f.sig.cc == CallConv::Fast)
                || roots.contains(f.name.as_str())
        })
        .collect();
    let mut work: Vec<_> = live
        .iter()
        .enumerate()
        .filter_map(|(i, &keep)| keep.then_some(i))
        .collect();
    while let Some(index) = work.pop() {
        let f = &module.functions[index];
        for (_, i) in f.layout_insts() {
            let name = match f.inst_data(i) {
                InstData::Call { func, .. }
                | InstData::ReturnCall { func, .. }
                | InstData::Invoke { func, .. } => Some(f.callee(*func).name.as_str()),
                InstData::SymbolAddr { symbol } => Some(f.symbol_name(*symbol)),
                _ => None,
            };
            if let Some(name) = name
                && let Some(&callee) = functions.get(name)
                && !live[callee]
            {
                live[callee] = true;
                work.push(callee);
            }
        }
    }
    let before = module.functions.len();
    for (f, &keep) in module.functions.iter().zip(&live) {
        if !keep && (!COMPACT || f.sig.cc != CallConv::Fast) {
            let mut attrs = f.attrs.clone();
            attrs.section = None;
            if let Some(decl) = module.decls.iter_mut().find(|d| d.name == f.name) {
                decl.attrs = attrs;
            } else {
                module.decls.push(FuncDecl {
                    name: f.name.clone(),
                    sig: f.sig.clone(),
                    attrs,
                });
            }
        }
    }
    let mut live = live.into_iter();
    module
        .functions
        .retain(|_| live.next().expect("one liveness bit per function"));
    let changed = imports_changed || before != module.functions.len();
    if changed {
        module.sync_function_attrs();
    }
    changed
}
