//! Compile keel IR to a unit [`crate::Jit::load`] accepts.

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
    let rewritten;
    let module = if options.emission.replaceable_functions {
        rewritten = addresses_through_pointers(module);
        &rewritten
    } else {
        module
    };
    let program = keel_codegen::Request::new(target, pipeline)
        .emission(options.emission)
        .program(module)
        .map_err(|e| e.to_string())?;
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
fn addresses_through_pointers(module: &keel_ir::Module) -> keel_ir::Module {
    use keel_ir::{
        DataInit, DataItem, DataObject, InsertPoint, InstData, MemoryFlags, Symbol, Type,
    };
    let word = |name: &str| format!(".Lkeel_jit.address.{name}");
    let mut module = module.clone();
    let mut words = std::collections::BTreeSet::new();
    for function in &mut module.functions {
        let addresses: Vec<_> = function
            .layout_insts()
            .filter_map(|(_, inst)| match *function.inst_data(inst) {
                InstData::SymbolAddr {
                    symbol: symbol @ Symbol::Func(_),
                } => Some((inst, function.symbol_name(symbol).to_owned())),
                _ => None,
            })
            .collect();
        for (inst, name) in addresses {
            let data = function.import_data(&word(&name));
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
            words.insert(name);
        }
    }
    for name in words {
        module.data.push(DataObject {
            name: word(&name),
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
                    symbol: name,
                    addend: 0,
                }],
            }),
        });
    }
    module
}
