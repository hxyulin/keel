//! Outline bounded terminal panic records without growing their callers' frames.
use crate::ir_edit::{clone_region, import_with_attrs, outlinable, outlined_attrs};
use crate::ir_match::{plain_word_or_pointer, uses_outside, word_or_pointer};
use keel_ir::fxhash::FxHashSet;
use keel_ir::{
    AbiParam, Block, CallArgs, CallConv, Function, FunctionAttrs, InsertPoint, InstData, Value,
    ValueDef,
};

pub(crate) static OUTLINE_COLD: crate::ModulePass = crate::ModulePass::scoped(
    "outline-cold",
    "tail-outline self-contained terminal trap blocks with stack records",
    |module, context| {
        if !module.assembly.is_empty() {
            return Some(false);
        }
        let initial = module.functions.len();
        let mut changed = false;
        let mut taken = None;
        for index in 0..initial {
            let f = &module.functions[index];
            if !(context.enabled)(f) || !eligible(f) {
                continue;
            }
            let candidates: Vec<_> = f
                .blocks()
                .filter(|&b| {
                    Some(b) != f.entry_block()
                        && f.block_params(b).is_empty()
                        && f.block_insts(b)
                            .last()
                            .is_some_and(|&i| matches!(f.inst_data(i), InstData::Trap))
                        && f.block_insts(b).len() <= 128
                        && f.block_insts(b)
                            .iter()
                            .any(|&i| matches!(f.inst_data(i), InstData::StackAddr { .. }))
                })
                .take(2)
                .collect();
            for block in candidates {
                let name = format!("{}.cold.{}", module.functions[index].name, block);
                // Helpers have distinct names and refer only to what their
                // callers did, so the first answer lasts.
                if taken
                    .get_or_insert_with(|| cold_names(module))
                    .contains(&name)
                {
                    continue;
                }
                if let Some(helper) = outline(&mut module.functions[index], block, name) {
                    module.functions.push(helper);
                    changed = true;
                }
            }
        }
        Some(changed)
    },
);

/// Every name in the module that a helper could have.
fn cold_names(module: &keel_ir::Module) -> FxHashSet<String> {
    let functions = module.functions.iter().flat_map(|f| {
        let callees = f.callees().map(|(_, d)| d.name.as_str());
        let data = f.data_symbols().map(|(_, symbol)| symbol);
        std::iter::once(f.name.as_str()).chain(callees).chain(data)
    });
    let pointers = module
        .data
        .iter()
        .filter_map(|d| d.init.as_ref())
        .flat_map(|init| &init.items)
        .filter_map(|item| match item {
            keel_ir::DataItem::Ptr { symbol, .. } | keel_ir::DataItem::RttiName { symbol } => {
                Some(symbol.as_str())
            }
            _ => None,
        });
    functions
        .chain(module.decls.iter().map(|d| d.name.as_str()))
        .chain(module.data.iter().map(|d| d.name.as_str()))
        .chain(pointers)
        .filter(|name| name.contains(".cold."))
        .map(str::to_owned)
        .collect()
}

fn eligible(f: &Function) -> bool {
    f.sig.cc == CallConv::Fast
        && outlinable(f)
        && !f.sig.variadic
        && !f.attrs.cold
        && f.debug_loc.is_none()
        && f.debug_vars.is_empty()
        && f.sig
            .params
            .iter()
            .chain(&f.sig.returns)
            .all(plain_word_or_pointer)
        && f.num_values() <= 4096
        && f.num_insts() <= 4096
        && f.layout_insts().take(257).count() <= 256
        && !f.layout_insts().any(|(_, i)| {
            f.inst_loc(i).is_some()
                || matches!(
                    f.inst_data(i),
                    InstData::InlineAsm { .. }
                        | InstData::Invoke { .. }
                        | InstData::LandingPad { .. }
                        | InstData::Intrinsic { .. }
                )
                || match f.inst_data(i) {
                    InstData::Call { func, .. } => f.callee(*func).sig.returns_twice,
                    InstData::CallIndirect { sig, .. } => f.signature(*sig).returns_twice,
                    _ => false,
                }
        })
}
fn outline(f: &mut Function, block: Block, name: String) -> Option<Function> {
    let instructions = f.block_insts(block).to_vec();
    let defined = FxHashSet::from_iter(
        instructions
            .iter()
            .flat_map(|&i| f.inst_results(i))
            .copied(),
    );
    // No definition can leave a terminal block, even through an alias or
    // unreachable user. Keep its stack objects independent of the caller.
    if uses_outside(f, |b| b == block, |v| defined.contains(&v)) {
        return None;
    }
    // A tail call releases the caller frame. Never capture a pointer into
    // another caller-owned object or across an earlier opaque call.
    if f.layout_insts().any(|(b, i)| {
        b != block
            && matches!(
                f.inst_data(i),
                InstData::StackAddr { .. } | InstData::Call { .. } | InstData::CallIndirect { .. }
            )
    }) {
        return None;
    }
    let mut external = Vec::new();
    for &i in &instructions {
        f.inst_data(i).for_each_operand(|v| {
            let v = f.resolve(v);
            if !defined.contains(&v) && !external.contains(&v) {
                external.push(v);
            }
        });
    }
    let literal = |v: Value| match f.value_def(v) {
        ValueDef::Result(i, 0) => matches!(
            f.inst_data(i),
            InstData::Iconst { .. } | InstData::SymbolAddr { .. }
        ),
        _ => false,
    };
    let arguments: Vec<_> = external.iter().copied().filter(|&v| !literal(v)).collect();
    if arguments.len() > 6 || arguments.iter().any(|&v| !word_or_pointer(f.value_type(v))) {
        return None;
    }
    let mut helper = clone_region(f, name, |b| b == block);
    helper.local = true;
    helper.hidden = false;
    helper.weak_odr = false;
    helper.attrs = FunctionAttrs {
        cold: true,
        noreturn: true,
        ..outlined_attrs(&f.attrs)
    };
    // They name the parent's parameters.
    helper.restrict_params.clear();
    helper.sig.params = arguments
        .iter()
        .map(|&v| AbiParam::new(f.value_type(v)))
        .collect();
    let entry = helper
        .entry_block()
        .expect("outlined function has an entry");
    while !helper.block_params(entry).is_empty() {
        helper.remove_block_param(entry, 0);
    }
    for &i in &instructions {
        helper.move_inst(i, InsertPoint::End(entry));
    }
    helper.remove_block(block);
    for &v in &external {
        let replacement = if literal(v) {
            let ValueDef::Result(i, 0) = f.value_def(v) else {
                unreachable!("literal definition")
            };
            let i =
                helper.insert_inst(InsertPoint::Before(instructions[0]), f.inst_data(i).clone());
            helper.first_result(i)
        } else {
            helper.append_block_param(entry, f.value_type(v))
        };
        helper.replace_all_uses(v, replacement);
    }
    // Parameters follow argument order, independently of interspersed literals.
    let callee = import_with_attrs(f, &helper.name, &helper.sig, &helper.attrs);
    f.remove_insts(block, &instructions);
    f.append_inst(
        block,
        InstData::ReturnCall {
            func: callee,
            args: CallArgs::from(arguments),
        },
    );
    helper.compact_callees();
    Some(helper)
}
