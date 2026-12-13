//! Compile keel IR to a unit [`crate::Jit::load`] accepts.

use std::borrow::Cow;

/// Code generation settings for [`module`]. The default matches the
/// library defaults of keel-codegen.
#[derive(Clone, Copy, Debug, Default)]
pub struct CompileOptions {
    pub selection: keel_codegen::SelectionTier,
    pub allocation: keel_codegen::regalloc::AllocationTier,
    pub emission: keel_codegen::EmissionOptions,
}

impl CompileOptions {
    /// Code for [`crate::Calls::Slots`]: calls and tail calls to global
    /// functions load the callee from its slot, which costs less than a
    /// direct call to the callee's entry.
    pub fn replaceable() -> Self {
        let mut options = Self::default();
        options.emission.replaceable_functions = true;
        options
    }
}

/// Generate arm64 macOS code for `module` and assemble it into an owned
/// link unit. The module should already be optimized as wanted.
///
/// # Errors
/// Returns a code generation or assembly error.
pub fn module(
    module: &keel_ir::Module,
    options: &CompileOptions,
) -> Result<keel_object::Object, String> {
    let target = keel_asm_ir::Target::Aarch64AppleDarwin;
    let pipeline = keel_codegen::CodegenPipeline {
        selector: &options.selection,
        allocator: &options.allocation,
    };
    let module = if options.emission.replaceable_functions {
        addresses_through_pointers(module)
    } else {
        Cow::Borrowed(module)
    };
    let program = keel_codegen::Request::new(target, pipeline)
        .emission(options.emission)
        .program(&module)
        .map_err(|e| e.to_string())?;
    drop(module);
    // Every Apple arm64 CPU has FEAT_SHA256.
    let mut assembler = keel_asm::ObjectAssembler::with_features(
        target,
        keel_asm::TargetFeatures::default().with_sha256(),
        Default::default(),
    )
    .map_err(|e| e.to_string())?;
    assembler.push(program);
    assembler.finish_object().map_err(|e| e.to_string())
}

/// Replaceable code calls a function through the GOT, whose word for a JIT
/// function the loader makes the function's slot. A function's address
/// must instead be its entry, which stays the same across replacements, so
/// each `symbol_addr` of a function becomes a load from a private pointer
/// word. The loader resolves a pointer to a JIT function to its entry, and
/// to any other function to its address.
fn addresses_through_pointers(module: &keel_ir::Module) -> Cow<'_, keel_ir::Module> {
    use keel_ir::{
        DataInit, DataItem, DataObject, InsertPoint, InstData, MemoryFlags, Symbol, Type,
    };
    let mut rewritten = Cow::Borrowed(module);
    let mut words = std::collections::BTreeMap::new();
    // Walk the original layout. The clone preserves instruction handles,
    // and modules that only call functions need no copy.
    for (index, original) in module.functions.iter().enumerate() {
        for (_, inst) in original.layout_insts() {
            let InstData::SymbolAddr {
                symbol: symbol @ Symbol::Func(_),
            } = *original.inst_data(inst)
            else {
                continue;
            };
            let name = original.symbol_name(symbol);
            let word = words
                .entry(name)
                .or_insert_with(|| format!(".Lkeel_jit.address.{name}"));
            let function = &mut rewritten.to_mut().functions[index];
            let data = function.import_data(word);
            let addr = function.insert_inst(
                InsertPoint::Before(inst),
                InstData::SymbolAddr {
                    symbol: Symbol::Data(data),
                },
            );
            let addr = function.inst_results(addr)[0];
            let flags = MemoryFlags {
                align: 8,
                notrap: true,
                ..MemoryFlags::default()
            };
            function.replace_inst(
                inst,
                InstData::Load {
                    flags,
                    ty: Type::Ptr,
                    addr,
                },
            );
        }
    }
    for (symbol, name) in words {
        rewritten.to_mut().data.push(DataObject {
            name,
            thread_local: false,
            local: true,
            weak_odr: false,
            weak: false,
            hidden: false,
            retain: false,
            literal: false,
            section: None,
            init: Some(DataInit {
                constant: true,
                align: 8,
                items: vec![DataItem::Ptr {
                    symbol: symbol.to_owned(),
                    addend: 0,
                }],
            }),
        });
    }
    rewritten
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_function_addresses_need_a_copy() {
        let mut source = String::from(
            "decl @target()
             decl data @global
             func @call() -> ptr {
             block0:
                 call @target()
                 v0 = symbol_addr @global
                 return v0
             }\n",
        );
        let module = keel_ir::parse(&source).unwrap();
        assert!(matches!(
            addresses_through_pointers(&module),
            Cow::Borrowed(_)
        ));

        for name in ["first", "second"] {
            source.push_str(&format!(
                "func @{name}() -> ptr {{
                 block0:
                     v0 = symbol_addr @target
                     return v0
                 }}\n"
            ));
        }
        let module = keel_ir::parse(&source).unwrap();
        let rewritten = addresses_through_pointers(&module);
        keel_ir::verify_module(&rewritten).unwrap();
        assert_eq!(rewritten.data.len(), module.data.len() + 1);
        let word = rewritten.data.last().unwrap();
        for function in &rewritten.functions[1..] {
            assert_eq!(function.data_symbols().next().unwrap().1, word.name);
        }
    }
}
