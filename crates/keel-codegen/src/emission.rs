//! Per-invocation code layout, address and unwind metadata policies.
use crate::dwarf::FrameDebug;
use crate::{CodegenError, Target, aarch64, x86_64};
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{Function, Module};

/// Modules small enough to compare call setup across functions before emission.
/// Opaque assembly can introduce symbols and change section or unwind state.
pub(crate) fn can_outline_calls(module: &Module, options: EmissionOptions) -> bool {
    const MAX_BUFFERED_IR: usize = 500_000;

    if options.goal != CodegenGoal::Size
        || options.replaceable_functions
        || options.backend_mode != BackendMode::Standard
        || options.unwind_tables != UnwindTables::All
        || options.function_sections
        || !module.files.is_empty()
        || !module.assembly.is_empty()
    {
        return false;
    }
    let mut calls = 0;
    let instructions = module
        .functions
        .iter()
        .flat_map(|f| f.layout_insts().map(|(_, inst)| f.inst_data(inst)));
    for (seen, inst) in instructions.enumerate() {
        if seen == MAX_BUFFERED_IR || matches!(inst, keel_ir::InstData::InlineAsm { .. }) {
            return false;
        }
        calls += usize::from(matches!(inst, keel_ir::InstData::Call { .. }));
    }
    calls >= 2
}

/// Whether ordinary functions receive compiler-generated call-frame information.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum UnwindTables {
    /// Preserve the existing call-frame information for every function.
    #[default]
    All,
    /// Emit only tables required by a function's exception-handling personality.
    /// Explicit CFI in user assembly is unaffected.
    RequiredOnly,
}

/// Preference for target-specific code layout and instruction sequences.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum CodegenGoal {
    /// Preserve the existing performance-oriented layout and frame decisions.
    #[default]
    Speed,
    /// Prefer smaller code, including removal of optional x86 alignment padding.
    Size,
}

/// Native emission strategy, independent of IR optimization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum BackendMode {
    /// Run ordinary instruction selection and register allocation.
    #[default]
    Standard,
    /// Directly encode supported AArch64 and x86-64 scalar functions, with a stack
    /// home per value. Unsupported functions use the ordinary backend.
    /// Debug functions retain the ordinary lowering and metadata.
    CompileSpeed,
}

/// Emission policies independent of optimization, selection and allocation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct EmissionOptions {
    /// Choose direct compile-speed emission or the ordinary backend.
    pub backend_mode: BackendMode,
    /// Target code-size policy, independent of the IR pass pipeline.
    pub goal: CodegenGoal,
    /// Compiler-generated unwind metadata. Defaults to all functions.
    pub unwind_tables: UnwindTables,
    /// Explicit x86-64 address model; other targets reject an explicit value.
    pub x86_code_model: Option<x86_64::CodeModel>,
    /// Explicit x86-64 call boundary. Defaults to the 16-byte System V boundary.
    pub x86_stack_alignment: Option<x86_64::StackAlignment>,
    /// Use RSP as the frame base in eligible x86-64 Linux functions.
    pub x86_omit_frame_pointer: bool,
    /// The code may go into a shared library. On x86-64 ELF, the module's own
    /// thread-locals then take their offsets from the GOT (initial-exec).
    /// Other targets always do that.
    pub shared_library: bool,
    /// On ELF, put each function in its own section, `.text.<name>`, so a
    /// linker's section garbage collection removes functions one by one.
    /// Mach-O linkers split sections at symbols already, so Mach-O ignores
    /// this.
    pub function_sections: bool,
    /// On ELF, put each data object in its own section, `.data.<name>` and
    /// so on. Thread-local objects keep sharing `.tdata` and `.tbss`.
    pub data_sections: bool,
    /// Give every IR stack slot its own frame bytes, even when lifetime
    /// markers show that two slots are never live at once. For bisecting a
    /// producer's markers; sharing is on by default.
    pub separate_slots: bool,
    /// Bounded integer scheduling before target selection. Library callers opt in;
    /// the CLI enables it at -O2/-O3. Local scheduling preserves memory
    /// order. AArch64 speed builds can also move invariant loads out of
    /// read-only sums behind their original guards, respecting fault flags.
    /// The AArch64 size goal sinks steps and places loop constants without it.
    pub pressure_schedule: bool,
    /// Order blocks by estimated frequencies in functions without a profile,
    /// so that likely paths fall through and traps, landing pads and calls of
    /// cold functions come last. Library callers opt in. Functions compiled
    /// for size keep the allocator's order. On AArch64 the copies of an edge
    /// can then run before its branch, which the size goal does without it.
    pub place_blocks: bool,
    /// Report static frames larger than this limit in module order.
    pub stack_frame_warning: Option<StackFrameWarning>,
    /// Let a JIT replace any global function by changing one word. Calls and
    /// tail calls to global functions load the target from the GOT into x16
    /// and branch through it, and code assumes nothing about a callee's body
    /// (no preserved-register proofs, no call outlining). AArch64 only.
    pub replaceable_functions: bool,
}

/// A diagnostic callback for the final native frame layout.
#[derive(Clone, Copy, Debug)]
pub struct StackFrameWarning {
    pub limit: usize,
    /// Function symbol, static frame bytes, and requested limit.
    pub report: fn(&str, usize, usize),
}

impl PartialEq for StackFrameWarning {
    fn eq(&self, other: &Self) -> bool {
        self.limit == other.limit && std::ptr::fn_addr_eq(self.report, other.report)
    }
}

impl Eq for StackFrameWarning {}

impl StackFrameWarning {
    pub(crate) fn check(self, module: &Module, frames: &[crate::dwarf::FrameDebug]) {
        for (function, frame) in module.functions.iter().zip(frames) {
            if frame.static_bytes > self.limit {
                (self.report)(&function.name, frame.static_bytes, self.limit);
            }
        }
    }
}

/// The ELF section for function `name`: its `section` attribute, the retain
/// section, or `.text`, `.text.unlikely` or `.text.hot`, followed by
/// `.<name>` when `own` asks for a section per function.
pub(crate) fn elf_text_section(attrs: &keel_ir::FunctionAttrs, name: &str, own: bool) -> String {
    if let Some(section) = attrs.section {
        return section.as_str().to_owned();
    }
    if attrs.retain {
        return format!(".text.keel.retain.{name}");
    }
    let base = if attrs.cold {
        ".text.unlikely"
    } else if attrs.hot {
        ".text.hot"
    } else {
        ".text"
    };
    if own {
        format!("{base}.{name}")
    } else {
        base.into()
    }
}

pub(crate) enum Output {
    Text(String),
    Program(keel_asm_ir::Program),
    /// The assembler of a [`Sink::X86Assembler`], holding the module.
    X86Assembler(Box<keel_asm::x86::ProgramAssembler>),
}

/// Where a backend hands each finished function's output. Whatever has not
/// been handed over when the module ends is returned as its [`Output`].
pub(crate) enum Sink<'a> {
    /// Keep the whole module's output.
    None,
    Program(&'a mut dyn FnMut(keel_asm_ir::Program)),
    Text(&'a mut dyn FnMut(&str)),
    /// Give each x86-64 item to this assembler as it is emitted, without
    /// building programs. Structured emission only.
    X86Assembler(Box<x86_64::Stream>),
    /// Give each structured chunk to the consumer: as what the caller's map
    /// made of it where an AArch64 worker mapped the function it compiled,
    /// and as the program otherwise.
    Mapped(&'a mut dyn FnMut(Result<Mapped, keel_asm_ir::Program>)),
}

/// What a caller's map made of one chunk. The public entry point knows the
/// type.
pub(crate) type Mapped = Box<dyn std::any::Any + Send>;

impl Sink<'_> {
    /// Hand over a chunk that a worker has already mapped.
    pub(crate) fn mapped(&mut self, chunk: Mapped) {
        match self {
            Sink::Mapped(consume) => consume(Ok(chunk)),
            _ => unreachable!("only a mapping consumer receives mapped chunks"),
        }
    }

    /// Hand over a structured chunk as it is.
    pub(crate) fn program(&mut self, program: keel_asm_ir::Program) {
        match self {
            Sink::Program(consume) => consume(program),
            Sink::Mapped(consume) => consume(Err(program)),
            _ => unreachable!("structured chunks need a structured consumer"),
        }
    }
}

pub(crate) struct OutputOptions<'exec, 'a> {
    pub structured: bool,
    pub parallel: Option<&'exec crate::parallel::Execution<'exec, 'a>>,
}

pub(crate) struct FunctionOutputs<'a, O> {
    pub destination: &'a mut O,
    pub prepared: FxHashMap<usize, (O, FrameDebug)>,
    pub collect_frames: bool,
}

impl<'module> OutputOptions<'_, 'module> {
    /// Workers compile into private buffers and publish in module order.
    /// Serial compilation can write directly to the destination.
    pub(crate) fn emit_functions<O: Send + 'module, T: Default + Send + 'module>(
        self,
        module: &'module Module,
        pipeline: crate::CodegenPipeline<'_>,
        outputs: FunctionOutputs<'_, O>,
        new_output: impl Fn() -> O + Send + Sync + 'module,
        compile: impl Fn(
            &Function,
            crate::CodegenPipeline<'_>,
            &mut O,
        ) -> Result<(FrameDebug, T), CodegenError>
        + Send
        + Sync
        + 'module,
        mut publish: impl FnMut(&mut O, Option<O>, T) -> Result<(), CodegenError>,
    ) -> Result<Vec<FrameDebug>, CodegenError> {
        let FunctionOutputs {
            destination,
            mut prepared,
            collect_frames,
        } = outputs;
        let mut frames = Vec::with_capacity(if collect_frames {
            module.functions.len()
        } else {
            0
        });
        if let Some(parallel) = self.parallel {
            let prepared_indices: FxHashSet<_> = prepared.keys().copied().collect();
            crate::parallel::ordered(
                parallel,
                module.functions.len(),
                move |index, pipeline| {
                    if prepared_indices.contains(&index) {
                        return Ok(None);
                    }
                    let original = &module.functions[index];
                    let selector = FunctionSelector(pipeline.selector);
                    let pipeline = crate::CodegenPipeline {
                        selector: &selector,
                        ..pipeline
                    };
                    let mut body = new_output();
                    let _profile = crate::backend_profile::function(&original.name);
                    let (frame, info) = compile(original, pipeline, &mut body)?;
                    Ok(Some((body, frame, info)))
                },
                |index, result: Result<_, CodegenError>| {
                    let (body, frame, info) = result?.unwrap_or_else(|| {
                        let (body, frame) = prepared.remove(&index).expect("prepared function");
                        (body, frame, T::default())
                    });
                    publish(destination, Some(body), info)?;
                    if collect_frames {
                        frames.push(frame);
                    }
                    Ok(())
                },
            )?;
        } else {
            for (index, original) in module.functions.iter().enumerate() {
                let cached = prepared.remove(&index);
                let _profile = cached
                    .is_none()
                    .then(|| crate::backend_profile::function(&original.name));
                let (body, frame, info) = if let Some((body, frame)) = cached {
                    (Some(body), frame, T::default())
                } else {
                    let (frame, info) = compile(original, pipeline, destination)?;
                    (None, frame, info)
                };
                publish(destination, body, info)?;
                if collect_frames {
                    frames.push(frame);
                }
            }
        }
        Ok(frames)
    }
}

/// Compile to a streaming consumer and publish the final module metadata
/// with the same consumer as the function bodies.
pub(crate) fn chunks<'module>(
    module: &'module Module,
    request: &crate::Request<'module>,
    mut sink: Sink<'_>,
    parallel: Option<&crate::parallel::Execution<'_, 'module>>,
) -> Result<(), CodegenError> {
    let (structured, borrowed_sink) = match &mut sink {
        Sink::Text(consume) => (false, Sink::Text(&mut **consume)),
        Sink::Program(consume) => (true, Sink::Program(&mut **consume)),
        Sink::Mapped(consume) => (true, Sink::Mapped(&mut **consume)),
        _ => unreachable!("chunk emission needs a consumer"),
    };
    let last = compile_with_executor(module, request, structured, borrowed_sink, parallel)?;
    match (sink, last) {
        (Sink::Text(consume), Output::Text(text)) => consume(&text),
        (mut sink @ (Sink::Program(_) | Sink::Mapped(_)), Output::Program(program)) => {
            sink.program(program)
        }
        _ => unreachable!("chunk output matches its consumer"),
    }
    Ok(())
}

pub(crate) fn compile(
    module: &Module,
    request: &crate::Request<'_>,
    structured: bool,
    sink: Sink<'_>,
) -> Result<Output, CodegenError> {
    compile_with_executor(module, request, structured, sink, None)
}

pub(crate) fn compile_with_executor<'module>(
    module: &'module Module,
    request: &crate::Request<'module>,
    structured: bool,
    sink: Sink<'_>,
    parallel: Option<&crate::parallel::Execution<'_, 'module>>,
) -> Result<Output, CodegenError> {
    let crate::Request {
        target,
        ref pipeline,
        emission: options,
        pools,
    } = *request;
    crate::require_native_target(target).map_err(|message| CodegenError {
        func: "<target>".into(),
        message: message.into(),
    })?;
    if options.x86_code_model.is_some() && target != Target::X86_64LinuxGnu {
        return Err(CodegenError {
            func: "<target>".into(),
            message: "x86 code model requires x86_64-unknown-linux-gnu".into(),
        });
    }
    if options.replaceable_functions && target == Target::X86_64LinuxGnu {
        return Err(CodegenError {
            func: "<target>".into(),
            message: "replaceable functions are not supported on x86-64".into(),
        });
    }
    if options.x86_stack_alignment.is_some() && target != Target::X86_64LinuxGnu {
        return Err(CodegenError {
            func: "<target>".into(),
            message: "x86 stack alignment requires x86_64-unknown-linux-gnu".into(),
        });
    }
    match target {
        Target::X86_64LinuxGnu => {
            match x86_64::compile_output(
                module,
                pools.unwrap_or(&x86_64::REGISTERS),
                pipeline,
                options,
                OutputOptions {
                    structured,
                    parallel,
                },
                sink,
            )? {
                x86_64::Output::Text(text, _) => Ok(Output::Text(text.into_string())),
                x86_64::Output::Structured(program) => Ok(Output::Program(program)),
                x86_64::Output::Stream(stream) => {
                    Ok(Output::X86Assembler(Box::new(stream.assembler)))
                }
            }
        }
        Target::Aarch64AppleDarwin | Target::Aarch64LinuxGnu => {
            match aarch64::compile_output(
                module,
                pools.unwrap_or(&aarch64::REGISTERS),
                pipeline,
                OutputOptions {
                    structured,
                    parallel,
                },
                sink,
                target == Target::Aarch64LinuxGnu,
                options,
            )? {
                aarch64::Output::Text(text) | aarch64::Output::ElfText(text) => {
                    Ok(Output::Text(text.into_string()))
                }
                aarch64::Output::Structured(program) => Ok(Output::Program(program)),
            }
        }
        Target::Thumbv7emNoneEabi | Target::Wasm32UnknownUnknown => {
            unreachable!("validated native target")
        }
    }
}

/// Retain target capabilities while overriding optional selection per function.
pub(crate) struct FunctionSelector<'a>(pub &'a dyn crate::InstructionSelector);
impl FunctionSelector<'_> {
    fn options(function: &keel_ir::Function) -> Option<crate::SelectionOptions> {
        use keel_ir::FunctionOptLevel;
        let policy = keel_ir::FunctionPolicy::resolve(&function.attrs).ok()?;
        Some(match policy.level? {
            FunctionOptLevel::None => crate::SelectionTier::Covers.options(),
            FunctionOptLevel::Fast => crate::SelectionTier::Trees.options(),
            _ => crate::SelectionOptions::ALL,
        })
    }
}
impl crate::InstructionSelector for FunctionSelector<'_> {
    fn name(&self) -> &'static str {
        self.0.name()
    }
    fn x86_features(&self) -> keel_asm_ir::x86::Features {
        self.0.x86_features()
    }
    fn validate_target(&self, target: Target) -> Result<(), &'static str> {
        self.0.validate_target(target)
    }
    #[cfg(feature = "experimental-dispatch")]
    fn experimental_aarch64_dispatch_tails(&self) -> bool {
        self.0.experimental_aarch64_dispatch_tails()
    }
    fn select(
        &self,
        function: &keel_ir::Function,
        target: crate::select::Target,
        folds: &dyn Fn(&keel_ir::InstData) -> Vec<keel_ir::Value>,
    ) -> crate::select::Selection {
        match Self::options(function) {
            Some(options) => crate::OptionsSelector(options).select(function, target, folds),
            None => self.0.select(function, target, folds),
        }
    }
    fn select_with_uses(
        &self,
        function: &keel_ir::Function,
        target: crate::select::Target,
        folds: &dyn Fn(&keel_ir::InstData) -> Vec<keel_ir::Value>,
        uses: &[u8],
    ) -> crate::select::Selection {
        match Self::options(function) {
            Some(options) => {
                crate::OptionsSelector(options).select_with_uses(function, target, folds, uses)
            }
            None => self.0.select_with_uses(function, target, folds, uses),
        }
    }
}

pub(crate) fn function_goal(attrs: &keel_ir::FunctionAttrs, default: CodegenGoal) -> CodegenGoal {
    use keel_ir::FunctionOptLevel;
    match keel_ir::FunctionPolicy::resolve(attrs)
        .ok()
        .and_then(|p| p.level)
    {
        Some(FunctionOptLevel::Size) => CodegenGoal::Size,
        Some(_) => CodegenGoal::Speed,
        None if attrs.cold => CodegenGoal::Size,
        None => default,
    }
}
