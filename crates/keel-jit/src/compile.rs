//! Compile keel IR to a unit [`crate::Jit::load`] accepts.

/// Code generation settings for [`module`]. The default matches the
/// library defaults of keel-codegen.
#[derive(Clone, Copy, Debug, Default)]
pub struct CompileOptions {
    pub selection: keel_codegen::SelectionTier,
    pub allocation: keel_codegen::regalloc::AllocationTier,
    pub emission: keel_codegen::EmissionOptions,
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
