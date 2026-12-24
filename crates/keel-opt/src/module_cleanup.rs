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
    if summaries.is_empty() {
        return;
    }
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

pub(crate) static DISCARD_INLINE_ONLY: crate::ModulePass = crate::ModulePass::scoped(
    "discard-inline-only",
    "declare the bodies another unit defines, once no pass inlines",
    |module, _| Some(discard_inline_only(module)),
);

/// Replaces every inline-only body with a declaration of the definition it
/// copies.
pub fn discard_inline_only(module: &mut Module) -> bool {
    let before = module.functions.len();
    for mut f in module.functions.extract_if(.., |f| f.is_inline_only()) {
        f.attrs.section = None;
        module.decls.push(FuncDecl {
            name: f.name,
            sig: f.sig,
            attrs: f.attrs,
        });
    }
    let changed = module.functions.len() != before;
    if changed {
        module.sync_function_attrs();
    }
    changed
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
    if module
        .functions
        .iter()
        .all(|f| !f.local && !f.is_inline_only())
    {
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
        let mut visit = |name: &str| {
            if let Some(&callee) = functions.get(name)
                && !live[callee]
            {
                live[callee] = true;
                work.push(callee);
            }
        };
        if COMPACT {
            // Every surviving import has a live reference. Symbol addresses,
            // including data references, are already in the root set.
            for (_, decl) in f.callees() {
                visit(&decl.name);
            }
        } else {
            for (_, i) in f.layout_insts() {
                if let Some(reference) = f.inst_data(i).func_ref() {
                    visit(&f.callee(reference).name);
                }
            }
        }
    }
    // The verifier requires unique names across declarations and definitions.
    // Move each discarded definition directly, in the original layout order.
    let before = module.functions.len();
    let mut live = live.into_iter();
    for mut f in module
        .functions
        .extract_if(.., |_| !live.next().expect("one bit per function"))
    {
        if COMPACT && f.sig.cc == CallConv::Fast {
            continue;
        }
        // Placement belongs to the discarded body.
        f.attrs.section = None;
        module.decls.push(FuncDecl {
            name: f.name,
            sig: f.sig,
            attrs: f.attrs,
        });
    }
    let changed = imports_changed || before != module.functions.len();
    if changed {
        module.sync_function_attrs();
    }
    changed
}
