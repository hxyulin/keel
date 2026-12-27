//! The keel driver:
//!
//! ```text
//! keel compile [--code-model pic|small|kernel] [--mode speed|no-opt|balanced|full] [-O0|-O1|-O2|-O3|-Os] [-ffast-math|-fno-fast-math] [-g] [-p <pass,pass,..>] [--opt-tier <tier>] [--regalloc <tier>] [--tune <cpu>] [--cpu-level <v1|v2|v3>] [--target-features <features>] [--isel-tier <tier>] [--isel <passes>] [--target <triple>] [-flto-partition=balanced|none] [--internalize <symbol,..>] <input.keel>... [-o <output.s>]   IR to assembly
//! keel cc [--mode speed|no-opt|balanced|full] [-O0|-O1|-O2|-O3|-Os] [-ffast-math|-fno-fast-math] [-g|-gline-tables-only|-g0] [--code-model pic|small|kernel] [--link-intent executable|shared] [-fsemantic-interposition|-fno-semantic-interposition] [-fbuiltin|-fno-builtin] [-fno-builtin-function] [-fhosted|-ffreestanding] [-E [-dM]|--emit-ir] [-I dir] [-D name[=value]] [-U name] [--sysroot dir] [-isystem dir] [-mmacosx-version-min=version] [-p <pass,pass,..>] [--opt-tier <tier>] [--regalloc <tier>] [--tune <cpu>] [--cpu-level <v1|v2|v3>] [--target-features <features>] [--isel-tier <tier>] [--isel <passes>] [--target <triple>] [-flto [-flto-partition=balanced|none] [--internalize <symbol,..>]] <input.c|input.i>... [-o <output>]  C to assembly
//! keel opt [--mode speed|no-opt|balanced|full] [-O0|-O1|-O2|-O3|-Os] [-ffast-math|-fno-fast-math] [--opt-tier <tier>] [--target <triple>] [-p <pass,pass,..>] [-flto-partition=balanced|none] [--internalize <symbol,..>] <input.keel>... [-o <output.keel>]
//! keel asm [--x86-syntax <intel|att>] [--target <triple>] [--cpu <baseline|apple-m5>] [--cpu-level <v1|v2|v3>] [--target-features <features>] <input.s> -o <output.o>                 assembly to native object
//! keel asm [--x86-syntax <intel|att>] [--target <triple>] [--cpu <baseline|apple-m5>] [--cpu-level <v1|v2|v3>] [--target-features <features>] <input.s>... --out-dir <directory>      batch assembly
//! keel asm-metrics [--target <triple>] [--cpu-level <v1|v2|v3>] [--target-features <features>] <input.s> [-o <metrics.json>]     exact instruction locations and sizes
//! keel run [cc options] [-L dir] [-l name] [-F dir] [-framework name] <input.c> [arguments]    compile C and run it in process (arm64 macOS)
//! keel run [cc options] <input.c|.o|.a>... -- [arguments]
//! keel passes                                      list the passes
//! ```
//!
//! `-O` enables the full IR pipeline and all target selection passes; `opt` runs
//! the given passes (the default pipeline without `-p`) and prints the IR.
//! Assembly has debug info if the input names source files (`file`
//! lines); `-g` gives an input without them its own lines instead, for
//! stepping through the IR in a debugger.
//! `cc` preprocesses raw C (or accepts `.i` files), then compiles to assembly or,
//! with `--emit-ir`, to keel IR. `-E` stops after preprocessing. `-g`
//! includes types and variables (link with `clang -g`). `-O0 -g` keeps
//! editable locals. `-gline-tables-only` omits variable and type data.
//! `compile`/`cc --emit-object -o output.o` compose structured codegen and
//! object emission in-process for AArch64 Mach-O and AArch64/x86-64 ELF.
//! Text output goes to stdout without `-o`; `asm` requires `-o` or `--out-dir`
//! and supports AArch64 Mach-O, AArch64 Linux ELF and x86-64 ELF objects.
//! `cc`, `asm` and `link` also accept `--target thumbv7em-none-eabi`.
//! `emulate` runs a linked Thumb ELF with a bounded step count.
//! Native compiler targets are
//! `aarch64-apple-darwin`, `aarch64-unknown-linux-gnu` or
//! `x86_64-unknown-linux-gnu`; the default is
//! the one keel runs on.

use keel_codegen::Target;
use keel_ir::Module;
use std::process::ExitCode;
use target::{parse_target, resolve_target};

/// Compiler allocations are short-lived and come from many worker threads.
/// Only the binary selects an allocator, so programs that link the library
/// crates keep their own.
#[cfg(feature = "mimalloc")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod archive;
mod asm;
mod asm_metrics;
mod batch_objects;
mod c_warnings;
mod disasm;
mod elf_runtime;
mod input;
mod jobserver;
mod link;
mod optimization;
mod pgo;
mod run;
mod target;
mod thumb;
mod units;
mod unwind_options;
mod wasm;
mod x86_options;

const USAGE: &str = "usage:
  keel compile [--code-model pic|small|kernel] [--mode speed|no-opt|balanced|full] [-O0|-O1|-O2|-O3|-Os] [-ffast-math|-fno-fast-math] [-g] [-p <pass,pass,..>] [--opt-tier <tier>] [--regalloc <tier>] [--tune <cpu>] [--cpu-level <v1|v2|v3>] [--target-features <features>] [--isel-tier <tier>] [--isel <passes>] [--target <triple>] [-flto-partition=balanced|none] [--internalize <symbol,..>] <input.keel>... [-o <output.s>]
  keel cc [--mode speed|no-opt|balanced|full] [-O0|-O1|-O2|-O3|-Os] [-ffast-math|-fno-fast-math] [-g|-gline-tables-only|-g0] [--code-model pic|small|kernel] [--link-intent executable|shared] [-fsemantic-interposition|-fno-semantic-interposition] [-fbuiltin|-fno-builtin] [-fno-builtin-function] [-fhosted|-ffreestanding] [-E [-dM]|--emit-ir] [-I dir] [-D name[=value]] [-U name] [--sysroot dir] [-isystem dir] [-mmacosx-version-min=version] [-p <pass,pass,..>] [--opt-tier <tier>] [--regalloc <tier>] [--tune <cpu>] [--cpu-level <v1|v2|v3>] [--target-features <features>] [--isel-tier <tier>] [--isel <passes>] [--target <triple>] [-flto [-flto-partition=balanced|none] [--internalize <symbol,..>]] <input.c|input.i>... [-o <output>]
  keel opt [--mode speed|no-opt|balanced|full] [-O0|-O1|-O2|-O3|-Os] [-ffast-math|-fno-fast-math] [--opt-tier <tier>] [--target <triple>] [-p <pass,pass,..>] [-flto-partition=balanced|none] [--internalize <symbol,..>] <input.keel>... [-o <output.keel>]
  keel compile|cc|opt [--verify-each | --no-verify-each] [--opt-report <new-report.json>] <input> [-o <output>]
  keel compile|cc|opt [--opt-disable <pass,pass,..>] [--opt-bisect-limit <n>] [--opt-bisect-verbose] [--print-changed [--opt-function <name>]] <input>
  keel compile|cc [--codegen-report <new-report.json>] <input> [-o <output>]
  keel compile|cc [--codegen-threads <n>] <input> [-o <output>]
  keel cc [--frontend-threads <n>] <input> [-o <output>]
  keel cc -c [-j <n>] <input.c|input.i>...  (one .o per input)
  keel compile|cc [--emit-object] <input> -o <output.o>  (AArch64 Mach-O or AArch64/x86-64 ELF)
  keel run [cc options] [-L dir] [-l name] [-F dir] [-framework name] <input.c> [arguments]    compile C and run it in process (arm64 macOS)
  keel run [cc options] <input.c|.i|.o|.a>... -- [arguments]
  keel asm [--x86-syntax <intel|att>] [--target <triple>] [--cpu <baseline|apple-m5>] [--cpu-level <v1|v2|v3>] [--target-features <features>] <input.s> -o <output.o>
  keel asm [--x86-syntax <intel|att>] [--target <triple>] [--cpu <baseline|apple-m5>] [--cpu-level <v1|v2|v3>] [--target-features <features>] <input.s>... --out-dir <directory>
  keel asm-metrics [--target <triple>] [--cpu-level <v1|v2|v3>] [--target-features <features>] <input.s> [-o <metrics.json>]
  keel emulate [--max-steps N] <thumb.elf>
  keel disasm <input.o> [-o <output.txt>]  (Thumb ELF32, AArch64 or x86-64 Mach-O/ELF)
  keel link [--system] [--target <triple>] [-e entry] [-L DIR] [--rpath PATH] [--sysroot SDK] [-l NAME] [--dead-strip] [--icf] [-x] [--require-export SYMBOL] [--debug-map DIR] [--dsym PATH] <input.o|input.a|input.so>... -o executable
  keel archive [--target <triple>] -o <output.a> <member.o>...
  keel profile merge -o <output> <profile>...
  keel compile|cc [-fprofile-generate[=dir] | -fprofile-use=file] <input>
  keel cc --target thumbv7em-none-eabi [-mfloat-abi=soft|hard] [-S|-c|--emit-ir] input.c [-o output]
  keel cc|compile --target wasm32-unknown-unknown --emit-wasm [--export name]... <input> -o <output.wasm>
  Wasm memory: --wasm-memory-pages 1 --wasm-data-floor 1024 --wasm-stack-bottom 32768 --wasm-stack-top 65536
  Wasm: --wasm-opt basic opts into the bounded profile; no native optimization/debug flags.
  keel passes

  Native compilation targets the host unless --target is given.
  cc, asm and link also accept --target thumbv7em-none-eabi (freestanding C, EABI5).
  --target also accepts aarch64-unknown-linux-gnu (Linux AAPCS64/ELF) and the aliases x86_64-linux-gnu and aarch64-linux-gnu.
  --mode speed uses direct emission where supported and fast fallback, with no optional IR optimization.
  --mode no-opt (default), balanced and full select -O0, -O2 and -O3.
  -O0 disables optional IR optimization; -O1 favors compile time.
  -O2 balances optimization effort; -O3 uses the full pipeline; -O retains -O3 behavior.
  -Os favors size: less optional inlining/expansion and smaller native layout/epilogues.
  --schedule-pressure / --no-schedule-pressure override integer pressure scheduling (-O2/-O3 default).
  --place-blocks / --no-place-blocks override ordering blocks by estimated frequencies where no profile gives counts (-O2/-O3 default).
  --isel / --isel-tier and --regalloc override preset stages in either order.
  --isel-tier baseline|covers|trees|full: baseline runs no optional pass or cover; -O0 uses covers.
  --isel none|all|<term,..>: terms trees, folds, hints, covers or a cover name; -term turns one off (all,-x86-mask-test).
  Repeated explicit stage options use the last value.
  compile merges several inputs into one module, as a linker would combine their objects;
  --internalize then makes every other global definition local, so the optimizer sees the whole program.
  cc -flto --reuse-header-lexing reuses immutable header lexing across raw C inputs.
  cc -flto compiles several C files the same way: each to unoptimized IR, then merged into one output.
  -flto-partition=balanced optimizes the merged program in 8 units side by side, for a shorter build;
  -flto-partition=none (default) optimizes it whole. Both write one output.
  --opt-tier none|fast|basic|balanced|full|size controls IR optimization; -p overrides its pipeline in either order.
  opt without a level runs the -O tier.
  --opt-threads n sets the optimizer worker budget. Large modules default to
  up to 8 available workers. Use --opt-threads 1 for serial optimization.
  --frontend-threads n sets the C frontend worker budget. Large inputs default
  to at most 4 available workers. Raw C can preprocess on a second worker.
  Use --frontend-threads 1 for a serial frontend.
  --opt-bisect-limit n runs only the first n pass invocations (one per function, or one per module pass);
  --opt-bisect-verbose and --print-changed trace invocations and changed functions to stderr.
  fast runs bounded local/CFG cleanup and small single-stream sum reductions; allocator/selection defaults are independent.
  -fno-asynchronous-unwind-tables omits optional compiler-generated CFI.
  -funwind-tables requests tables independently; disable both to suppress both requests.
  Unwind flags do not change stack frames, debug info or explicit user assembly CFI.
  x86-64 stack alignment: -mstack-alignment=8 or -mpreferred-stack-boundary=3
  selects an 8-byte call boundary. Use =16 or =4 respectively for System V.
  -ffunction-sections and -fdata-sections give each ELF function or data object its own section,
  for the linker's --gc-sections; Mach-O output ignores them.
  Verification of C frontend output and after each pass defaults on with debug
  assertions or feature verify-each; --verify-each / --no-verify-each override
  this, and contradictory flags are rejected. IR text input and merged modules are
  always verified, and canonical restoration always runs.
  -f[no-]inline-functions, -f[no-]unroll-loops and -f[no-]tree-loop-vectorize
  set optional pass defaults; function optimize attributes override them.
  -fvectorize and -ftree-vectorize are loop-vectorization aliases, not SLP.
  Native cc accepts -f[no-]math-errno independently of -f[no-]fast-math.
  -march=x86-64[-v2|-v3] selects an x86 CPU baseline; do not combine with --cpu-level.
  Input files must remain unchanged during parsing.";

fn main() -> ExitCode {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fix_mmap_threshold();
    #[cfg(feature = "profile-with-tracy")]
    let _client = tracy_client::Client::start();
    profiling::register_thread!("keel");
    let mut args = std::env::args();
    let program = args.next().unwrap_or_default();
    let args = args.collect();
    let result = if link::is_ld(&program) {
        link::run_as_ld(args)
    } else {
        run(args)
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("keel: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Pin glibc's mmap threshold. Left dynamic, glibc raises it to the size of
/// each mapped block freed (up to 32 MiB), so later large buffers come from
/// the heap, where freed space below the top stays resident. Blocks of
/// 512 KiB and up stay mapped and return to the system when freed; smaller
/// values save little more memory and fault in more fresh pages. An explicit
/// `MALLOC_MMAP_THRESHOLD_` takes precedence.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn fix_mmap_threshold() {
    use std::ffi::c_int;
    const M_MMAP_THRESHOLD: c_int = -3;
    unsafe extern "C" {
        fn mallopt(param: c_int, value: c_int) -> c_int;
    }
    if std::env::var_os("MALLOC_MMAP_THRESHOLD_").is_none() {
        // SAFETY: mallopt only sets an allocator parameter, and this runs
        // before keel starts any thread.
        unsafe { mallopt(M_MMAP_THRESHOLD, 512 * 1024) };
    }
}

/// Intended final use of native C compilation output, independent of its format.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CLinkIntent {
    Executable,
    Shared,
}

/// Command-line flags shared by the subcommands.
#[derive(Clone, Default)]
struct Options {
    thumb_float_abi: Option<keel_codegen::thumb::FloatAbi>,
    input: Option<String>,
    /// Further inputs in command-line order.
    more_inputs: Vec<String>,
    /// `--internalize`: after merging, only these symbols stay global.
    internalize: Option<Vec<String>>,
    /// `-flto-partition=balanced`: optimize the merged program in units.
    partition: bool,
    /// `cc -flto`: compile every input C file as one module.
    lto: bool,
    output: Option<String>,
    opt_report: Option<String>,
    codegen_report: Option<String>,
    reuse_header_lexing: bool,
    /// `--codegen-threads`: native code generation threads, 1 for serial.
    codegen_threads: Option<std::num::NonZeroUsize>,
    frontend_threads: Option<std::num::NonZeroUsize>,
    fast_math: bool,
    profile: pgo::Mode,
    math_errno: Option<bool>,
    optimization_defaults: Vec<keel_ir::OptimizationOption>,
    optimization: keel_opt::OptimizationTier,
    optimization_level: Option<optimization::Level>,
    optimizer: keel_opt::OptimizeOptions,
    opt_threads: Option<std::num::NonZeroUsize>,
    /// The least inlining allowance; a merge sets it to its inputs' sum.
    inline_allowance: usize,
    /// What a round may add to one unit of a split program.
    inline_round_growth: Option<usize>,
    allocation: keel_codegen::regalloc::AllocationTier,
    call_sites: bool,
    selection: keel_codegen::SelectionOptions,
    pressure_schedule: Option<bool>,
    place_blocks: Option<bool>,
    #[cfg(feature = "experimental-regalloc")]
    remat: u8,
    tuning: keel_codegen::tuning::TuningCpu,
    x86_features: keel_asm::x86::Features,
    x86_options: crate::x86_options::X86Options,
    ir_lines: bool,
    emit_ir: bool,
    function_binding: Option<keel_c::FunctionBinding>,
    link_intent: Option<CLinkIntent>,
    x86_code_model: Option<keel_codegen::x86_64::CodeModel>,
    x86_stack_alignment: Option<keel_codegen::x86_64::StackAlignment>,
    function_sections: bool,
    data_sections: bool,
    unwind: unwind_options::UnwindOptions,
    emit_object: bool,
    compile_only: bool,
    jobs: Option<std::num::NonZeroUsize>,
    jobserver: Option<std::sync::Arc<jobserver::Jobserver>>,
    codegen_slots: Option<std::num::NonZeroUsize>,
    atomic_object: bool,
    emit_wasm: bool,
    wasm: wasm::Options,
    preprocess_only: bool,
    dump_macros: bool,
    freestanding: bool,
    no_builtin: bool,
    disabled_library_builtins: u64,
    no_decimal_snprintf: bool,
    sysroot: Option<std::path::PathBuf>,
    system_include_dirs: Vec<std::path::PathBuf>,
    no_standard_includes: bool,
    forced_includes: Vec<std::path::PathBuf>,
    macro_prefix_maps: Vec<(String, String)>,
    dependency_file: Option<String>,
    user_dependencies: bool,
    save_temps: bool,
    gnu11: bool,
    error_date_time: bool,
    warn_undefined: bool,
    frame_warning_limit: Option<usize>,
    c_language: keel_c::LanguageOptions,
    keep_frame_pointer: bool,
    no_sibling_calls: bool,
    conserve_stack: bool,
    function_alignment: Option<u32>,
    x86_no_sse: bool,
    x86_no_x87: bool,
    x86_skip_rax_setup: bool,
    x86_no_loop_alignment: bool,
    pic: bool,
    pie: bool,
    darwin_deployment: Option<String>,
    include_dirs: Vec<std::path::PathBuf>,
    defines: Vec<(String, Option<String>)>,
    passes: Option<Vec<String>>,
    target: Option<Target>,
}

impl Options {
    fn preprocessing_defines(&self) -> Vec<(String, Option<String>)> {
        let hosted = !self.freestanding && !self.target.is_some_and(Target::is_freestanding);
        let mut defines = vec![(
            "__STDC_HOSTED__".into(),
            Some(if hosted { "1" } else { "0" }.into()),
        )];
        if self.optimization != keel_opt::OptimizationTier::None {
            defines.push(("__OPTIMIZE__".into(), Some("1".into())));
        }
        if self.optimization == keel_opt::OptimizationTier::Size {
            defines.push(("__OPTIMIZE_SIZE__".into(), Some("1".into())));
        }
        if self.fast_math && self.math_errno != Some(true) {
            defines.push(("__FAST_MATH__".into(), Some("1".into())));
        }
        if self.pic || self.pie {
            for name in ["__PIC__", "__pic__"] {
                defines.push((name.into(), Some("2".into())));
            }
        }
        if self.pie {
            for name in ["__PIE__", "__pie__"] {
                defines.push((name.into(), Some("2".into())));
            }
        }
        if self.thumb_float_abi == Some(keel_codegen::thumb::FloatAbi::Hard) {
            defines.extend([
                ("__SOFTFP__".into(), None),
                ("__ARM_PCS".into(), None),
                ("__ARM_PCS_VFP".into(), Some("1".into())),
                ("__VFP_FP__".into(), Some("1".into())),
                ("__ARM_FP".into(), Some("4".into())),
            ]);
        }
        // Explicit -D/-U overrides compiler-provided macros.
        defines.extend(self.defines.iter().cloned());
        defines
    }

    fn library_builtins(&self) -> keel_c::LibraryBuiltins {
        let mut policy = if self.no_builtin {
            keel_c::LibraryBuiltins::disabled()
        } else {
            keel_c::LibraryBuiltins::hosted()
        };
        if !self.no_builtin
            && !self.no_decimal_snprintf
            && self.optimization == keel_opt::OptimizationTier::Full
        {
            policy = policy.with_decimal_snprintf();
        }
        for (index, builtin) in keel_c::LibraryBuiltin::ALL.into_iter().enumerate() {
            if self.disabled_library_builtins & (1 << index) != 0 {
                policy = policy.disable(builtin);
            }
        }
        if self.math_errno == Some(false) {
            policy = policy.without_math_errno();
        }
        policy
    }

    fn c_function_binding(&self) -> keel_c::FunctionBinding {
        self.function_binding.unwrap_or_else(|| {
            if self.link_intent == Some(CLinkIntent::Executable) {
                keel_c::FunctionBinding::NoSemanticInterposition
            } else {
                keel_c::FunctionBinding::SemanticInterposition
            }
        })
    }

    fn emission_options(&self) -> keel_codegen::EmissionOptions {
        let mut emission = keel_codegen::EmissionOptions::default();
        if self.optimization_level == Some(optimization::Level::Size) {
            emission.goal = keel_codegen::CodegenGoal::Size;
        }
        emission.backend_mode = if self.optimization_level == Some(optimization::Level::Speed) {
            keel_codegen::BackendMode::CompileSpeed
        } else {
            keel_codegen::BackendMode::Standard
        };
        emission.unwind_tables = self.unwind.policy();
        emission.x86_code_model = self.x86_code_model;
        emission.x86_stack_alignment = self.x86_stack_alignment;
        emission.x86_omit_frame_pointer = matches!(
            self.optimization_level,
            Some(optimization::Level::O2 | optimization::Level::O3)
        );
        emission.shared_library = match self.link_intent {
            Some(CLinkIntent::Shared) => true,
            Some(CLinkIntent::Executable) => false,
            None => self.pic,
        };
        emission.function_sections = self.function_sections;
        emission.data_sections = self.data_sections;
        emission.stack_frame_warning =
            self.frame_warning_limit.map(|limit| keel_codegen::StackFrameWarning {
                limit,
                report: |function, bytes, limit| {
                    batch_objects::diagnostic(format_args!("warning: {function}: stack frame of {bytes} bytes exceeds {limit} bytes [-Wframe-larger-than]"));
                },
            });
        let optimized = matches!(
            self.optimization_level,
            Some(optimization::Level::O2 | optimization::Level::O3)
        );
        emission.place_blocks = self.place_blocks.unwrap_or(optimized);
        emission.pressure_schedule = self.pressure_schedule.unwrap_or(optimized);
        emission
    }

    fn optimizer_options(&self) -> keel_opt::OptimizeOptions {
        self.optimizer.clone()
    }

    /// Whether code reaches code generation without optional IR passes, which
    /// could delete calls the C frontend would otherwise report.
    fn optimizes(&self) -> bool {
        self.passes
            .as_ref()
            .map_or(!self.optimization.pipeline().is_empty(), |names| {
                !names.is_empty()
            })
    }

    /// `-O0` runs no IR pass, but code generation still expands constant
    /// copies and fills of at most 32 bytes, so they do not call libc. The
    /// compile-speed preset and explicit pipelines keep the intrinsics.
    fn expands_small_memory(&self) -> bool {
        self.optimization == keel_opt::OptimizationTier::None
            && self.passes.is_none()
            && self.optimization_level != Some(optimization::Level::Speed)
    }

    /// Explicit pipelines override tier presets, independently of flag order.
    fn optimize(&self, module: &mut Module) -> Result<(), String> {
        self.optimize_with_schedule(module, None)
    }

    fn optimize_with_schedule<'batch>(
        &self,
        module: &mut Module,
        batch_schedule: Option<&'batch keel_util::workers::BorrowWorkers<'batch>>,
    ) -> Result<(), String> {
        if self.fast_math || !self.optimization_defaults.is_empty() {
            let mut changed = false;
            for function in &mut module.functions {
                let local = keel_ir::FunctionPolicy::resolve(&function.attrs)?;
                let defaults = self
                    .optimization_defaults
                    .iter()
                    .filter(|option| {
                        // Positive switches do not start optional optimization at O0.
                        self.optimizes()
                            || local.level.is_some()
                            || matches!(option,
                        keel_ir::OptimizationOption::Options(name) if name.starts_with("-fno-"))
                    })
                    .cloned();
                let mut requests = keel_ir::FunctionOptimization::new(defaults);
                requests.append(&function.attrs.optimize);
                changed |= requests != function.attrs.optimize;
                function.attrs.optimize = requests;
                let fast_math = local
                    .fast_math
                    .unwrap_or(self.fast_math || function.attrs.fast_math);
                changed |= function.attrs.fast_math != fast_math;
                function.attrs.fast_math = fast_math;
            }
            if changed {
                module.sync_function_attrs();
            }
        }
        let names: Vec<_> = self
            .passes
            .as_ref()
            .map(|names| names.iter().map(String::as_str).collect())
            .unwrap_or_else(|| self.optimization.pipeline().to_vec());
        self.run_optimization(module, &names, self.vector_target(), batch_schedule)?;
        // Bisection can skip the pass that does this.
        keel_opt::discard_inline_only(module);
        Ok(())
    }

    /// Whether the pipeline inlines ordinary calls of GNU `extern inline`
    /// functions. Merged modules could hold several copies of one body.
    fn inlines_gnu_bodies(&self) -> bool {
        self.passes.is_none()
            && !self.lto
            && matches!(
                self.optimization,
                keel_opt::OptimizationTier::Balanced | keel_opt::OptimizationTier::Full
            )
    }

    fn optimization_context(
        &self,
        target: keel_opt::VectorTarget,
    ) -> Result<keel_opt::OptimizationContext, String> {
        self.reject_unavailable_target()?;
        // Target-free `opt` also works on hosts with no code generation target.
        // Its legacy Portable policy needs neither host resolution nor features.
        if target == keel_opt::VectorTarget::Portable
            && self.target.is_none()
            && !self.x86_options.supplied()
            && self.x86_features.is_empty()
        {
            return Ok(target.into());
        }
        let selector = keel_codegen::tuning::TunedSelector {
            options: self.selection,
            cpu: self.tuning,
        };
        let selector = keel_codegen::x86_features::FeatureSelector {
            inner: &selector,
            features: self.x86_features,
        };
        let capabilities =
            keel_codegen::x86_features::vector_capabilities(self.target()?, &selector)
                .map_err(str::to_string)?;
        let mut context = keel_opt::OptimizationContext::new(target, capabilities);
        context.disable_memset_idiom = !self
            .library_builtins()
            .allows(keel_c::LibraryBuiltin::Memset);
        // Short copies can run before the kernel enables the FPU.
        context.scalar_memory_expansion =
            self.x86_code_model == Some(keel_codegen::x86_64::CodeModel::Kernel);
        Ok(context)
    }

    fn run_optimization<'batch>(
        &self,
        module: &mut Module,
        names: &[&str],
        target: keel_opt::VectorTarget,
        batch_schedule: Option<&'batch keel_util::workers::BorrowWorkers<'batch>>,
    ) -> Result<(), String> {
        let workers = batch_objects::optimizer_workers(self);
        let context = self.optimization_context(target)?;
        let mut trace = Vec::new();
        let pipeline = keel_opt::Pipeline::named(names)
            .map_err(|e| e.to_string())?
            .context(context)
            .options(self.optimizer_options())
            .workers(workers)
            .inline_allowance(self.inline_allowance)
            .inline_round_growth(self.inline_round_growth);
        let Some(path) = &self.opt_report else {
            if self.atomic_object && (self.optimizer.bisect_verbose || self.optimizer.print_changed)
            {
                let result = pipeline.trace(&mut trace).run(module);
                batch_objects::append_trace(&trace);
                return result.map_err(|e| e.to_string());
            }
            if let Some(borrow) = batch_schedule {
                return pipeline
                    .run_with_schedule(module, borrow)
                    .map_err(|e| e.to_string());
            }
            if let Some(jobserver) = &self.jobserver {
                return pipeline
                    .run_with_schedule(module, &|requested| jobserver.borrow(requested))
                    .map_err(|e| e.to_string());
            }
            return pipeline.run(module).map_err(|e| e.to_string());
        };
        let mut report = keel_opt::OptimizationReport::default();
        pipeline
            .report(&mut report)
            .run(module)
            .map_err(|e| e.to_string())?;
        write_new_report("optimization report", path, &report.to_json())
    }

    fn vector_target(&self) -> keel_opt::VectorTarget {
        match resolve_target(self.target).ok() {
            Some(Target::Aarch64AppleDarwin | Target::Aarch64LinuxGnu) => {
                keel_opt::VectorTarget::Aarch64Neon
            }
            Some(Target::X86_64LinuxGnu) => keel_opt::VectorTarget::X86Sse2,
            Some(Target::Wasm32UnknownUnknown | Target::Thumbv7emNoneEabi) | None => {
                keel_opt::VectorTarget::Portable
            }
        }
    }

    fn reject_unavailable_target(&self) -> Result<(), String> {
        if self.target == Some(Target::Wasm32UnknownUnknown) {
            return Err("unsupported target wasm32-unknown-unknown: public C, optimization and native output pipelines are unavailable".into());
        }
        Ok(())
    }

    fn target(&self) -> Result<Target, String> {
        self.reject_unavailable_target()?;
        let target = resolve_target(self.target)?;
        if target == Target::Thumbv7emNoneEabi {
            return Ok(target);
        }
        self.tuning
            .validate_target(target)
            .map_err(str::to_string)?;
        Ok(target)
    }

    fn preprocessing_sysroot(&self, target: Target) -> Result<Option<std::path::PathBuf>, String> {
        if let Some(root) = &self.sysroot {
            if !root.is_dir() {
                return Err(format!("sysroot is not a directory: {}", root.display()));
            }
            return Ok(Some(root.clone()));
        }
        if target != Target::Aarch64AppleDarwin {
            return Ok(None);
        }
        if let Some(root) = std::env::var_os("SDKROOT").filter(|s| !s.is_empty()) {
            let root = std::path::PathBuf::from(root);
            if !root.is_dir() {
                return Err(format!("SDKROOT is not a directory: {}", root.display()));
            }
            return Ok(Some(root));
        }
        if cfg!(target_os = "macos")
            && let Some(root) = link::macos_sdk()
            && root.is_dir()
        {
            return Ok(Some(root));
        }
        // Sources using only compiler headers can still compile without an SDK.
        Ok(None)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OptionCommand {
    AsmMetrics,
    Compile,
    Cc,
    Disasm,
    Opt,
}

fn option_name(raw: &str) -> &str {
    if let Some((name, _)) = raw.split_once('=') {
        match name {
            "--sysroot"
            | "-mmacosx-version-min"
            | "--code-model"
            | "-mstack-alignment"
            | "-mpreferred-stack-boundary"
            | "-march"
            | "--target"
            | "-std"
            | "-fmacro-prefix-map"
            | "-Wframe-larger-than"
            | "-Wimplicit-fallthrough"
            | "-falign-functions"
            | "-fprofile-generate"
            | "-fprofile-use"
            | "-ftrivial-auto-var-init" => return name,
            "-mcmodel" => return "--code-model",
            "-mtune" => return "--tune",
            "-fmin-function-alignment" => return "-falign-functions",
            _ => {}
        }
    }
    for (prefix, name) in [
        ("-Wp,-MMD,", "-Wp,-MMD"),
        ("-MF", "-MF"),
        ("-MT", "-MT"),
        ("-j", "-j"),
        ("-fno-builtin-", "-fno-builtin-function"),
        ("-I", "-I"),
        ("-D", "-D"),
        ("-U", "-U"),
    ] {
        if raw.starts_with(prefix) {
            return name;
        }
    }
    if optimization::Level::parse(raw).is_some() {
        return "-O";
    }
    raw
}

fn parse_options(args: &[String], command: OptionCommand) -> Result<Options, String> {
    parse_options_with(args, command, &mut |_, _| Ok(false))
}

// The run driver can consume its own arguments here, after any value
// belonging to the previous C option has already been consumed.
type ExtraArgs<'a> =
    dyn FnMut(&str, &mut std::slice::Iter<'_, String>) -> Result<bool, String> + 'a;

fn parse_options_with(
    args: &[String],
    command: OptionCommand,
    extra: &mut ExtraArgs<'_>,
) -> Result<Options, String> {
    // Like GCC and Clang, C compilations default to the GNU dialect.
    let mut opts = Options {
        gnu11: true,
        ..Options::default()
    };
    let mut warning_groups = c_warnings::Groups::default();
    let mut optimize_preset = None;
    let mut explicit_allocation = false;
    let mut explicit_selection = false;
    let mut pic_last = false;
    let mut supplied = Vec::new();
    let mut assembly_only = false;
    let c_compilation = command == OptionCommand::Cc;
    let codegen = matches!(command, OptionCommand::Cc | OptionCommand::Compile);
    let optimization = codegen || command == OptionCommand::Opt;
    if optimization {
        opts.jobserver = jobserver::Jobserver::from_env().map(std::sync::Arc::new);
    }
    let target_options = command != OptionCommand::Disasm;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let raw = arg.as_str();
        if extra(raw, &mut args)? {
            continue;
        }
        if c_compilation && warning_groups.parse(raw, &mut opts.c_language) {
            supplied.push(raw);
            continue;
        }
        let flag = option_name(raw);
        if c_compilation && C_DISABLED_WARNINGS.contains(&flag) {
            continue;
        }
        if flag.starts_with('-') {
            supplied.push(flag);
        }
        match flag {
            "-fprofile-generate" | "-fprofile-use" if codegen => {
                opts.profile
                    .set(flag, raw.split_once('=').map(|(_, value)| value))?;
            }
            "-mfloat-abi=hard" | "-mfloat-abi=soft" if c_compilation => {
                use keel_codegen::thumb::FloatAbi;
                opts.thumb_float_abi = Some(if flag == "-mfloat-abi=hard" {
                    FloatAbi::Hard
                } else {
                    FloatAbi::Soft
                });
            }
            "-c" if c_compilation => opts.compile_only = true,
            "-S" if c_compilation => assembly_only = true,
            "-j" if c_compilation => {
                let count = raw
                    .strip_prefix("-j")
                    .filter(|count| !count.is_empty())
                    .or_else(|| args.next().map(String::as_str))
                    .ok_or("`-j` needs a count")?;
                opts.jobs = Some(
                    count
                        .parse()
                        .map_err(|_| format!("`-j` needs a positive count, got `{count}`"))?,
                );
            }
            "-nostdinc" if c_compilation => opts.no_standard_includes = true,
            "-fsigned-char" if c_compilation => {
                opts.c_language.character_types.plain_char_signed = Some(true)
            }
            "-funsigned-char" if c_compilation => {
                opts.c_language.character_types.plain_char_signed = Some(false)
            }
            "-fshort-wchar" if c_compilation => opts.c_language.character_types.short_wchar = true,
            "-fno-short-wchar" if c_compilation => {
                opts.c_language.character_types.short_wchar = false
            }
            "-fno-delete-null-pointer-checks" if c_compilation => {
                opts.c_language.preserve_memory_faults = true
            }
            "-ftrivial-auto-var-init" if c_compilation => {
                opts.c_language.zero_auto_vars = match raw.strip_prefix("-ftrivial-auto-var-init=")
                {
                    Some("zero") => true,
                    Some("uninitialized") => false,
                    _ => {
                        return Err(
                            "`-ftrivial-auto-var-init` needs =zero or =uninitialized".into()
                        );
                    }
                };
            }
            "-include" if c_compilation => opts
                .forced_includes
                .push(args.next().ok_or("`-include` needs a header")?.into()),
            "-std" if c_compilation => {
                opts.gnu11 = match raw.strip_prefix("-std=") {
                    Some("gnu11") => true,
                    Some("c11") => false,
                    _ => return Err("`-std` needs =gnu11 or =c11".into()),
                };
            }
            "-fmacro-prefix-map" if c_compilation => {
                let (from, to) = raw
                    .strip_prefix("-fmacro-prefix-map=")
                    .and_then(|value| value.split_once('='))
                    .ok_or("`-fmacro-prefix-map` needs =OLD=NEW")?;
                opts.macro_prefix_maps.push((from.into(), to.into()));
            }
            "-Wp,-MMD" if c_compilation => {
                let path = raw
                    .strip_prefix("-Wp,-MMD,")
                    .ok_or("`-Wp,-MMD` needs one dependency path")?;
                if path.is_empty() || path.contains(',') {
                    return Err("`-Wp,-MMD` needs one dependency path".into());
                }
                opts.dependency_file = Some(path.into());
            }
            "-MMD" if c_compilation => opts.user_dependencies = true,
            "-MD" if c_compilation => {
                return Err("`-MD` is unsupported; `-MMD` records non-system dependencies".into());
            }
            "-MF" | "-MT" if c_compilation => {
                return Err(format!(
                    "`{flag}` is unsupported; `-MMD` uses the object's name"
                ));
            }
            "-save-temps=obj" if c_compilation => opts.save_temps = true,
            "-Werror=strict-prototypes" if c_compilation => {
                opts.c_language.error_strict_prototypes = true
            }
            "-Werror=incompatible-pointer-types" if c_compilation => {
                opts.c_language.error_incompatible_pointers = true
            }
            "-Werror=designated-init" if c_compilation => {
                opts.c_language.error_designated_init = true
            }
            "-Werror=date-time" if c_compilation => opts.error_date_time = true,
            "-Wundef" if c_compilation => opts.warn_undefined = true,
            "-Wvla" if c_compilation => opts.c_language.warn_vla = true,
            "-Wmissing-declarations" if c_compilation => {
                opts.c_language.warn_missing_declarations = true
            }
            "-Wmissing-prototypes" if c_compilation => {
                opts.c_language.warn_missing_prototypes = true
            }
            "-Wimplicit-fallthrough" if c_compilation => {
                warning_groups.fallthrough =
                    Some(match raw {
                        "-Wimplicit-fallthrough" | "-Wimplicit-fallthrough=5" => true,
                        "-Wimplicit-fallthrough=0" => false,
                        _ => return Err(
                            "fallthrough warning levels with comment annotations are unsupported"
                                .into(),
                        ),
                    });
            }
            "-Wno-implicit-fallthrough" if c_compilation => {
                warning_groups.fallthrough = Some(false)
            }
            "-Wframe-larger-than" if c_compilation => {
                let bytes = raw.strip_prefix("-Wframe-larger-than=").unwrap_or_default();
                opts.frame_warning_limit = Some(bytes.parse().map_err(|_| {
                    "`-Wframe-larger-than` requires a nonnegative byte count".to_string()
                })?);
            }
            "-Wno-frame-larger-than" if c_compilation => opts.frame_warning_limit = None,
            // Undeclared functions and unsupported driver options are always errors.
            "-Werror=implicit-function-declaration"
            | "-Werror=unknown-warning-option"
            | "-Werror=ignored-optimization-argument"
            | "-Werror=option-ignored"
            | "-Werror=unused-command-line-argument"
                if c_compilation => {}
            "-fno-omit-frame-pointer" if c_compilation => opts.keep_frame_pointer = true,
            "-fomit-frame-pointer" if c_compilation => opts.keep_frame_pointer = false,
            "-fno-optimize-sibling-calls" if c_compilation => opts.no_sibling_calls = true,
            "-foptimize-sibling-calls" if c_compilation => opts.no_sibling_calls = false,
            "-fconserve-stack" if c_compilation => opts.conserve_stack = true,
            "-mno-sse" | "-mno-sse2" if c_compilation => opts.x86_no_sse = true,
            "-mno-80387" | "-mno-fp-ret-in-387" if c_compilation => opts.x86_no_x87 = true,
            "-mskip-rax-setup" if c_compilation => opts.x86_skip_rax_setup = true,
            "-falign-loops=1" if c_compilation => opts.x86_no_loop_alignment = true,
            "-fPIC" if c_compilation => {
                opts.pic = true;
                opts.pie = false;
                pic_last = true;
            }
            "-fPIE" if c_compilation => {
                opts.pie = true;
                opts.pic = false;
                pic_last = true;
            }
            "-fno-PIE" if c_compilation => {
                opts.pie = false;
                if !opts.pic {
                    pic_last = false;
                }
            }
            "-mno-avx" if c_compilation => opts.x86_options.push_features("-avx"),
            "-falign-functions" if c_compilation => {
                let align = raw
                    .split_once('=')
                    .and_then(|(_, value)| value.parse::<u32>().ok())
                    .filter(|a| a.is_power_of_two() && *a <= keel_ir::MAX_DATA_ALIGN)
                    .ok_or("function alignment needs a supported power of two in bytes")?;
                opts.function_alignment = Some(align);
            }
            // These requests match the compiler's existing policy.
            "-fno-common"
            | "-fno-strict-aliasing"
            | "-fno-strict-overflow"
            | "-fstrict-flex-arrays=3"
            | "-fno-allow-store-data-races"
            | "-fintegrated-as"
            | "-m64"
            | "-mno-red-zone"
            | "-mno-mmx"
            | "-mno-3dnow"
            | "-fno-stack-protector"
            | "-fno-stack-clash-protection"
            | "-fno-stack-check"
            | "-fcf-protection=none"
            | "-falign-jumps=1"
                if c_compilation => {}
            "--reuse-header-lexing" if c_compilation => opts.reuse_header_lexing = true,
            "-fbuiltin" if c_compilation => opts.no_builtin = false,
            "-ffast-math" if optimization => {
                opts.fast_math = true;
                opts.math_errno = Some(false);
            }
            "-fno-fast-math" if optimization => {
                opts.fast_math = false;
                opts.math_errno = Some(true);
            }
            "-fmath-errno" if c_compilation => opts.math_errno = Some(true),
            "-fno-math-errno" if c_compilation => opts.math_errno = Some(false),
            "-finline-functions"
            | "-fno-inline-functions"
            | "-finline"
            | "-fno-inline"
            | "-funroll-loops"
            | "-fno-unroll-loops"
            | "-ftree-vectorize"
            | "-fno-tree-vectorize"
            | "-ftree-loop-vectorize"
            | "-fno-tree-loop-vectorize"
            | "-fvectorize"
            | "-fno-vectorize"
                if optimization =>
            {
                opts.optimization_defaults
                    .push(keel_ir::OptimizationOption::Options(raw.into()));
            }
            "-march" if optimization => {
                let name = raw
                    .strip_prefix("-march=")
                    .or_else(|| args.next().map(String::as_str))
                    .ok_or("`-march` needs x86-64, x86-64-v2 or x86-64-v3")?;
                let level = match name {
                    "x86-64" => "v1",
                    "x86-64-v2" => "v2",
                    "x86-64-v3" => "v3",
                    _ => {
                        return Err(format!(
                            "unsupported architecture `{name}`; expected x86-64, x86-64-v2 or x86-64-v3"
                        ));
                    }
                };
                opts.x86_options.set_arch_level(level)?;
            }
            "-mstack-alignment" | "-mpreferred-stack-boundary" if codegen => {
                use keel_codegen::x86_64::StackAlignment;
                let value = raw.split_once('=').map(|(_, value)| value);
                opts.x86_stack_alignment = Some(match (flag, value) {
                    ("-mstack-alignment", Some("8"))
                    | ("-mpreferred-stack-boundary", Some("3")) => StackAlignment::Align8,
                    ("-mstack-alignment", Some("16"))
                    | ("-mpreferred-stack-boundary", Some("4")) => StackAlignment::Align16,
                    ("-mstack-alignment", _) => {
                        return Err("`-mstack-alignment` needs =8 or =16".into());
                    }
                    _ => return Err("`-mpreferred-stack-boundary` needs =3 or =4".into()),
                });
            }
            "-fno-builtin" if c_compilation => opts.no_builtin = true,
            "-ffreestanding" if c_compilation => {
                opts.freestanding = true;
                opts.no_builtin = true;
            }
            "-fhosted" if c_compilation => {
                opts.freestanding = false;
                opts.no_builtin = false;
            }
            "-fno-builtin-function" if c_compilation => {
                let name = raw.strip_prefix("-fno-builtin-").unwrap_or_default();
                if name == "snprintf" {
                    opts.no_decimal_snprintf = true;
                    continue;
                }
                let Some(index) = keel_c::LibraryBuiltin::ALL
                    .iter()
                    .position(|builtin| builtin.name() == name)
                else {
                    let names = keel_c::LibraryBuiltin::ALL.map(keel_c::LibraryBuiltin::name);
                    return Err(format!(
                        "unsupported builtin opt-out `{raw}`; expected snprintf, {}",
                        names.join(", ")
                    ));
                };
                opts.disabled_library_builtins |= 1 << index;
            }
            "--emit-wasm" if codegen => opts.emit_wasm = true,
            "--wasm-opt" if codegen => {
                if args.next().map(String::as_str) != Some("basic") {
                    return Err("`--wasm-opt` needs basic".into());
                }
                opts.wasm.basic = true;
            }
            "--export" if codegen => opts.wasm.exports.push(
                args.next()
                    .ok_or("`--export` needs a function name")?
                    .clone(),
            ),
            "--wasm-memory-pages"
            | "--wasm-data-floor"
            | "--wasm-stack-bottom"
            | "--wasm-stack-top"
                if codegen =>
            {
                let value = args
                    .next()
                    .ok_or_else(|| format!("`{flag}` needs a decimal u32"))?;
                opts.wasm.set_number(flag, value)?;
            }
            "-I" | "-D" | "-U" if c_compilation => {
                let value = if raw.len() > 2 {
                    raw[2..].to_string()
                } else {
                    args.next()
                        .ok_or_else(|| format!("`{flag}` needs a value"))?
                        .clone()
                };
                match flag {
                    "-I" => opts.include_dirs.push(value.into()),
                    "-D" => {
                        let (name, body) = value.split_once('=').unwrap_or((&value, "1"));
                        opts.defines.push((name.into(), Some(body.into())));
                    }
                    _ => opts.defines.push((value, None)),
                }
            }
            "--sysroot" | "-isysroot" if c_compilation => {
                let value = raw
                    .strip_prefix("--sysroot=")
                    .map(str::to_string)
                    .or_else(|| args.next().cloned())
                    .ok_or("`--sysroot` needs a directory")?;
                if value.is_empty() {
                    return Err("`--sysroot` needs a nonempty directory".into());
                }
                opts.sysroot = Some(value.into());
            }
            "-isystem" if c_compilation => opts
                .system_include_dirs
                .push(args.next().ok_or("`-isystem` needs a directory")?.into()),
            "-mmacosx-version-min" if c_compilation => {
                opts.darwin_deployment = Some(
                    raw.split_once('=')
                        .map(|(_, v)| v.to_string())
                        .or_else(|| args.next().cloned())
                        .ok_or("`-mmacosx-version-min` needs a version")?,
                )
            }
            "-dM" if c_compilation => {
                opts.dump_macros = true;
                opts.preprocess_only = true;
            }
            "-E" if c_compilation => opts.preprocess_only = true,
            "-o" => opts.output = Some(args.next().ok_or("`-o` needs a file")?.clone()),
            "--verify-each" | "--no-verify-each" if optimization => {
                let policy = if flag == "--verify-each" {
                    keel_opt::VerificationPolicy::Enabled
                } else {
                    keel_opt::VerificationPolicy::Disabled
                };
                if opts.optimizer.verification != keel_opt::VerificationPolicy::Default
                    && opts.optimizer.verification != policy
                {
                    return Err(
                        "`--verify-each` and `--no-verify-each` are mutually exclusive".into(),
                    );
                }
                opts.optimizer.verification = policy;
            }
            "--opt-disable" if optimization => {
                let names = args.next().ok_or("`--opt-disable` needs a pass list")?;
                opts.optimizer
                    .disabled
                    .extend(names.split(',').map(str::to_string));
            }
            "--opt-threads" if optimization => {
                let count = args.next().ok_or("`--opt-threads` needs a count")?;
                opts.opt_threads = Some(count.parse().map_err(|_| {
                    format!("`--opt-threads` needs a positive count, not `{count}`")
                })?);
            }
            "--frontend-threads" if c_compilation => {
                let count = args.next().ok_or("`--frontend-threads` needs a count")?;
                opts.frontend_threads = Some(count.parse().map_err(|_| {
                    format!("`--frontend-threads` needs a positive count, not `{count}`")
                })?);
            }
            "--opt-bisect-limit" if optimization => {
                let limit = args
                    .next()
                    .and_then(|n| n.parse().ok())
                    .ok_or("`--opt-bisect-limit` needs a decimal invocation count")?;
                opts.optimizer.bisect_limit = Some(limit);
            }
            "--opt-bisect-verbose" if optimization => opts.optimizer.bisect_verbose = true,
            "--print-changed" if optimization => opts.optimizer.print_changed = true,
            "--opt-function" if optimization => {
                let name = args
                    .next()
                    .ok_or("`--opt-function` needs a function name")?;
                opts.optimizer.print_function = Some(name.clone());
            }
            "--opt-report" | "--codegen-report"
                if codegen || (optimization && flag == "--opt-report") =>
            {
                let path = args.next().ok_or(format!("`{flag}` needs a file"))?;
                if path.is_empty() || path == "-" {
                    return Err(format!("`{flag}` needs a nonempty file path (not stdout)"));
                }
                let report = if flag == "--opt-report" {
                    &mut opts.opt_report
                } else {
                    &mut opts.codegen_report
                };
                if report.replace(path.clone()).is_some() {
                    return Err(format!("`{flag}` may only be specified once"));
                }
            }
            "-O" if optimization => {
                let level = optimization::Level::parse(raw).expect("normalized optimization flag");
                opts.optimization = level.optimization();
                opts.optimization_level = Some(level);
                optimize_preset = Some(level);
            }
            "--mode" if optimization => {
                let level = args
                    .next()
                    .and_then(|value| optimization::Level::from_mode(value))
                    .ok_or("`--mode` needs speed, no-opt, balanced or full")?;
                opts.optimization = level.optimization();
                opts.optimization_level = Some(level);
                optimize_preset = Some(level);
            }
            "--opt-tier" if optimization => {
                opts.optimization = match args.next().map(String::as_str) {
                    Some("none") => keel_opt::OptimizationTier::None,
                    Some("fast") => keel_opt::OptimizationTier::Fast,
                    Some("basic") => keel_opt::OptimizationTier::Basic,
                    Some("full") => keel_opt::OptimizationTier::Full,
                    Some("balanced") => keel_opt::OptimizationTier::Balanced,
                    Some("size") => keel_opt::OptimizationTier::Size,
                    _ => {
                        return Err(
                            "`--opt-tier` needs none, fast, basic, balanced, full, or size".into(),
                        );
                    }
                };
            }
            "--remat" if codegen => {
                #[cfg(not(feature = "experimental-regalloc"))]
                return Err("--remat requires experimental-regalloc".into());
                #[cfg(feature = "experimental-regalloc")]
                {
                    opts.remat = match args.next().map(String::as_str) {
                        Some("constants") => 1,
                        Some("stack") => 2,
                        Some("all") => 3,
                        Some("pressure") => 7,
                        Some("null") => 8,
                        _ => {
                            return Err(
                                "--remat needs constants, stack, all, pressure, or null".into()
                            );
                        }
                    };
                }
            }
            "--schedule-pressure" if codegen => opts.pressure_schedule = Some(true),
            "--no-schedule-pressure" if codegen => opts.pressure_schedule = Some(false),
            "--place-blocks" if codegen => opts.place_blocks = Some(true),
            "--no-place-blocks" if codegen => opts.place_blocks = Some(false),
            "--regalloc" if codegen => {
                explicit_allocation = true;
                opts.allocation = match args.next().map(String::as_str) {
                    Some("fast") => keel_codegen::regalloc::AllocationTier::Fast,
                    #[cfg(feature = "experimental-regalloc")]
                    Some("local") => keel_codegen::regalloc::AllocationTier::Local,
                    #[cfg(feature = "experimental-regalloc")]
                    Some("split") => keel_codegen::regalloc::AllocationTier::Split,
                    #[cfg(feature = "experimental-regalloc")]
                    Some("adaptive") => keel_codegen::regalloc::AllocationTier::Adaptive,
                    Some("full") => keel_codegen::regalloc::AllocationTier::Full,
                    Some("compact") => keel_codegen::regalloc::AllocationTier::Compact,
                    Some("bounded") => keel_codegen::regalloc::AllocationTier::Bounded,
                    _ => return Err("`--regalloc` needs fast, full, compact or bounded (local/split/adaptive require experimental-regalloc)".into()),
                };
            }
            "--isel-tier" if codegen => {
                let tier = match args.next().map(String::as_str) {
                    Some("baseline") => keel_codegen::SelectionTier::Baseline,
                    Some("covers") => keel_codegen::SelectionTier::Covers,
                    Some("trees") => keel_codegen::SelectionTier::Trees,
                    Some("full") => keel_codegen::SelectionTier::Full,
                    _ => return Err("`--isel-tier` needs baseline, covers, trees, or full".into()),
                };
                opts.selection = tier.options();
                explicit_selection = true;
            }
            "-funwind-tables"
            | "-fno-unwind-tables"
            | "-fasynchronous-unwind-tables"
            | "-fno-asynchronous-unwind-tables"
                if codegen =>
            {
                opts.unwind.set(flag)
            }
            "-ffunction-sections" if codegen => opts.function_sections = true,
            "-fno-function-sections" if c_compilation => opts.function_sections = false,
            "-flto" if c_compilation => opts.lto = true,
            "-flto-partition=balanced" if optimization => opts.partition = true,
            "-flto-partition=none" if optimization => opts.partition = false,
            _ if optimization && flag.starts_with("-flto-partition") => {
                return Err(format!(
                    "`{flag}`: expected `-flto-partition=balanced` or `-flto-partition=none`"
                ));
            }
            "-fdata-sections" if codegen => opts.data_sections = true,
            "-fno-data-sections" if c_compilation => opts.data_sections = false,
            "-g" if codegen => {
                opts.ir_lines = true;
                opts.c_language.line_tables_only = false;
            }
            "-gline-tables-only" | "-g0" if c_compilation => {
                opts.ir_lines = false;
                opts.c_language.line_tables_only = raw != "-g0";
            }
            "--emit-ir" if c_compilation => opts.emit_ir = true,
            "--code-model" if codegen => {
                if opts.x86_code_model.is_some() && !raw.starts_with("-mcmodel=") {
                    return Err("`--code-model` may only be supplied once".into());
                }
                let name = raw
                    .split_once('=')
                    .map(|(_, name)| name)
                    .or_else(|| args.next().map(String::as_str));
                opts.x86_code_model = Some(match name {
                    Some("pic") => keel_codegen::x86_64::CodeModel::PositionIndependent,
                    Some("small") => keel_codegen::x86_64::CodeModel::Small,
                    Some("kernel") => keel_codegen::x86_64::CodeModel::Kernel,
                    Some("medium" | "large") => return Err("medium and large code models are not implemented; use pic, small or kernel".into()),
                    _ => return Err("`--code-model` needs pic, small or kernel".into()),
                });
                pic_last = false;
            }
            "--link-intent" if c_compilation => {
                opts.link_intent = Some(match args.next().map(String::as_str) {
                    Some("executable") => CLinkIntent::Executable,
                    Some("shared") => CLinkIntent::Shared,
                    _ => return Err("`--link-intent` needs executable or shared".into()),
                });
            }
            "-fsemantic-interposition" if c_compilation => {
                opts.function_binding = Some(keel_c::FunctionBinding::SemanticInterposition)
            }
            "-fno-semantic-interposition" if c_compilation => {
                opts.function_binding = Some(keel_c::FunctionBinding::NoSemanticInterposition)
            }
            "--emit-object" if codegen => opts.emit_object = true,
            "--codegen-threads" if codegen => {
                let n = args.next().ok_or("`--codegen-threads` needs a count")?;
                opts.codegen_threads = Some(n.parse().map_err(|_| {
                    format!("`--codegen-threads` needs a positive count, not `{n}`")
                })?);
            }
            "--isel" if codegen => {
                explicit_selection = true;
                let passes = args.next().ok_or(ISEL_PASSES)?;
                opts.selection = selection_passes(passes)?;
            }
            "--cpu-level" if target_options => {
                opts.x86_options
                    .set_level(args.next().ok_or("--cpu-level needs v1, v2 or v3")?)?;
            }
            "--target-features" if target_options => {
                opts.x86_options.push_features(
                    args.next()
                        .ok_or("--target-features needs a feature list or none")?,
                );
            }
            "--tune" if codegen => {
                let name = raw
                    .strip_prefix("-mtune=")
                    .or_else(|| args.next().map(String::as_str))
                    .ok_or("`--tune` needs generic or apple-m5")?;
                opts.tuning = keel_codegen::tuning::TuningCpu::from_name(name)
                    .ok_or("unknown tuning CPU; expected generic or apple-m5")?;
            }
            "--target" if target_options => {
                let triple = raw
                    .strip_prefix("--target=")
                    .or_else(|| args.next().map(String::as_str))
                    .ok_or("`--target` needs a target triple")?;
                opts.target = Some(parse_target(triple)?);
            }
            "-p" if optimization => {
                let list = args.next().ok_or("`-p` needs a list of passes")?;
                opts.passes = Some(list.split(',').map(|s| s.trim().to_string()).collect());
            }
            "--internalize" if optimization => {
                let list = args
                    .next()
                    .ok_or("`--internalize` needs a list of symbols")?;
                opts.internalize = Some(list.split(',').map(str::to_string).collect());
            }
            _ if flag.starts_with('-') => return Err(format!("unknown flag `{flag}`\n{USAGE}")),
            _ if opts.input.is_none() => opts.input = Some(arg.clone()),
            _ if optimization => opts.more_inputs.push(arg.clone()),
            _ => return Err(format!("unexpected argument `{arg}`\n{USAGE}")),
        }
    }
    let independent_objects = opts.compile_only && !opts.lto && !opts.more_inputs.is_empty();
    if !opts.lto && !opts.more_inputs.is_empty() && (assembly_only || opts.preprocess_only) {
        let flag = if assembly_only { "-S" } else { "-E/-dM" };
        return Err(format!("`{flag}` is unsupported with several inputs"));
    }
    if assembly_only && opts.target != Some(Target::Thumbv7emNoneEabi) {
        return Err(format!("unknown flag `-S`\n{USAGE}"));
    }
    if independent_objects {
        if opts.output.is_some() {
            return Err("cannot use `-o` with `-c` and several inputs".into());
        }
        for (flag, used) in [
            ("--emit-ir", opts.emit_ir),
            ("--emit-wasm", opts.emit_wasm),
            ("--opt-report", opts.opt_report.is_some()),
            ("--codegen-report", opts.codegen_report.is_some()),
            ("--reuse-header-lexing", opts.reuse_header_lexing),
            ("-Wp,-MMD,FILE", opts.dependency_file.is_some()),
        ] {
            if used {
                return Err(format!(
                    "`{flag}` is unsupported with `-c` and several inputs"
                ));
            }
        }
    }
    if opts.jobs.is_some()
        && (!opts.compile_only || opts.lto || opts.preprocess_only || opts.emit_wasm)
    {
        return Err("`-j` requires independent native `-c` output".into());
    }
    opts.emit_object |= opts.compile_only && !opts.preprocess_only;
    if !independent_objects && opts.compile_only && opts.emit_object && opts.output.is_none() {
        opts.output = opts.input.as_deref().and_then(batch_objects::object_name);
    }
    if opts.user_dependencies && opts.dependency_file.is_some() {
        return Err("`-MMD` and `-Wp,-MMD,FILE` cannot be combined".into());
    }
    if opts.user_dependencies && !independent_objects {
        let output = opts
            .output
            .as_deref()
            .filter(|_| opts.emit_object)
            .ok_or("`-MMD` needs native object output")?;
        opts.dependency_file = Some(batch_objects::dependency_name(output));
    }
    if !independent_objects && (opts.dependency_file.is_some() || opts.save_temps) {
        let (Some(input), Some(output)) = (&opts.input, &opts.output) else {
            return Err("dependency and temporary files require an input and object output".into());
        };
        if !opts.emit_object || opts.emit_wasm || opts.lto || input.ends_with(".i") {
            return Err(
                "dependency and temporary files require one raw C source and native object output"
                    .into(),
            );
        }
        let mut artifacts = vec![std::path::PathBuf::from(input), output.into()];
        if opts.save_temps {
            let object = std::path::Path::new(output);
            artifacts.extend([object.with_extension("i"), object.with_extension("s")]);
        }
        if let Some(path) = &opts.dependency_file {
            artifacts.push(path.into());
        }
        let mut resolved = std::collections::HashSet::new();
        for path in artifacts {
            if !resolved.insert(report_destination(&path)?) {
                return Err(format!(
                    "{} conflicts with another input or output",
                    path.display()
                ));
            }
        }
    }
    if let Some(flag) = supplied.iter().find(|&&flag| {
        matches!(
            flag,
            "-m64"
                | "-mno-sse"
                | "-mno-sse2"
                | "-mno-80387"
                | "-mno-fp-ret-in-387"
                | "-mskip-rax-setup"
                | "-mno-red-zone"
                | "-mno-mmx"
                | "-mno-3dnow"
        )
    }) && opts.target()? != Target::X86_64LinuxGnu
    {
        return Err(format!("`{flag}` requires x86_64-unknown-linux-gnu"));
    }
    if opts.x86_skip_rax_setup && !opts.x86_no_sse {
        return Err("`-mskip-rax-setup` requires SSE-disabled integer variadic calls".into());
    }
    opts.x86_features = opts.x86_options.resolve()?;
    if opts.x86_options.supplied() && opts.target()? != Target::X86_64LinuxGnu {
        return Err("x86 target features require x86_64-unknown-linux-gnu".into());
    }
    if opts.x86_code_model.is_some() && opts.target()? != Target::X86_64LinuxGnu {
        return Err("x86 code model requires x86_64-unknown-linux-gnu".into());
    }
    if (opts.pic || opts.pie) && opts.target()? == Target::X86_64LinuxGnu {
        if opts.x86_code_model == Some(keel_codegen::x86_64::CodeModel::Kernel) {
            let flag = if opts.pic { "-fPIC" } else { "-fPIE" };
            return Err(format!(
                "`{flag}` is incompatible with the kernel code model"
            ));
        }
        if opts.x86_code_model.is_none() || pic_last {
            opts.x86_code_model = Some(keel_codegen::x86_64::CodeModel::PositionIndependent);
        }
    }
    if opts.x86_stack_alignment.is_some() && opts.target()? != Target::X86_64LinuxGnu {
        return Err("x86 stack alignment requires x86_64-unknown-linux-gnu".into());
    }
    if matches!(
        opts.x86_code_model,
        Some(keel_codegen::x86_64::CodeModel::Small | keel_codegen::x86_64::CodeModel::Kernel)
    ) && opts.link_intent == Some(CLinkIntent::Shared)
    {
        return Err("static code model requires a statically linked executable image".into());
    }
    if opts.thumb_float_abi.is_some() && opts.target != Some(Target::Thumbv7emNoneEabi) {
        return Err("-mfloat-abi requires a Thumb target".into());
    }
    wasm::validate_options(&opts, &supplied)?;
    if opts.target == Some(Target::Thumbv7emNoneEabi) {
        if !c_compilation {
            return Err("Thumb compilation requires the cc command".into());
        }
        thumb::validate_options(&opts, &supplied, assembly_only)?;
        opts.freestanding = true;
        opts.no_builtin = true;
    }
    if !opts.emit_wasm {
        opts.reject_unavailable_target()?;
    }
    // Explicit selectors override the convenience preset regardless of order.
    // IR tier changes and explicit pipelines do not reset selection.
    if let Some(level) = optimize_preset {
        opts.call_sites = !explicit_allocation && level.call_sites();
        if !explicit_selection {
            opts.selection = level.selection().options();
        }
        if !explicit_allocation {
            opts.allocation = level.allocation();
        }
    }
    // Keep rematerialization experiments on their existing base allocator unless
    // the user explicitly selects another one. Segment edits prevent recipe substitution.
    #[cfg(feature = "experimental-regalloc")]
    if opts.remat != 0 {
        opts.call_sites = false;
    }
    #[cfg(feature = "experimental-regalloc")]
    if opts.remat != 0
        && !explicit_allocation
        && matches!(
            opts.allocation,
            keel_codegen::regalloc::AllocationTier::Bounded
                | keel_codegen::regalloc::AllocationTier::Compact
        )
    {
        opts.allocation = keel_codegen::regalloc::AllocationTier::Full;
    }
    #[cfg(feature = "experimental-regalloc")]
    if opts.remat & (4 | 8) != 0
        && !matches!(
            opts.allocation,
            keel_codegen::regalloc::AllocationTier::Fast
                | keel_codegen::regalloc::AllocationTier::Full
        )
    {
        return Err(if opts.remat & 8 != 0 {
            "--remat null requires --regalloc fast or full"
        } else {
            "--remat pressure requires --regalloc fast or full"
        }
        .into());
    }
    if opts.optimizer.print_function.is_some() && !opts.optimizer.print_changed {
        return Err("`--opt-function` needs `--print-changed`".into());
    }
    if opts.fast_math && (opts.emit_wasm || opts.target == Some(Target::Wasm32UnknownUnknown)) {
        return Err("`-ffast-math` currently requires a native target".into());
    }
    if opts.emit_ir && opts.emit_object {
        return Err("`--emit-ir` and `--emit-object` are mutually exclusive".into());
    }
    if opts.codegen_report.is_some() && opts.emit_ir {
        return Err("`--codegen-report` cannot be used with `--emit-ir`".into());
    }
    let mut reports = Vec::new();
    for (flag, label, report) in [
        ("--opt-report", "optimization report", &opts.opt_report),
        ("--codegen-report", "codegen report", &opts.codegen_report),
    ] {
        let Some(report) = report else { continue };
        if opts.preprocess_only {
            return Err(format!("`{flag}` cannot be used with preprocessing only"));
        }
        let path = std::path::Path::new(report);
        if path.symlink_metadata().is_ok() {
            return Err(format!("{label} {report}: file already exists"));
        }
        let resolved_report = report_destination(path)?;
        for other in [&opts.input, &opts.output]
            .into_iter()
            .flatten()
            .chain(&opts.more_inputs)
        {
            if report_destination(std::path::Path::new(other))? == resolved_report {
                return Err(format!("{label} path conflicts with input or output"));
            }
        }
        if reports.contains(&resolved_report) {
            return Err("`--opt-report` and `--codegen-report` need different files".into());
        }
        reports.push(resolved_report);
    }
    warning_groups.apply(&mut opts.c_language);
    Ok(opts)
}

/// Writes a report to a new file. Never overwrites an input, output, previous
/// report, symlink, or device: path conflicts are checked before compilation,
/// and create_new also guards races.
fn write_new_report(label: &str, path: &str, text: &str) -> Result<(), String> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| format!("{label} {path}: {e}"))?;
    file.write_all(text.as_bytes())
        .map_err(|e| format!("{label} {path}: {e}"))
}

const ISEL_PASSES: &str = "`--isel` needs none, all, or a list of trees, folds, hints, covers and cover names, each optionally prefixed with `-`";

/// Parses an `--isel` list. Terms apply left to right on top of Baseline
/// selection, which runs nothing optional: `all` turns everything on,
/// `covers` every cover, and a leading `-` turns a term off.
fn selection_passes(passes: &str) -> Result<keel_codegen::SelectionOptions, String> {
    use keel_codegen::cover::{Cover, CoverSet};
    let mut selection = keel_codegen::SelectionOptions::BASELINE;
    if passes == "none" {
        return Ok(selection);
    }
    for pass in passes.split(',') {
        let (on, name) = match pass.strip_prefix('-') {
            Some(name) => (false, name),
            None => (true, pass),
        };
        match name {
            "all" if on => selection = keel_codegen::SelectionOptions::ALL,
            "trees" => selection.trees = on,
            "folds" => selection.folded_operands = on,
            "hints" => selection.register_hints = on,
            "covers" => selection.covers = if on { CoverSet::ALL } else { CoverSet::NONE },
            _ => {
                let Some(cover) = Cover::from_name(name) else {
                    return Err(format!("unknown selection pass `{pass}`; {ISEL_PASSES}"));
                };
                if on {
                    selection.covers.insert(cover);
                } else {
                    selection.covers.remove(cover);
                }
            }
        }
    }
    Ok(selection)
}

/// Per-function backend counters as JSON, in compilation order.
fn codegen_report_json(target: Target, report: &keel_codegen::backend_profile::Report) -> String {
    use keel_codegen::backend_profile::Counter;
    use keel_codegen::cover::Cover;
    use std::fmt::Write;
    let counters = |values: &[u64; Counter::ALL.len()]| {
        let fields: Vec<_> = Counter::ALL
            .iter()
            .map(|&c| format!("\"{}\":{}", c.name(), values[c as usize]))
            .collect();
        format!("{{{}}}", fields.join(","))
    };
    // Only covers that fired, in registry order.
    let covers = |values: &[u64; Cover::ALL.len()]| {
        let fields: Vec<_> = Cover::ALL
            .iter()
            .filter(|&&c| values[c as usize] != 0)
            .map(|&c| format!("\"{}\":{}", c.name(), values[c as usize]))
            .collect();
        format!("{{{}}}", fields.join(","))
    };
    let mut out = format!(
        "{{\"schema_version\":1,\"target\":\"{}\",\"counters\":{},\"covers\":{},\"functions\":[",
        target.triple(),
        counters(&report.counters),
        covers(&report.covers)
    );
    for (n, function) in report.functions.iter().enumerate() {
        if n != 0 {
            out.push(',');
        }
        let name = serde_json::to_string(&function.name).expect("a string serializes");
        write!(
            out,
            "{{\"name\":{name},\"counters\":{},\"covers\":{}}}",
            counters(&function.counters),
            covers(&function.covers)
        )
        .unwrap();
    }
    out.push_str("]}\n");
    out
}

fn report_destination(path: &std::path::Path) -> Result<std::path::PathBuf, String> {
    let mut path = path.to_path_buf();
    // canonicalize handles existing files and parent aliases. Resolve a dangling
    // final symlink as well, so a later -o cannot overwrite the newly made report.
    for _ in 0..40 {
        if let Ok(resolved) = path.canonicalize() {
            return Ok(resolved);
        }
        if let Ok(link) = std::fs::read_link(&path) {
            path = if link.is_absolute() {
                link
            } else {
                path.parent()
                    .unwrap_or_else(|| std::path::Path::new("."))
                    .join(link)
            };
            continue;
        }
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        let parent = parent
            .canonicalize()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let name = path
            .file_name()
            .ok_or_else(|| format!("{}: expected a file path", path.display()))?;
        return Ok(parent.join(name));
    }
    Err(format!("{}: too many symbolic links", path.display()))
}

// Keel already leaves these diagnostics disabled.
const C_DISABLED_WARNINGS: &[&str] = &[
    "-Wno-address-of-packed-member",
    "-Wno-alloc-size-larger-than",
    "-Wno-array-bounds",
    "-Wno-dangling-pointer",
    "-Wno-enum-enum-conversion",
    "-Wno-format-overflow",
    "-Wno-format-overflow-non-kprintf",
    "-Wno-format-security",
    "-Wno-format-truncation",
    "-Wno-format-truncation-non-kprintf",
    "-Wno-frame-address",
    "-Wno-gnu",
    "-Wno-main",
    "-Wno-maybe-uninitialized",
    "-Wno-missing-field-initializers",
    "-Wno-override-init",
    "-Wno-packed-not-aligned",
    "-Wno-pointer-sign",
    "-Wno-pointer-to-enum-cast",
    "-Wno-shift-negative-value",
    "-Wno-stringop-overflow",
    "-Wno-stringop-truncation",
    "-Wno-tautological-constant-out-of-range-compare",
    "-Wno-trigraphs",
    "-Wno-type-limits",
    "-Wno-unaligned-access",
];

fn run(args: Vec<String>) -> Result<(), String> {
    let Some((cmd, rest)) = args.split_first() else {
        return Err(USAGE.into());
    };
    match cmd.as_str() {
        "profile" => pgo::command(rest),
        "asm-metrics" => {
            let opts = parse_options(rest, OptionCommand::AsmMetrics)?;
            let input = opts.input.as_ref().ok_or(USAGE)?;
            let src = std::fs::read_to_string(input).map_err(|e| format!("{input}: {e}"))?;
            let target = resolve_target(opts.target)?;
            if target == Target::X86_64LinuxGnu {
                return write_output(
                    &opts,
                    &asm_metrics::x86(&src, opts.x86_features)
                        .map_err(|e| format!("{input}: {e}"))?,
                );
            }
            if target != Target::Aarch64AppleDarwin {
                return Err(
                    "asm-metrics supports aarch64-apple-darwin and x86_64-unknown-linux-gnu".into(),
                );
            }
            if opts.x86_options.supplied() {
                return Err("x86 feature options require --target x86_64-unknown-linux-gnu".into());
            }
            let (assembly, locations) =
                keel_asm::assemble_with_metrics(&src).map_err(|e| format!("{input}: {e}"))?;
            let rows: Vec<_> = locations
                .iter()
                .map(|loc| {
                    let bytes = if loc.section == 0 {
                        &assembly.text
                    } else {
                        assembly.sections[loc.section - 1].data()
                    };
                    let word =
                        u32::from_le_bytes(bytes[loc.offset..loc.offset + 4].try_into().unwrap());
                    let section = if loc.section == 0 {
                        String::new()
                    } else {
                        format!(",\"section\":{}", loc.section)
                    };
                    format!(
                        "{{\"line\":{},\"offset\":{},\"word\":{}{section}}}",
                        loc.line, loc.offset, word
                    )
                })
                .collect();
            let output = format!(
                "{{\"schema_version\":1,\"target\":\"aarch64-apple-darwin\",\"text_bytes\":{},\"instruction_bytes\":{},\"instructions\":[{}]}}\n",
                assembly.text.len(),
                locations.len() * 4,
                rows.join(",")
            );
            write_output(&opts, &output)
        }
        "asm" => asm::run(rest),
        "disasm" => disasm::run(rest),
        "link" => link::run(rest),
        "emulate" => thumb::emulate(rest),
        "run" => run::run(rest),
        "archive" => archive::run(rest),
        "compile" => {
            let mut opts = parse_options(rest, OptionCommand::Compile)?;
            opts.profile.validate(&opts)?;
            if opts.emit_wasm {
                if let Some(extra) = opts.more_inputs.first() {
                    return Err(format!(
                        "unexpected argument `{extra}`: Wasm output compiles one input"
                    ));
                }
                if opts.internalize.is_some() {
                    return Err("`--internalize` is unsupported for Wasm output".into());
                }
                return wasm::compile_ir(&opts);
            }
            let (input, module) = optimize_ir(&mut opts)?;
            emit_module(&opts, module).map_err(|e| format!("{input}: {e}"))
        }
        "cc" => {
            let mut opts = parse_options(rest, OptionCommand::Cc)?;
            opts.profile.validate(&opts)?;
            if (opts.function_binding.is_some() || opts.link_intent.is_some())
                && (opts.emit_wasm || opts.target == Some(Target::Wasm32UnknownUnknown))
            {
                return Err("C function binding modes require a native target".into());
            }
            if opts.internalize.is_some() && !opts.lto {
                return Err("`--internalize` needs `-flto`".into());
            }
            if opts.partition && !opts.lto {
                return Err("`-flto-partition=balanced` needs `-flto`".into());
            }
            if opts.compile_only && !opts.lto && !opts.more_inputs.is_empty() {
                return batch_objects::run(opts);
            }
            if let Some(extra) = opts.more_inputs.first().filter(|_| !opts.lto) {
                return Err(format!(
                    "unexpected argument `{extra}`: compiling several files without `-c` needs `-flto`"
                ));
            }
            if opts.lto
                && (opts.emit_wasm
                    || opts.preprocess_only
                    || opts.target == Some(Target::Wasm32UnknownUnknown))
            {
                return Err(
                    "`-flto` compiles native code; it does not preprocess or emit Wasm".into(),
                );
            }
            if opts.emit_wasm {
                return wasm::compile_c(&opts);
            }
            let input = opts.input.clone().ok_or(USAGE)?;
            if opts.preprocess_only && (opts.emit_ir || opts.emit_object) {
                return Err("preprocessing (`-E`/`-dM`) and `--emit-ir`/`--emit-object` cannot be used together".into());
            }
            if opts.preprocess_only {
                let src = input::Source::open(&input).map_err(|e| format!("{input}: {e}"))?;
                let text = src.text().map_err(|e| format!("{input}: {e}"))?;
                let preprocessed = preprocess_c(&opts, &input, text)?;
                drop(src);
                return write_output(&opts, &preprocessed);
            }
            if opts.target == Some(Target::Thumbv7emNoneEabi) {
                return thumb::compile_c(&opts, &input);
            }
            if let Some(jobs) = opts.jobs {
                batch_objects::limit_frontend(&mut opts, jobs);
                batch_objects::limit_optimizer(&mut opts, jobs);
                opts.codegen_slots = Some(jobs);
            }
            let module = if opts.lto {
                let mut inputs = Vec::with_capacity(1 + opts.more_inputs.len());
                inputs.push(input.clone());
                inputs.extend(opts.more_inputs.iter().cloned());
                let modules = batch_objects::compile_lto_modules(&opts, &inputs)?;
                optimize_program(&mut opts, modules)?
            } else {
                let mut cache = opts.reuse_header_lexing.then(keel_c::PreprocessCache::new);
                let mut module = c_module(&opts, &input, cache.as_mut())?;
                drop(cache);
                opts.optimize(&mut module)
                    .map_err(|e| format!("{input}: {e}"))?;
                module
            };
            if opts.emit_ir {
                return write_output(&opts, &module.to_string());
            }
            emit_module(&opts, module).map_err(|e| format!("{input}: {e}"))
        }
        "opt" => {
            let mut opts = parse_options(rest, OptionCommand::Opt)?;
            // With no level or tier, `opt` runs the tier `cc -O` runs. The
            // target, its vector context and `-p` resolve as for `cc`.
            if opts.optimization_level.is_none() && !rest.iter().any(|arg| arg == "--opt-tier") {
                opts.optimization = optimization::Level::O3.optimization();
            }
            let (_, module) = optimize_ir(&mut opts)?;
            write_output(&opts, &module.to_string())
        }
        "passes" => {
            for pass in keel_opt::PASSES {
                println!("{:14} {}", pass.name(), pass.description());
            }
            println!(
                "\ndefault pipeline (-O): {}",
                keel_opt::DEFAULT_PIPELINE.join(", ")
            );
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

/// Produce source or an object without crossing a process or filesystem boundary.
/// The module is released as soon as code generation no longer needs it.
fn emit_module(opts: &Options, module: Module) -> Result<(), String> {
    emit_module_to(opts, module, None, None)
}

/// Generate code for `module` into an owned arm64 macOS link unit, as
/// `--emit-object` would, without encoding a Mach-O file.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn module_unit(opts: &Options, module: Module) -> Result<keel_object::Object, String> {
    let mut unit = None;
    emit_module_to(opts, module, Some(&mut unit), None)?;
    unit.ok_or_else(|| "code generation produced no unit".into())
}

/// [`emit_module`], or with `unit` an owned link unit instead of output.
fn emit_module_to(
    opts: &Options,
    mut module: Module,
    unit: Option<&mut Option<keel_object::Object>>,
    codegen_schedule: Option<&keel_util::workers::BorrowWorkers<'_>>,
) -> Result<(), String> {
    let target = opts.target()?;
    if opts.expands_small_memory() {
        keel_opt::expand_small_memory(
            &mut module,
            opts.x86_code_model == Some(keel_codegen::x86_64::CodeModel::Kernel),
        );
    }
    if !matches!(opts.profile, pgo::Mode::Off) {
        pgo::configure(&mut module, &opts.profile, target, opts.input.as_deref())?;
        if opts.optimizer.verification.enabled() {
            keel_ir::verify_module(&module).map_err(|errors| {
                errors
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
            })?;
        }
    }
    if unit.is_some() && target != Target::Aarch64AppleDarwin {
        return Err("owned link units support arm64 macOS only".into());
    }
    let selector = keel_codegen::tuning::TunedSelector {
        options: opts.selection,
        cpu: opts.tuning,
    };
    let feature_selector = keel_codegen::x86_features::FeatureSelector {
        inner: &selector,
        features: opts.x86_features,
    };
    #[cfg(feature = "experimental-regalloc")]
    let remat = keel_codegen::regalloc::RematerializingAllocator {
        base: &opts.allocation,
        prefer_spilling: opts.remat & 4 != 0,
        constants: opts.remat & 1 != 0,
        stack_addresses: opts.remat & 2 != 0,
        null_pointers: opts.remat & 8 != 0,
    };
    let call_sites = keel_codegen::regalloc::CallSiteAllocator {
        base: opts.allocation,
    };
    let allocator: &(dyn keel_codegen::regalloc::RegisterAllocator + Sync) = if opts.call_sites {
        &call_sites
    } else {
        &opts.allocation
    };
    #[cfg(feature = "experimental-regalloc")]
    let allocator: &(dyn keel_codegen::regalloc::RegisterAllocator + Sync) =
        if opts.remat != 0 { &remat } else { allocator };
    let pipeline = keel_codegen::CodegenPipeline {
        selector: &feature_selector,
        allocator,
    };
    let request = keel_codegen::Request::new(target, pipeline).emission(opts.emission_options());
    let threads = codegen_threads(opts, &module);
    let parallel_workers = match opts.codegen_slots {
        // Backend workers exclude the thread that encodes their output.
        // Frame warnings use the input worker's diagnostic buffer.
        Some(slots)
            if slots.get() == 1 || opts.atomic_object && opts.frame_warning_limit.is_some() =>
        {
            None
        }
        Some(slots) if threads.get() > 1 => {
            std::num::NonZeroUsize::new(threads.get().min(slots.get() - 1))
        }
        _ => (threads.get() > 1).then_some(threads),
    };
    let codegen_schedule = codegen_schedule.filter(|_| parallel_workers.is_some());
    // A large function at the head of the queue holds back the output;
    // the other workers keep compiling up to this many functions ahead.
    // On sqlite3.c at -O, object codegen took 20% longer with 64 than
    // with 256, and 9% less with 512, but 512 doubled the live heap that
    // codegen adds over one thread, to 15 MB.
    let budget = std::num::NonZeroUsize::new(256).expect("nonzero");
    let parallel = keel_codegen::parallel::Options {
        target,
        pipeline: keel_codegen::parallel::Pipeline {
            selector: &feature_selector,
            allocator,
        },
        emission: opts.emission_options(),
        pools: None,
        // More workers than that would only wait.
        workers: parallel_workers
            .unwrap_or(std::num::NonZeroUsize::MIN)
            .min(budget),
        budget,
    };
    let reserve_codegen = || {
        let reservation = opts
            .jobserver
            .as_ref()
            .filter(|_| codegen_schedule.is_none() && opts.codegen_report.is_none())
            .zip(parallel_workers)
            .map(|(jobserver, _)| {
                jobserver.reserve(parallel.workers.get().min(module.functions.len()))
            });
        let workers = match &reservation {
            Some(slots) => std::num::NonZeroUsize::new(slots.count),
            None => parallel_workers,
        };
        let parallel = keel_codegen::parallel::Options {
            workers: workers.unwrap_or(std::num::NonZeroUsize::MIN).min(budget),
            ..parallel
        };
        (workers, parallel, reservation)
    };
    if opts.emit_object || unit.is_some() {
        let output = match (&unit, &opts.output) {
            (Some(_), _) => "",
            (None, Some(output)) => output,
            (None, None) => return Err("`--emit-object` requires `-o <output.o>`".into()),
        };
        if opts.save_temps && unit.is_none() {
            let path = if opts.atomic_object {
                batch_objects::side_path(output, "s")
            } else {
                std::path::Path::new(output).with_extension("s")
            };
            let mut emission = request.emission;
            emission.stack_frame_warning = None;
            stream_output(opts, Some(&path.to_string_lossy()), |sink| {
                request
                    .emission(emission)
                    .text_chunks(&module, sink)
                    .map_err(|e| e.to_string())
            })?;
        }
        // Assemble each function's program as codegen produces it, so the
        // whole module's structured program is never resident at once.
        let encoding_features = if target == Target::X86_64LinuxGnu {
            keel_codegen::x86_features::module_features(&module, opts.x86_features)
                .map_err(|e| e.to_string())?
        } else {
            opts.x86_features
        };
        // Every Apple arm64 CPU has FEAT_SHA256; codegen rejects the SHA-256
        // intrinsics on AArch64 Linux.
        let aarch64_features = if target == Target::Aarch64AppleDarwin {
            keel_asm::TargetFeatures::default().with_sha256()
        } else {
            keel_asm::TargetFeatures::default()
        };
        let (parallel_workers, parallel, reservation) = reserve_codegen();
        // Even on error, the scope joins the workers before these slots
        // are returned to the batch.
        let loans = std::cell::RefCell::new(Vec::new());
        let borrow_workers = |requested| {
            let slots = codegen_schedule.expect("growing worker schedule")(requested);
            let count = slots.count();
            if count != 0 {
                loans.borrow_mut().push(slots);
            }
            count
        };
        let borrow = codegen_schedule.map(|_| &borrow_workers as &dyn Fn(usize) -> usize);
        if target == Target::X86_64LinuxGnu {
            let assembler = keel_asm::x86::ProgramAssembler::new(encoding_features);
            let assembler = with_codegen_report(opts, target, || {
                if parallel_workers.is_none() {
                    return request.assemble_x86(&module, assembler, Box::new(input::binary_input));
                }
                std::thread::scope(|scope| {
                    keel_codegen::parallel::assemble_x86(
                        &module,
                        parallel,
                        &worker_spawner(scope),
                        borrow,
                        assembler,
                        Box::new(input::binary_input),
                    )
                })
            })?;
            drop(loans);
            drop(reservation);
            release_emitted_module(opts, module);
            let object = {
                profiling::scope!("object-finalization");
                assembler.finish().map_err(|e| e.to_string())?
            };
            profiling::scope!("object-write");
            return write_artifact(opts, output, &object);
        }
        let mut assembler =
            keel_asm::ObjectAssembler::with_features(target, aarch64_features, encoding_features)
                .map_err(|e| e.to_string())?;
        let mut sink = |program| {
            profiling::scope!("integrated-assembly");
            assembler.push_with_binary_inputs(program, &mut input::binary_input)
        };
        with_codegen_report(opts, target, || {
            if parallel_workers.is_none() {
                return request.program_chunks(&module, &mut sink);
            }
            std::thread::scope(|scope| {
                let spawn = worker_spawner(scope);
                if let Some(borrow) = borrow {
                    return keel_codegen::parallel::program_chunks_growing(
                        &module, parallel, &spawn, borrow, &mut sink,
                    );
                }
                keel_codegen::parallel::program_chunks(&module, parallel, &spawn, &mut sink)
            })
        })?;
        drop(loans);
        drop(reservation);
        if let Some(unit) = unit {
            // The JIT can compile more input files before running the result.
            drop(module);
            profiling::scope!("object-finalization");
            *unit = Some(assembler.finish_object().map_err(|e| e.to_string())?);
            return Ok(());
        }
        release_emitted_module(opts, module);
        let object = {
            profiling::scope!("object-finalization");
            assembler.finish().map_err(|e| e.to_string())?
        };
        profiling::scope!("object-write");
        write_artifact(opts, output, &object)
    } else {
        let written = stream_output(opts, opts.output.as_deref(), |sink| {
            with_codegen_report(opts, target, || {
                let (parallel_workers, parallel, _reservation) = reserve_codegen();
                if parallel_workers.is_none() {
                    return request.text_chunks(&module, sink);
                }
                std::thread::scope(|scope| {
                    keel_codegen::parallel::text_chunks(
                        &module,
                        parallel,
                        &worker_spawner(scope),
                        sink,
                    )
                })
            })
        });
        release_emitted_module(opts, module);
        written
    }
}

fn release_emitted_module(opts: &Options, module: Module) {
    if !opts.atomic_object {
        // The process exits after a single output. Skip walking the IR.
        std::mem::forget(module);
    }
}

fn write_artifact(opts: &Options, output: &str, bytes: &[u8]) -> Result<(), String> {
    if opts.atomic_object {
        use std::io::Write;
        keel_util::fs::replace_regular(std::path::Path::new(output), |file| file.write_all(bytes))
    } else {
        std::fs::write(output, bytes)
    }
    .map_err(|e| format!("{output}: {e}"))
}

/// Writes the text that `produce` hands its sink piece by piece: to stdout
/// without `-o`, otherwise to the output file. A regular file is replaced
/// whole, and only if `produce` succeeds. A link to it stays a link, as with the
/// other kinds of output. Devices and FIFOs are written in place.
fn stream_output(
    opts: &Options,
    output: Option<&str>,
    produce: impl FnOnce(&mut dyn FnMut(&str)) -> Result<(), String>,
) -> Result<(), String> {
    use std::io::Write;
    let mut produced = Ok(());
    let write = |out: &mut dyn Write| {
        // Writing sqlite3.c's -O0 assembly in 64 KiB pieces retired about
        // 0.5% more instructions than in 1 MiB pieces.
        let mut out = std::io::BufWriter::with_capacity(1 << 20, out);
        let mut failed = Ok(());
        produced = produce(&mut |text| {
            if failed.is_ok() {
                failed = out.write_all(text.as_bytes());
            }
        });
        failed?;
        if produced.is_err() {
            return Err(std::io::Error::other("code generation failed"));
        }
        out.flush()
    };
    let written = match output {
        None => write(&mut std::io::stdout().lock()),
        Some(path) if opts.atomic_object => {
            keel_util::fs::replace_regular(std::path::Path::new(path), |file| write(file))
        }
        Some(path) => {
            let path = std::path::Path::new(path);
            match keel_util::fs::open_stream(path) {
                Some(stream) => stream.and_then(|mut file| write(&mut file)),
                None => {
                    let file = path.canonicalize();
                    let file = file.as_deref().unwrap_or(path);
                    keel_util::fs::replace(file, false, |file| write(file))
                }
            }
        }
    };
    produced?;
    written.map_err(|e| match output {
        Some(path) => format!("{path}: {e}"),
        None => format!("stdout: {e}"),
    })
}

/// Starts code generation workers with the 8 MiB stack of the main thread,
/// where code generation ran before it had workers. If the system refuses a
/// thread, the workers that did start compile the module.
fn worker_spawner<'scope>(
    scope: &'scope std::thread::Scope<'scope, '_>,
) -> impl Fn(keel_codegen::parallel::Job<'scope>) {
    let started = std::cell::Cell::new(false);
    let refused = std::cell::Cell::new(false);
    let threads = std::cell::RefCell::new(keel_util::workers::WorkerJoins::default());
    move |job| {
        if refused.get() {
            return;
        }
        let worker = std::thread::Builder::new()
            .stack_size(8 << 20)
            .spawn_scoped(scope, move || job.run());
        match worker {
            Ok(worker) => {
                started.set(true);
                threads.borrow_mut().push(worker);
            }
            Err(error) if !started.get() => {
                panic!("cannot start a code generation thread: {error}")
            }
            Err(_) => refused.set(true),
        }
    }
}

/// Code generation threads: `--codegen-threads`, otherwise at most one per
/// available core and 250 IR instructions, capped at six, and at four for
/// small modules.
fn codegen_threads(opts: &Options, module: &Module) -> std::num::NonZeroUsize {
    if let Some(threads) = opts.codegen_threads {
        return threads;
    }
    const GRAIN: usize = 250;
    const SMALL_MODULE: usize = 8_192;
    let instructions: usize = module.functions.iter().map(|f| f.num_insts()).sum();
    let by_size = instructions / GRAIN;
    if by_size < 2 {
        return std::num::NonZeroUsize::MIN;
    }
    // Small Lua modules can spend more time creating workers than using them.
    let by_size = if instructions < SMALL_MODULE {
        by_size.min(4)
    } else {
        by_size
    };
    // On sqlite3.c and quickjs.c, more than six threads did not shorten the
    // compile, and each one kept its own allocator pages: 18 threads used 13
    // to 22% more peak memory than six.
    const MOST: usize = 6;
    let available = std::thread::available_parallelism().map_or(1, |n| n.get());
    std::num::NonZeroUsize::new(by_size.min(available).min(MOST))
        .unwrap_or(std::num::NonZeroUsize::MIN)
}

/// Runs code generation, collecting and writing the backend counters when
/// `--codegen-report` asks for them.
fn with_codegen_report<T>(
    opts: &Options,
    target: Target,
    compile: impl FnOnce() -> Result<T, keel_codegen::CodegenError>,
) -> Result<T, String> {
    let Some(path) = &opts.codegen_report else {
        return compile().map_err(|e| e.to_string());
    };
    let (result, report) = keel_codegen::backend_profile::capture(compile);
    let result = result.map_err(|e| e.to_string())?;
    write_new_report(
        "codegen report",
        path,
        &codegen_report_json(target, &report),
    )?;
    Ok(result)
}

/// Preprocesses one C file.
fn preprocess_c(opts: &Options, input: &str, text: &str) -> Result<String, String> {
    preprocess_c_cached(opts, input, text, None)
}

fn preprocess_c_cached(
    opts: &Options,
    input: &str,
    text: &str,
    cache: Option<&mut keel_c::PreprocessCache>,
) -> Result<String, String> {
    profiling::scope!("c-preprocessing");
    let (preprocessing, dialect) = c_preprocessing_options(opts)?;
    let (text, artifacts) = keel_c::preprocess_with_artifacts(
        text,
        input,
        &preprocessing,
        &dialect,
        cache,
        opts.dependency_file.is_some(),
    )
    .map_err(|e| e.to_string())?;
    for warning in artifacts.warnings {
        print_c_warning(warning);
    }
    if let (Some(path), Some(dependencies)) = (&opts.dependency_file, artifacts.dependencies) {
        let target = opts.output.as_ref().expect("validated object output");
        let mut rule = String::new();
        push_make_path(&mut rule, target);
        rule.push(':');
        for dependency in dependencies {
            rule.push_str(" \\\n ");
            push_make_path(&mut rule, &dependency.to_string_lossy());
        }
        rule.push('\n');
        write_artifact(opts, path, rule.as_bytes())?;
    }
    Ok(text)
}

fn c_preprocessing_options(
    opts: &Options,
) -> Result<(keel_c::PreprocessOptions, keel_c::PreprocessDialect), String> {
    let target = opts.target()?;
    let sysroot = if opts.no_standard_includes {
        None
    } else {
        opts.preprocessing_sysroot(target)?
    };
    // Clang's order: the flag, `MACOSX_DEPLOYMENT_TARGET`, then the SDK version.
    let darwin_deployment = opts.darwin_deployment.clone().or_else(|| {
        (target == Target::Aarch64AppleDarwin)
            .then(|| {
                std::env::var("MACOSX_DEPLOYMENT_TARGET")
                    .ok()
                    .filter(|v| !v.is_empty())
                    .or_else(|| {
                        let sdk = link::sdk_version(sysroot.as_deref()?);
                        (sdk >= 11 << 16).then(|| match sdk & 0xff {
                            0 => format!("{}.{}", sdk >> 16, sdk >> 8 & 0xff),
                            patch => format!("{}.{}.{patch}", sdk >> 16, sdk >> 8 & 0xff),
                        })
                    })
            })
            .flatten()
    });
    let preprocessing = keel_c::PreprocessOptions {
        include_dirs: opts.include_dirs.clone(),
        system_include_dirs: opts.system_include_dirs.clone(),
        sysroot,
        darwin_deployment,
        defines: opts.preprocessing_defines(),
        target,
        x86_baseline: Some(opts.x86_features),
        dump_macros: opts.dump_macros,
    };
    let dialect = keel_c::PreprocessDialect {
        no_standard_includes: opts.no_standard_includes,
        forced_includes: opts.forced_includes.clone(),
        macro_prefix_maps: opts.macro_prefix_maps.clone(),
        gnu11: opts.gnu11,
        error_date_time: opts.error_date_time,
        warn_undefined: opts.warn_undefined,
        character_types: opts.c_language.character_types,
    };
    Ok((preprocessing, dialect))
}

fn print_c_warning(warning: keel_c::Diagnostic) {
    batch_objects::diagnostic(format_args!(
        "{}:{}:{}: warning: {}",
        warning.file, warning.line, warning.col, warning.message
    ));
}

fn push_make_path(rule: &mut String, path: &str) {
    let mut slashes = 0;
    for ch in path.chars() {
        match ch {
            '\\' => slashes += 1,
            ' ' | '\t' | '#' | ':' => {
                rule.extend(std::iter::repeat_n('\\', 2 * slashes + 1));
                slashes = 0;
                rule.push(ch);
            }
            _ => {
                rule.extend(std::iter::repeat_n('\\', slashes));
                slashes = 0;
                if ch == '$' {
                    rule.push('$');
                }
                rule.push(ch);
            }
        }
    }
    rule.extend(std::iter::repeat_n('\\', 2 * slashes));
}

/// Preprocesses one C file unless it is a `.i` file, compiles it to IR and
/// verifies the result. Releases the source and preprocessed text before
/// verification.
fn c_module(
    opts: &Options,
    input: &str,
    cache: Option<&mut keel_c::PreprocessCache>,
) -> Result<Module, String> {
    let limit = batch_objects::frontend_workers(opts);
    if let Some(jobserver) = &opts.jobserver {
        let borrow = |requested| jobserver.borrow(requested);
        c_module_with_workers(opts, input, cache, limit, Some(&borrow))
    } else {
        c_module_with_workers(opts, input, cache, limit, None)
    }
}

fn c_module_with_workers<'batch>(
    opts: &Options,
    input: &str,
    cache: Option<&mut keel_c::PreprocessCache>,
    limit: std::num::NonZeroUsize,
    schedule: Option<&'batch keel_util::workers::BorrowWorkers<'batch>>,
) -> Result<Module, String> {
    let mut module = {
        let src = input::Source::open(input).map_err(|e| format!("{input}: {e}"))?;
        let text = src.text().map_err(|e| format!("{input}: {e}"))?;
        let c_opts = keel_c::Options {
            fast_math: opts.fast_math,
            debug_info: opts.ir_lines,
            target: opts.target()?,
            // Code generation rejects the same calls without a C location.
            x86_features: (!opts.optimizes()).then_some(opts.x86_features),
            x86_baseline: Some(opts.x86_features),
        };
        let mut warnings = Vec::new();
        let workers = schedule.map_or_else(
            || limit.into(),
            |borrow| keel_c::FrontendWorkers::scheduled(limit, borrow),
        );
        let language = keel_c::LanguageOptions {
            optimized_debug: opts.ir_lines && opts.optimizes() && !c_opts.target.is_freestanding(),
            share_inline_regions: opts.optimization == keel_opt::OptimizationTier::Size
                && opts.passes.is_none()
                && matches!(
                    c_opts.target,
                    Target::X86_64LinuxGnu | Target::Aarch64AppleDarwin
                )
                && !opts.ir_lines
                && !opts.optimization_defaults.iter().any(|option| {
                    matches!(option, keel_ir::OptimizationOption::Options(name)
                            if name == "-fno-inline-functions")
                }),
            keep_inline_only: opts.inlines_gnu_bodies(),
            definition_order: opts.partition && opts.optimizes(),
            deferred_constant_queries: opts.optimization_level == Some(optimization::Level::Size)
                && c_opts.target == keel_ir::Target::X86_64LinuxGnu
                && !opts.ir_lines,
            ..opts.c_language
        };
        let result = if !input.ends_with(".i")
            && !opts.save_temps
            && opts.dependency_file.is_none()
            && !opts.dump_macros
            && cache.is_none()
        {
            let (preprocessing, dialect) = c_preprocessing_options(opts)?;
            profiling::scope!("c-frontend");
            keel_c::compile_raw_with_diagnostics_and_workers(
                keel_c::RawInput {
                    source: text,
                    path: input,
                    preprocessing: &preprocessing,
                    options: c_opts,
                    binding: opts.c_function_binding(),
                },
                &dialect,
                opts.library_builtins(),
                language,
                &mut warnings,
                workers,
            )
        } else {
            let preprocessed;
            let text = if input.ends_with(".i") {
                text
            } else {
                preprocessed = preprocess_c_cached(opts, input, text, cache)?;
                if opts.save_temps {
                    let output = opts.output.as_ref().expect("validated output");
                    let path = if opts.atomic_object {
                        batch_objects::side_path(output, "i")
                    } else {
                        std::path::Path::new(output).with_extension("i")
                    };
                    write_artifact(opts, &path.to_string_lossy(), preprocessed.as_bytes())?;
                }
                drop(src);
                &preprocessed
            };
            profiling::scope!("c-frontend");
            keel_c::compile_with_diagnostics_and_workers(
                text,
                input,
                c_opts,
                opts.c_function_binding(),
                opts.library_builtins(),
                language,
                &mut warnings,
                workers,
            )
        };
        for warning in warnings {
            print_c_warning(warning);
        }
        result.map_err(|e| e.to_string())?
    };
    if opts.keep_frame_pointer
        || opts.no_sibling_calls
        || opts.conserve_stack
        || opts.function_alignment.is_some()
        || opts.x86_no_sse
        || opts.x86_no_x87
        || opts.x86_skip_rax_setup
        || opts.x86_no_loop_alignment
    {
        for f in &mut module.functions {
            f.attrs.frame_pointer |= opts.keep_frame_pointer;
            f.attrs.no_sibling_calls |= opts.no_sibling_calls;
            f.attrs.conserve_stack |= opts.conserve_stack;
            f.attrs.align = f.attrs.align.max(opts.function_alignment);
            f.attrs.x86_no_sse |= opts.x86_no_sse;
            f.attrs.x86_no_x87 |= opts.x86_no_x87;
            f.attrs.x86_skip_rax_setup |= opts.x86_skip_rax_setup;
            f.attrs.x86_no_loop_alignment |= opts.x86_no_loop_alignment;
        }
        module.sync_function_attrs();
    }
    // The frontend's output is trusted. Checking it is a compiler self-test,
    // so it follows the optimizer's verification policy.
    if opts.optimizer.verification.enabled()
        && let Err(errors) = keel_ir::verify_module(&module)
    {
        let lines: Vec<String> = errors.iter().map(|e| format!("  {e}")).collect();
        return Err(format!(
            "{input}: internal error, invalid IR:\n{}",
            lines.join("\n")
        ));
    }
    Ok(module)
}

/// Merges `modules` into one, internalizes it as `--internalize` asks, and
/// verifies the result. The merged module keeps the sum of the inputs'
/// inlining allowances.
fn merge_inputs(
    opts: &mut Options,
    modules: Vec<Module>,
) -> Result<(Module, keel_ir::Origins), String> {
    let allowance = modules
        .iter()
        .map(keel_opt::InlineBudget::allowance)
        .fold(0usize, usize::saturating_add);
    opts.inline_allowance = allowance;
    let (mut module, origins) =
        keel_ir::merge_modules_with_origins(modules).map_err(|e| format!("merging inputs: {e}"))?;
    if let Some(keep) = &opts.internalize {
        keel_ir::internalize(&mut module, |name| keep.iter().any(|k| k == name));
    }
    verify("merged module", &module)?;
    Ok((module, origins))
}

fn verify(what: &str, module: &Module) -> Result<(), String> {
    keel_ir::verify_module(module).map_err(|errors| {
        let lines: Vec<String> = errors.iter().map(|e| format!("  {e}")).collect();
        format!("{what}: verifier errors:\n{}", lines.join("\n"))
    })
}

/// Merges the inputs into one program and optimizes it, whole or in units.
fn optimize_program(opts: &mut Options, modules: Vec<Module>) -> Result<Module, String> {
    let (mut module, origins) = merge_inputs(opts, modules)?;
    let input = opts.input.clone().ok_or(USAGE)?;
    let result = if opts.partition {
        let inputs: Vec<String> = std::iter::once(&input)
            .chain(&opts.more_inputs)
            .cloned()
            .collect();
        units::optimize(opts, &mut module, &origins, &inputs)
    } else {
        opts.optimize(&mut module)
    };
    result.map_err(|e| format!("{input}: {e}"))?;
    Ok(module)
}

fn optimize_ir(opts: &mut Options) -> Result<(String, Module), String> {
    let input = opts.input.clone().ok_or(USAGE)?;
    let mut module = load_path(&input, opts.ir_lines)?;
    // Merging rejects debug info, and a unit could not hold it either.
    let partition = opts.partition && module.files.is_empty();
    if !opts.more_inputs.is_empty() || opts.internalize.is_some() || partition {
        let mut modules = vec![module];
        for path in &opts.more_inputs {
            modules.push(load_path(path, opts.ir_lines)?);
        }
        return Ok((input, optimize_program(opts, modules)?));
    }
    opts.optimize(&mut module)
        .map_err(|e| format!("{input}: {e}"))?;
    Ok((input, module))
}

fn load_path(input: &str, ir_lines: bool) -> Result<Module, String> {
    profiling::scope!("parse-and-verify");
    let src = input::Source::open(input).map_err(|e| format!("{input}: {e}"))?;
    let text = src.text().map_err(|e| format!("{input}: {e}"))?;
    let module = if ir_lines {
        keel_ir::parse_with_ir_lines(text, input)
    } else {
        keel_ir::parse(text)
    };
    let module = module.map_err(|e| format!("{input}:{e}"))?;
    if let Err(errors) = keel_ir::verify_module(&module) {
        let lines: Vec<String> = errors.iter().map(|e| format!("  {e}")).collect();
        return Err(format!("{input}: verifier errors:\n{}", lines.join("\n")));
    }
    Ok(module)
}

fn write_output(opts: &Options, text: &str) -> Result<(), String> {
    match &opts.output {
        Some(path) => std::fs::write(path, text).map_err(|e| format!("{path}: {e}")),
        None => {
            use std::io::Write;
            let mut stdout = std::io::stdout().lock();
            stdout
                .write_all(text.as_bytes())
                .and_then(|()| stdout.flush())
                .map_err(|e| format!("stdout: {e}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(args: &[&str]) -> Result<Options, String> {
        parse_options(
            &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            OptionCommand::Compile,
        )
    }

    #[test]
    fn x86_stack_boundary_flags_select_the_call_alignment() {
        use keel_codegen::x86_64::StackAlignment;

        for command in [OptionCommand::Cc, OptionCommand::Compile] {
            let parse = |target: &str, flags: &[&str]| {
                let args = ["--target", target]
                    .into_iter()
                    .chain(flags.iter().copied())
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                parse_options(&args, command)
            };
            let x86 = "x86_64-unknown-linux-gnu";
            for flag in ["-mstack-alignment=8", "-mpreferred-stack-boundary=3"] {
                let options = parse(x86, &[flag, "--code-model=kernel", "-Os"]).unwrap();
                assert_eq!(
                    options.emission_options().x86_stack_alignment,
                    Some(StackAlignment::Align8),
                );
                assert!(parse("aarch64-apple-darwin", &[flag]).is_err());
            }
            let options = parse(
                x86,
                &["-mstack-alignment=8", "-mpreferred-stack-boundary=4"],
            )
            .unwrap();
            assert_eq!(options.x86_stack_alignment, Some(StackAlignment::Align16));
            assert!(parse(x86, &["-mstack-alignment=32"]).is_err());
            assert!(parse(x86, &["-mpreferred-stack-boundary=2"]).is_err());
        }
    }

    #[test]
    fn pic_and_link_intent_decide_whether_code_may_be_shared() {
        for (args, shared) in [
            (&[][..], false),
            (&["-fPIC"], true),
            (&["--link-intent", "shared"], true),
            (&["-fPIC", "--link-intent", "executable"], false),
        ] {
            let args: Vec<_> = args.iter().map(|arg| arg.to_string()).collect();
            let emission = parse_options(&args, OptionCommand::Cc)
                .unwrap()
                .emission_options();
            assert_eq!(emission.shared_library, shared, "{args:?}");
        }
    }

    #[test]
    fn wp_mmd_strips_single_prefix_and_pic_pie_respect_code_model_order() {
        use keel_codegen::x86_64::CodeModel;
        let cc = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(|a| a.to_string()).collect();
            parse_options(&args, OptionCommand::Cc)
        };
        assert_eq!(
            cc(&["-c", "a.c", "-o", "a.o", "-Wp,-MMD,foo.d"])
                .unwrap()
                .dependency_file
                .as_deref(),
            Some("foo.d")
        );
        assert!(cc(&["-c", "a.c", "-o", "a.o", "-Wp,-MMD"]).is_err());
        assert!(cc(&["-c", "a.c", "-o", "a.o", "-Wp,-MMD,"]).is_err());

        let x86 = &["--target", "x86_64-unknown-linux-gnu"];
        let with_x86 = |extra: &[&str]| {
            let args: Vec<_> = x86.iter().chain(extra).map(|a| a.to_string()).collect();
            parse_options(&args, OptionCommand::Cc)
        };
        assert_eq!(
            with_x86(&["-fPIC", "--code-model=small"])
                .unwrap()
                .x86_code_model,
            Some(CodeModel::Small)
        );
        assert_eq!(
            with_x86(&["--code-model=small", "-fPIC"])
                .unwrap()
                .x86_code_model,
            Some(CodeModel::PositionIndependent)
        );
        let pie = with_x86(&["-fPIE"]).unwrap();
        assert_eq!(pie.x86_code_model, Some(CodeModel::PositionIndependent));
        assert!(!pie.emission_options().shared_library);
        let defs = pie.preprocessing_defines();
        assert!(
            defs.iter()
                .any(|(k, v)| k == "__PIE__" && v.as_deref() == Some("2"))
        );
        assert!(
            defs.iter()
                .any(|(k, v)| k == "__PIC__" && v.as_deref() == Some("2"))
        );
        assert_eq!(
            with_x86(&["-fPIE", "--code-model=small"])
                .unwrap()
                .x86_code_model,
            Some(CodeModel::Small)
        );
        assert_eq!(
            with_x86(&["--code-model=small", "-fPIE"])
                .unwrap()
                .x86_code_model,
            Some(CodeModel::PositionIndependent)
        );
        assert_eq!(
            with_x86(&["-fPIE", "-fno-PIE"]).unwrap().x86_code_model,
            None
        );
        assert!(with_x86(&["-fPIE", "--code-model=kernel"]).is_err());
    }

    #[test]
    fn named_modes_select_presets_and_last_preset_wins() {
        use keel_codegen::{BackendMode, SelectionOptions, regalloc::AllocationTier};
        for (mode, level) in [("no-opt", "-O0"), ("balanced", "-O2"), ("full", "-O3")] {
            let named = options(&["--mode", mode]).unwrap();
            let numbered = options(&[level]).unwrap();
            assert_eq!(named.optimization, numbered.optimization);
            assert_eq!(named.selection, numbered.selection);
            assert_eq!(named.allocation, numbered.allocation);
            assert_eq!(named.emission_options(), numbered.emission_options());
            assert!(!named.fast_math);
        }
        let speed = options(&["--mode", "speed"]).unwrap();
        assert_eq!(speed.optimization, keel_opt::OptimizationTier::None);
        assert_eq!(speed.selection, SelectionOptions::BASELINE);
        assert_eq!(speed.allocation, AllocationTier::Fast);
        assert_eq!(
            speed.emission_options().backend_mode,
            BackendMode::CompileSpeed
        );
        assert_eq!(
            options(&["--mode", "speed", "-O0"])
                .unwrap()
                .emission_options()
                .backend_mode,
            BackendMode::Standard
        );
        assert_eq!(
            options(&["-O3", "--mode", "speed"])
                .unwrap()
                .emission_options()
                .backend_mode,
            BackendMode::CompileSpeed
        );
        for args in [
            ["--mode", "speed", "--regalloc", "full"],
            ["--regalloc", "full", "--mode", "speed"],
        ] {
            assert_eq!(options(&args).unwrap().allocation, AllocationTier::Full);
        }
        assert!(options(&["--mode"]).is_err());
        assert!(options(&["--mode", "unknown"]).is_err());
    }

    #[test]
    fn verification_flags_override_build_default_independently_of_tiers() {
        use keel_opt::VerificationPolicy::{Default, Disabled, Enabled};
        assert_eq!(options(&[]).unwrap().optimizer.verification, Default);
        for (flag, expected) in [("--verify-each", Enabled), ("--no-verify-each", Disabled)] {
            for flags in [
                vec![flag, "-O"],
                vec!["--opt-tier", "none", flag],
                vec![flag, flag],
            ] {
                let opts = options(&flags).unwrap();
                assert_eq!(opts.optimizer.verification, expected);
                assert_eq!(
                    opts.optimizer_options().verification.enabled(),
                    expected == Enabled
                );
            }
        }
        for flags in [
            ["--verify-each", "--no-verify-each"],
            ["--no-verify-each", "--verify-each"],
        ] {
            assert!(
                options(&flags)
                    .err()
                    .unwrap()
                    .contains("mutually exclusive")
            );
        }
    }

    #[test]
    fn removed_mmap_flag_is_rejected_for_every_input_command() {
        for command in ["asm", "compile", "cc", "opt"] {
            let error = run(vec![command.into(), "--mmap".into()]).unwrap_err();
            assert!(error.starts_with("unknown flag `--mmap`"));
        }
    }

    #[test]
    fn direct_object_emission_matches_source_path_for_both_targets() {
        let dir = std::env::temp_dir().join(format!("keel-object-api-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = "func @answer() -> i64 {\nblock0:\n v0 = iconst.i64 42\n return v0\n}\n";
        let input = dir.join("answer.keel");
        let output = dir.join("answer.o");
        std::fs::write(&input, source).unwrap();
        let invoke = |target: &str, out: bool| {
            let mut args = vec![
                "compile".into(),
                input.display().to_string(),
                "--target".into(),
                target.into(),
                "--emit-object".into(),
            ];
            if out {
                args.extend(["-o".into(), output.display().to_string()]);
            }
            run(args)
        };
        assert!(
            invoke("aarch64-apple-darwin", false)
                .unwrap_err()
                .contains("requires `-o")
        );
        invoke("aarch64-apple-darwin", true).unwrap();
        let module = keel_ir::parse(source).unwrap();
        let text = keel_codegen::compile(&module, Target::Aarch64AppleDarwin).unwrap();
        assert_eq!(
            std::fs::read(&output).unwrap(),
            keel_asm::assemble_object(&text).unwrap()
        );
        std::fs::remove_file(&output).unwrap();
        invoke("x86_64-unknown-linux-gnu", true).unwrap();
        let text = keel_codegen::compile(&module, Target::X86_64LinuxGnu).unwrap();
        assert_eq!(
            std::fs::read(&output).unwrap(),
            keel_asm::x86::assemble_object(&text).unwrap()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn assembler_cpu_selection_gates_numeric_encodings_end_to_end() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "keel-cli-numeric-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        let input = dir.join("numeric.s");
        let output = dir.join("numeric.o");
        let source = "fadd v0.8h,v1.8h,v2.8h\nsdot v0.4s,v1.16b,v2.16b\nbfdot v0.4s,v1.8h,v2.8h\n";
        std::fs::write(&input, source).unwrap();
        let invoke = |flags: &[&str]| {
            let mut args = vec![
                "asm".to_owned(),
                "--target".into(),
                "aarch64-apple-darwin".into(),
                input.display().to_string(),
                "-o".into(),
                output.display().to_string(),
            ];
            args.extend(flags.iter().map(|s| s.to_string()));
            run(args)
        };
        assert!(invoke(&[]).unwrap_err().contains("FEAT_FP16"));
        assert!(!output.exists());
        invoke(&["--cpu", "apple-m5"]).unwrap();
        assert_eq!(
            std::fs::read(&output).unwrap(),
            keel_asm::assemble_object_with_features(source, keel_asm::TargetFeatures::apple_m5())
                .unwrap()
        );
        assert!(
            invoke(&["--cpu", "apple-m5", "--cpu", "baseline"])
                .unwrap_err()
                .contains("FEAT_FP16")
        );
        assert!(
            invoke(&["--cpu", "unknown"])
                .unwrap_err()
                .contains("unknown assembler CPU")
        );
        assert!(invoke(&["--cpu"]).unwrap_err().contains("needs"));
        std::fs::remove_dir_all(&dir).unwrap();
        // CPU selection belongs to assembly; it must not silently change codegen.
        assert!(
            run(vec!["compile".into(), "--cpu".into(), "apple-m5".into()])
                .unwrap_err()
                .contains("unknown flag")
        );
    }

    #[test]
    fn stage_flags_are_independent_and_last_flag_wins() {
        let opts = options(&[
            "-O",
            "--opt-tier",
            "basic",
            "--isel-tier",
            "full",
            "--regalloc",
            "fast",
        ])
        .unwrap();
        assert_eq!(opts.optimization, keel_opt::OptimizationTier::Basic);
        assert_eq!(opts.selection, keel_codegen::SelectionOptions::ALL);
        assert_eq!(
            opts.allocation,
            keel_codegen::regalloc::AllocationTier::Fast
        );
        let opts = options(&[
            "--opt-tier",
            "none",
            "-O",
            "--isel-tier",
            "full",
            "--isel",
            "trees,covers",
        ])
        .unwrap();
        assert_eq!(opts.optimization, keel_opt::OptimizationTier::Full);
        assert_eq!(opts.selection, keel_codegen::SelectionTier::Trees.options());
    }

    #[test]
    fn level_presets_keep_explicit_backend_overrides_in_either_order() {
        use keel_codegen::{SelectionOptions, regalloc::AllocationTier};
        for level in ["-O0", "-O1", "-O2", "-O3", "-Os"] {
            for flags in [
                vec![level, "--isel-tier", "baseline", "--regalloc", "full"],
                vec!["--isel-tier", "baseline", "--regalloc", "full", level],
            ] {
                let opts = options(&flags).unwrap();
                assert_eq!(opts.selection, SelectionOptions::BASELINE, "{flags:?}");
                assert_eq!(opts.allocation, AllocationTier::Full, "{flags:?}");
            }
        }
        let opts = options(&["-O1"]).unwrap();
        assert_eq!(opts.allocation, AllocationTier::Fast);
        assert_eq!(
            options(&["-O1", "-O0"]).unwrap().allocation,
            options(&[]).unwrap().allocation
        );
    }

    #[test]
    fn caller_saves_follow_selected_presets_and_explicit_allocator_overrides() {
        for level in ["-O0", "-O1", "-O2", "-O", "-O3", "-Os"] {
            assert_eq!(
                options(&[level]).unwrap().call_sites,
                matches!(level, "-O2" | "-Os"),
                "{level}"
            );
            for flags in [
                [level, "--regalloc", "compact"],
                ["--regalloc", "compact", level],
            ] {
                assert!(!options(&flags).unwrap().call_sites, "{flags:?}");
            }
        }
        assert!(!options(&[]).unwrap().call_sites);
        assert!(!options(&["-Os", "-O3"]).unwrap().call_sites);
        assert!(options(&["-O3", "-Os"]).unwrap().call_sites);
        #[cfg(feature = "experimental-regalloc")]
        assert!(!options(&["-Os", "--remat", "null"]).unwrap().call_sites);
    }

    #[test]
    fn size_preset_selects_compact_spill_homes_with_explicit_overrides() {
        use keel_codegen::regalloc::AllocationTier;
        assert_eq!(
            options(&["-Os"]).unwrap().allocation,
            AllocationTier::Compact
        );
        for flags in [["-Os", "--regalloc", "full"], ["--regalloc", "full", "-Os"]] {
            assert_eq!(options(&flags).unwrap().allocation, AllocationTier::Full);
        }
        assert_eq!(
            options(&["-O2", "--regalloc", "compact"])
                .unwrap()
                .allocation,
            AllocationTier::Compact
        );
        #[cfg(feature = "experimental-regalloc")]
        assert_eq!(
            options(&["-Os", "--remat", "null"]).unwrap().allocation,
            AllocationTier::Full
        );
    }

    #[test]
    fn block_placement_follows_the_preset_and_its_overrides() {
        for (flags, placed) in [
            (&["-O"][..], true),
            (&["-O2"], true),
            (&["-O3"], true),
            (&[], false),
            (&["-O0"], false),
            (&["-O1"], false),
            (&["-Os"], false),
            (&["-O3", "-O0"], false),
            (&["-O2", "--no-place-blocks"], false),
            (&["--no-place-blocks", "-O2"], false),
            (&["-O0", "--place-blocks"], true),
            (&["-O3", "--no-place-blocks", "--place-blocks"], true),
        ] {
            let emission = options(flags).unwrap().emission_options();
            assert_eq!(emission.place_blocks, placed, "{flags:?}");
        }
    }

    #[test]
    fn speed_presets_enable_bounded_allocation_and_scheduling_with_overrides() {
        use keel_codegen::regalloc::{AllocationTier, CallSiteAllocator, RegisterAllocator};
        for level in ["-O", "-O2", "-O3"] {
            let opts = options(&[level]).unwrap();
            assert_eq!(opts.allocation, AllocationTier::Bounded, "{level}");
            let call_sites = CallSiteAllocator {
                base: opts.allocation,
            };
            let allocator: &dyn RegisterAllocator = if opts.call_sites {
                &call_sites
            } else {
                &opts.allocation
            };
            assert!(allocator.uses_bounded_allocation(), "{level}");
            assert_eq!(
                opts.emission_options().goal,
                keel_codegen::CodegenGoal::Speed
            );
            assert!(opts.emission_options().pressure_schedule, "{level}");
            for flags in [
                vec![level, "--no-schedule-pressure"],
                vec!["--no-schedule-pressure", level],
            ] {
                assert!(
                    !options(&flags)
                        .unwrap()
                        .emission_options()
                        .pressure_schedule
                );
            }
        }
        for flags in [
            vec![],
            vec!["-O0"],
            vec!["-O1"],
            vec!["-Os"],
            vec!["-O3", "-O0"],
        ] {
            assert!(
                !options(&flags)
                    .unwrap()
                    .emission_options()
                    .pressure_schedule,
                "{flags:?}"
            );
        }
        for flags in [
            vec!["-O0", "--schedule-pressure"],
            vec!["-O3", "--no-schedule-pressure", "--schedule-pressure"],
        ] {
            assert!(
                options(&flags)
                    .unwrap()
                    .emission_options()
                    .pressure_schedule
            );
        }
        for flags in [
            vec!["-O3", "--regalloc", "full"],
            vec!["--regalloc", "full", "-O3"],
        ] {
            assert_eq!(options(&flags).unwrap().allocation, AllocationTier::Full);
        }
        assert_eq!(
            options(&["-O0", "--regalloc", "bounded"])
                .unwrap()
                .allocation,
            AllocationTier::Bounded
        );
        #[cfg(feature = "experimental-regalloc")]
        for mode in ["constants", "stack", "all", "null", "pressure"] {
            let opts = options(&["-O", "--remat", mode]).unwrap();
            assert_eq!(opts.allocation, AllocationTier::Full, "{mode}");
        }
    }

    #[test]
    fn default_tiers_and_invalid_values() {
        let opts = options(&[]).unwrap();
        assert_eq!(opts.optimization, keel_opt::OptimizationTier::None);
        assert_eq!(opts.selection, keel_codegen::SelectionOptions::COVERS);
        assert_eq!(
            options(&["-O0"]).unwrap().selection,
            keel_codegen::SelectionOptions::COVERS
        );
        assert_eq!(
            opts.allocation,
            keel_codegen::regalloc::AllocationTier::Full
        );
        for flag in ["--opt-tier", "--isel-tier", "--regalloc"] {
            assert!(options(&[flag]).is_err());
            assert!(options(&[flag, "invalid"]).is_err());
        }
    }

    #[test]
    fn optimization_preset_selection_and_explicit_overrides() {
        use keel_codegen::cover::{Cover, CoverSet};
        use keel_codegen::{SelectionOptions, SelectionTier};
        use keel_opt::OptimizationTier;
        for tier in ["none", "fast", "basic", "full"] {
            let standalone = options(&["--opt-tier", tier]).unwrap();
            assert_eq!(standalone.selection, SelectionOptions::COVERS);
            assert_eq!(
                standalone.allocation,
                keel_codegen::regalloc::AllocationTier::Full
            );
            for flags in [
                vec!["-O", "--opt-tier", tier],
                vec!["--opt-tier", tier, "-O"],
                vec!["-O", "--opt-tier", tier, "-O"],
            ] {
                let opts = options(&flags).unwrap();
                assert_eq!(opts.selection, SelectionOptions::ALL);
                let expected = if flags.last() == Some(&"-O") {
                    OptimizationTier::Full
                } else {
                    match tier {
                        "none" => OptimizationTier::None,
                        "fast" => OptimizationTier::Fast,
                        "basic" => OptimizationTier::Basic,
                        _ => OptimizationTier::Full,
                    }
                };
                assert_eq!(opts.optimization, expected);
            }
        }
        assert_eq!(options(&[]).unwrap().selection, SelectionOptions::COVERS);
        assert_eq!(
            options(&["-O", "-O"]).unwrap().selection,
            SelectionOptions::ALL
        );
        for (flag, value, expected) in [
            ("--isel", "none", SelectionOptions::BASELINE),
            ("--isel", "all", SelectionOptions::ALL),
            ("--isel", "trees,covers", SelectionTier::Trees.options()),
            (
                "--isel",
                "covers,-x86-mask-test,x86-mask-test",
                SelectionOptions::COVERS,
            ),
            (
                "--isel",
                "folds,hints",
                SelectionOptions {
                    trees: false,
                    folded_operands: true,
                    register_hints: true,
                    ..SelectionOptions::BASELINE
                },
            ),
            ("--isel", "all,-x86-mask-test", {
                let mut all = SelectionOptions::ALL;
                all.covers.remove(Cover::X86MaskTest);
                all
            }),
            ("--isel", "trees,-covers,zero-test", {
                let mut covers = CoverSet::NONE;
                covers.insert(Cover::ZeroTest);
                SelectionOptions {
                    trees: true,
                    covers,
                    ..SelectionOptions::BASELINE
                }
            }),
            ("--isel-tier", "baseline", SelectionOptions::BASELINE),
            ("--isel-tier", "covers", SelectionOptions::COVERS),
            ("--isel-tier", "trees", SelectionTier::Trees.options()),
            ("--isel-tier", "full", SelectionOptions::ALL),
        ] {
            for flags in [
                vec![flag, value, "-O"],
                vec!["-O", flag, value],
                vec!["-O", flag, value, "-O"],
            ] {
                assert_eq!(options(&flags).unwrap().selection, expected, "{flags:?}");
            }
        }
        for flags in [
            vec!["--isel", "all", "-O", "--isel-tier", "baseline", "-O"],
            vec!["--isel-tier", "full", "-O", "--isel", "none", "-O"],
        ] {
            assert_eq!(
                options(&flags).unwrap().selection,
                SelectionOptions::BASELINE
            );
        }
        assert_eq!(
            options(&["--isel", "none", "-O", "--isel-tier", "full"])
                .unwrap()
                .selection,
            SelectionOptions::ALL
        );
        for bad in ["x86-mask", "-all", "none,trees"] {
            assert!(options(&["--isel", bad]).is_err(), "{bad}");
        }
    }

    #[test]
    fn optimization_preset_codegen_and_object_overrides_end_to_end() {
        let dir = std::env::temp_dir().join(format!("keel-cli-selection-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ir = "func @f(i64, i64, i64) -> i64 {\nblock0(v0: i64, v1: i64, v2: i64):\n v3 = imul v0, v1\n v4 = iadd v3, v2\n return v4\n}\n";
        let c = "long f(long a, long b, long c) { return a * b + c; }\n";
        for (command, extension, source) in [("compile", "keel", ir), ("cc", "i", c)] {
            let input = dir.join(format!("input.{extension}"));
            let output = dir.join("output");
            std::fs::write(&input, source).unwrap();
            for target in ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"] {
                for object in [false, true] {
                    let invoke = |flags: &[&str]| {
                        let mut args = vec![
                            command.into(),
                            input.display().to_string(),
                            "--target".into(),
                            target.into(),
                            "-o".into(),
                            output.display().to_string(),
                        ];
                        if object {
                            args.push("--emit-object".into());
                        }
                        args.extend(flags.iter().map(|s| s.to_string()));
                        run(args).unwrap();
                        std::fs::read(&output).unwrap()
                    };
                    let selected = invoke(&["-O"]);
                    for flags in [
                        vec!["--isel", "all", "-O"],
                        vec!["-O", "--isel", "all"],
                        vec!["--isel-tier", "full", "-O"],
                    ] {
                        assert_eq!(
                            selected,
                            invoke(&flags),
                            "{command} {target} object={object} {flags:?}"
                        );
                    }
                    assert_eq!(
                        invoke(&["--opt-tier", "full"]),
                        invoke(&["--opt-tier", "full", "--isel-tier", "covers"]),
                        "{command} {target} object={object}: default selection"
                    );
                    let baseline = invoke(&["-O", "--isel-tier", "baseline"]);
                    for flags in [
                        vec!["--isel", "none", "-O"],
                        vec!["-O", "--isel", "none"],
                        vec!["--isel-tier", "baseline", "-O"],
                    ] {
                        assert_eq!(
                            baseline,
                            invoke(&flags),
                            "{command} {target} object={object} {flags:?}"
                        );
                    }
                    if target == "aarch64-apple-darwin" && !object {
                        let selected = String::from_utf8(selected).unwrap();
                        let baseline = String::from_utf8(baseline).unwrap();
                        assert!(selected.contains("\tmadd\t"), "{selected}");
                        assert!(!baseline.contains("\tmadd\t"), "{baseline}");
                        assert!(baseline.contains("\tmul\t"), "{baseline}");
                    }
                }
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn explicit_pipeline_overrides_tiers_in_either_order() {
        let source = "func @f() -> i64 {\nblock0:\n    v0 = iconst.i64 20\n    v1 = iconst.i64 22\n    v2 = iadd v0, v1\n    return v2\n}";
        for args in [["-p", "dce", "-O"], ["-O", "-p", "dce"]] {
            let opts = options(&args).unwrap();
            assert_eq!(opts.selection, keel_codegen::SelectionOptions::ALL);
            let mut module = keel_ir::parse(source).unwrap();
            opts.optimize(&mut module).unwrap();
            assert!(
                module.to_string().contains("iadd"),
                "only dce should run; Full would fold the sum"
            );
        }
        let opts = options(&["-p", "missing"]).unwrap();
        let mut module = keel_ir::parse(source).unwrap();
        assert!(opts.optimize(&mut module).unwrap_err().contains("missing"));
        assert!(options(&["-p"]).is_err());
    }
}

#[cfg(test)]
mod tuning_tests {
    use super::*;

    #[test]
    fn tuning_is_explicit_independent_and_diagnoses_incompatible_targets() {
        let parse = |args: &[&str]| {
            parse_options(
                &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                OptionCommand::Compile,
            )
        };
        for args in [
            vec!["--tune", "apple-m5", "-O"],
            vec!["-O", "--tune", "apple-m5"],
        ] {
            let opts = parse(&args).unwrap();
            assert_eq!(opts.tuning, keel_codegen::tuning::TuningCpu::AppleM5);
            assert_eq!(opts.selection, keel_codegen::SelectionOptions::ALL);
        }
        assert_eq!(
            parse(&["--tune", "apple-m5"]).unwrap().selection,
            keel_codegen::SelectionOptions::COVERS
        );
        for args in [
            vec!["--tune", "apple-m5", "--isel-tier", "baseline", "-O"],
            vec!["-O", "--tune", "apple-m5", "--isel-tier", "baseline"],
        ] {
            assert_eq!(
                parse(&args).unwrap().selection,
                keel_codegen::SelectionOptions::BASELINE
            );
        }
        assert!(parse(&["--tune", "unrecognized"]).is_err());
        assert!(parse(&["--tune"]).is_err());
        assert!(
            parse(&["--tune", "apple-m5", "--target", "x86_64-unknown-linux-gnu"])
                .unwrap()
                .target()
                .is_err()
        );
        assert_eq!(
            parse(&["--tune", "generic", "--target", "x86_64-unknown-linux-gnu"])
                .unwrap()
                .target()
                .unwrap(),
            Target::X86_64LinuxGnu
        );
    }
}

#[cfg(test)]
mod x86_feature_option_tests {
    use super::*;
    #[test]
    fn cpu_profile_resolution_ignores_profile_flag_position() {
        let parse = |flags: &[&str]| {
            let mut args = vec!["--target".into(), "x86_64-unknown-linux-gnu".into()];
            args.extend(flags.iter().map(|s| s.to_string()));
            parse_options(&args, OptionCommand::AsmMetrics)
                .unwrap()
                .x86_features
        };
        let before = parse(&[
            "--target-features",
            "-avx2",
            "--cpu-level",
            "v3",
            "--target-features",
            "aes",
        ]);
        let after = parse(&[
            "--cpu-level",
            "v3",
            "--target-features",
            "-avx2",
            "--target-features",
            "aes",
        ]);
        assert_eq!(before, after);
        assert!(!before.avx2 && before.aes);
        for flags in [
            ["--cpu-level", "v1"],
            ["--target-features", "none"],
            ["--target-features", ""],
        ] {
            let args = ["--target", "aarch64-apple-darwin", flags[0], flags[1]].map(str::to_owned);
            assert!(parse_options(&args, OptionCommand::AsmMetrics).is_err());
        }
    }
    #[test]
    fn x86_features_parse_independently_of_tuning() {
        let args = [
            "--target-features",
            "+avx,bmi2,-avx",
            "--target",
            "x86_64-unknown-linux-gnu",
        ]
        .map(str::to_owned);
        let options = parse_options(&args, OptionCommand::AsmMetrics).unwrap();
        assert_eq!(
            options.x86_features,
            keel_asm::x86::Features {
                bmi2: true,
                xsave: true,
                osxsave: true,
                ..Default::default()
            }
        );
        assert_eq!(options.tuning, keel_codegen::tuning::TuningCpu::Generic);
        for args in [
            vec!["--target-features"],
            vec!["--target-features", "unknown"],
        ] {
            assert!(
                parse_options(
                    &args.into_iter().map(str::to_owned).collect::<Vec<_>>(),
                    OptionCommand::AsmMetrics
                )
                .is_err()
            );
        }
    }
    #[test]
    fn explicit_cpu_levels_are_independent_of_tiers() {
        let args = [
            "--cpu-level",
            "v1",
            "--target-features",
            "bmi2",
            "--target",
            "x86_64-unknown-linux-gnu",
        ]
        .map(str::to_owned);
        let opts = parse_options(&args, OptionCommand::AsmMetrics).unwrap();
        assert!(opts.x86_options.supplied() && opts.x86_features.bmi2);
        assert!(!opts.x86_features.popcnt && !opts.x86_features.sse41);
        assert_eq!(opts.selection, keel_codegen::SelectionOptions::default());
    }
    #[test]
    fn target_feature_lists_accumulate_and_none_clears_the_profile() {
        for level in ["v1", "v2", "v3"] {
            let args = [
                "--target",
                "x86_64-unknown-linux-gnu",
                "--cpu-level",
                level,
                "--target-features",
                "bmi1,bmi2",
                "--target-features",
                "none",
            ]
            .map(str::to_owned);
            let opts = parse_options(&args, OptionCommand::AsmMetrics).unwrap();
            assert_eq!(opts.x86_features, keel_asm::x86::Features::NONE);
        }
    }
    #[test]
    fn strict_v1_cli_text_and_direct_object_paths_match() {
        let dir = std::env::temp_dir().join(format!("keel-v1-cli-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("input.keel");
        let text = dir.join("output.s");
        let direct = dir.join("direct.o");
        let indirect = dir.join("indirect.o");
        std::fs::write(&input,"func @pc(i64) -> i64 {\nblock0(v0: i64):\n v1 = popcnt v0\n return v1\n}\nfunc @round(f64) -> f64 {\nblock0(v0: f64):\n v1 = fnearest v0\n return v1\n}\n").unwrap();
        let base = vec![
            "compile".to_owned(),
            "--cpu-level".into(),
            "v1".into(),
            "--target".into(),
            "x86_64-unknown-linux-gnu".into(),
            input.to_string_lossy().into_owned(),
        ];
        let mut args = base.clone();
        args.extend(["-o".into(), text.to_string_lossy().into_owned()]);
        run(args).unwrap();
        let mut args = base;
        args.extend([
            "--emit-object".into(),
            "-o".into(),
            direct.to_string_lossy().into_owned(),
        ]);
        run(args).unwrap();
        run(vec![
            "asm".into(),
            "--cpu-level".into(),
            "v1".into(),
            "--target".into(),
            "x86_64-unknown-linux-gnu".into(),
            text.to_string_lossy().into_owned(),
            "-o".into(),
            indirect.to_string_lossy().into_owned(),
        ])
        .unwrap();
        assert_eq!(
            std::fs::read(direct).unwrap(),
            std::fs::read(indirect).unwrap()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn null_remat_is_an_independent_experimental_fast_full_mode() {
        for tier in ["fast", "full", "local", "split", "adaptive"] {
            let args = ["--remat", "null", "--regalloc", tier].map(str::to_owned);
            let result = parse_options(&args, OptionCommand::Compile);
            #[cfg(feature = "experimental-regalloc")]
            if matches!(tier, "fast" | "full") {
                assert_eq!(result.unwrap().remat, 8);
            } else {
                assert!(result.is_err());
            }
            #[cfg(not(feature = "experimental-regalloc"))]
            assert!(result.is_err());
        }
        #[cfg(feature = "experimental-regalloc")]
        for (mode, bits) in [("constants", 1), ("stack", 2), ("all", 3), ("pressure", 7)] {
            let args = ["--remat", mode, "--regalloc", "fast"].map(str::to_owned);
            assert_eq!(
                parse_options(&args, OptionCommand::Compile).unwrap().remat,
                bits
            );
        }
    }
}

#[cfg(test)]
mod vector_context_tests {
    use super::*;
    #[test]
    fn target_free_portable_context_needs_no_codegen_host() {
        let opts = Options::default();
        let context = opts
            .optimization_context(keel_opt::VectorTarget::Portable)
            .unwrap();
        assert_eq!(context.target, keel_opt::VectorTarget::Portable);
        assert_eq!(context.capabilities, keel_ir::VectorCapabilities::BASELINE);
        let mut module = keel_ir::parse("func @f() {\nblock0:\n return\n}").unwrap();
        opts.run_optimization(&mut module, &["dce"], context.target, None)
            .unwrap();
    }

    fn opts(flags: &[&str]) -> Options {
        let mut args = vec![
            "--target".to_string(),
            "x86_64-unknown-linux-gnu".to_string(),
        ];
        args.extend(flags.iter().map(|s| s.to_string()));
        parse_options(&args, OptionCommand::AsmMetrics).unwrap()
    }
    #[test]
    fn cli_effective_context_matches_library_and_modifier_replacement() {
        for flags in [
            vec!["--cpu-level", "v1"],
            vec!["--cpu-level", "v2"],
            vec!["--cpu-level", "v3"],
            vec!["--cpu-level", "v3", "--target-features", "-avx2"],
            vec!["--cpu-level", "v1", "--target-features", "+avx,+avx2"],
            vec![
                "--cpu-level",
                "v3",
                "--target-features",
                "-avx2",
                "--target-features",
                "+aes",
            ],
        ] {
            let opts = opts(&flags);
            let context = opts.optimization_context(opts.vector_target()).unwrap();
            let selector = keel_codegen::x86_features::FeatureSelector {
                inner: &keel_codegen::SelectionTier::Full,
                features: opts.x86_features,
            };
            assert_eq!(
                context.capabilities,
                keel_codegen::x86_features::vector_capabilities(Target::X86_64LinuxGnu, &selector)
                    .unwrap()
            );
            assert_eq!(context.capabilities.preferred_bits(), 128);
            assert!(!context.capabilities.prefer_wide_signed_i32_sum());
        }
        let replaced = opts(&[
            "--cpu-level",
            "v3",
            "--target-features",
            "-avx2",
            "--target-features",
            "+aes",
        ]);
        assert!(!replaced.x86_features.avx2 && replaced.x86_features.aes);
        let mut invalid = opts(&["--cpu-level", "v1"]);
        invalid.x86_features.avx2 = true;
        let mut module = keel_ir::parse("func @f() {\nblock0:\n return\n}").unwrap();
        let before = module.to_string();
        assert!(invalid.optimize(&mut module).is_err());
        assert_eq!(before, module.to_string());
    }
}

#[cfg(test)]
mod library_builtin_options_tests {
    #[test]
    fn wasm_macro_default_remains_freestanding() {
        let opts = super::Options {
            target: Some(super::Target::Wasm32UnknownUnknown),
            ..Default::default()
        };
        assert!(
            opts.preprocessing_defines()
                .iter()
                .any(|(name, value)| name == "__STDC_HOSTED__" && value.as_deref() == Some("0"))
        );
        assert!(
            opts.target().is_err(),
            "ordinary native cc must retain its Wasm rejection"
        );
    }
    use super::*;
    use keel_ir::{InstData, Intrinsic};

    const SOURCE: &str = "void *memcpy(void *,const void *,unsigned long);\nvoid *memmove(void *,const void *,unsigned long);\nvoid *memset(void *,int,unsigned long);\nvoid *copy(void *d,const void *s,unsigned long n){return memcpy(d,s,n);}\nvoid *move(void *d,const void *s,unsigned long n){return memmove(d,s,n);}\nvoid *fill(void *d,int c,unsigned long n){return memset(d,c,n);}\nvoid *explicit(void *d,const void *s,unsigned long n){return __builtin_memcpy(d,s,n);}\n";

    #[test]
    fn full_c_optimization_specializes_only_plain_decimal_snprintf() {
        let dir = std::env::temp_dir().join(format!("keel-decimal-format-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("decimal.i");
        let output = dir.join("decimal.keel");
        std::fs::write(
            &input,
            r#"
int snprintf(char *restrict out, unsigned long n, const char *restrict format, ...);
int decimal(char *p, int x) { return snprintf(p, 12, "%d", x); }
int short_buffer(char *p, int x) { return snprintf(p, 11, "%d", x); }
int dynamic_format(char *p, int x, const char *f) { return snprintf(p, 12, f, x); }
int width(char *p, int x) { return snprintf(p, 16, "%03d", x); }
"#,
        )
        .unwrap();
        let calls_snprintf = |function: &keel_ir::Function| {
            function.layout_insts().any(|(_, inst)| {
                matches!(function.inst_data(inst), InstData::Call { func, .. }
                    if function.callee(*func).name == "snprintf")
            })
        };
        for (flags, specialized) in [
            (&["-O"][..], true),
            (&["-O0"][..], false),
            (&["-O0", "-g"][..], false),
            (&["-O", "-g"][..], true),
            (&["-O", "-g", "-fno-builtin-snprintf"][..], false),
            (&["-O", "-fno-builtin-snprintf"][..], false),
        ] {
            let mut argv = vec![
                "cc".into(),
                "--target".into(),
                "x86_64-unknown-linux-gnu".into(),
                "--emit-ir".into(),
                input.display().to_string(),
                "-o".into(),
                output.display().to_string(),
            ];
            argv.extend(flags.iter().map(|flag| (*flag).to_owned()));
            run(argv).unwrap();
            let module = keel_ir::parse(&std::fs::read_to_string(&output).unwrap()).unwrap();
            for function in module.functions.iter().filter(|f| !f.local) {
                assert_eq!(
                    calls_snprintf(function),
                    function.name != "decimal" || !specialized,
                    "{flags:?}, {}",
                    function.name,
                );
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn library_builtin_flags_apply_to_preprocessed_inputs_and_keep_explicit_builtins() {
        let dir =
            std::env::temp_dir().join(format!("keel-library-builtin-flags-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("memory.i");
        let output = dir.join("memory.keel");
        std::fs::write(&input, SOURCE).unwrap();
        let cases: &[(&[&str], [bool; 3])] = &[
            (&[], [true, true, true]),
            (&["-fno-builtin"], [false, false, false]),
            (&["-fno-builtin-memcpy"], [false, true, true]),
            (
                &["-fno-builtin-memmove", "-fno-builtin-memset"],
                [true, false, false],
            ),
            (&["-fno-builtin", "-fbuiltin"], [true, true, true]),
            (&["-fbuiltin", "-fno-builtin"], [false, false, false]),
            (&["-ffreestanding"], [false, false, false]),
            (&["-ffreestanding", "-fhosted"], [true, true, true]),
            (&["-fhosted", "-ffreestanding"], [false, false, false]),
            (&["-ffreestanding", "-fbuiltin"], [true, true, true]),
            (
                &["-fno-builtin-memcpy", "-fno-builtin", "-fhosted"],
                [false, true, true],
            ),
        ];
        for &(flags, enabled) in cases {
            let mut argv = vec![
                "cc".into(),
                "--target".into(),
                "x86_64-unknown-linux-gnu".into(),
                "--emit-ir".into(),
                input.display().to_string(),
                "-o".into(),
                output.display().to_string(),
            ];
            argv.extend(flags.iter().map(|f| f.to_string()));
            run(argv).unwrap();
            let text = std::fs::read_to_string(&output).unwrap();
            let module = keel_ir::parse(&text).unwrap();
            for ((name, id), expected) in [
                ("copy", Intrinsic::Memcpy),
                ("move", Intrinsic::Memmove),
                ("fill", Intrinsic::Memset),
                ("explicit", Intrinsic::Memcpy),
            ]
            .into_iter()
            .zip(enabled.into_iter().chain([true]))
            {
                let function = module.functions.iter().find(|f| f.name == name).unwrap();
                let recognized = function.layout_insts().any(|(_, i)| matches!(function.inst_data(i), InstData::Intrinsic { id: found, .. } if *found == id));
                assert_eq!(recognized, expected, "{flags:?}, {name}: {function}");
            }
        }
    }

    #[test]
    fn sqrt_builtin_flags_select_fsqrt() {
        let dir = std::env::temp_dir().join(format!("keel-sqrt-flags-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("sqrt.i");
        let output = dir.join("sqrt.keel");
        std::fs::write(
            &input,
            "double sqrt(double); double f(double x) { return sqrt(x); }",
        )
        .unwrap();
        for (flags, recognized) in [
            (&[][..], true),
            (&["-fno-builtin-sqrt"], false),
            (&["-fno-builtin-sqrtf", "-fno-builtin-sqrtl"], true),
            (&["-fno-builtin"], false),
            (&["-ffreestanding"], false),
        ] {
            let mut argv = vec![
                "cc".into(),
                "--emit-ir".into(),
                input.display().to_string(),
                "-o".into(),
                output.display().to_string(),
            ];
            argv.extend(flags.iter().map(|f| f.to_string()));
            run(argv).unwrap();
            let text = std::fs::read_to_string(&output).unwrap();
            assert_eq!(text.contains("fsqrt"), recognized, "{flags:?}: {text}");
        }
    }

    #[test]
    fn freestanding_macro_and_builtin_switches_are_independent() {
        let dir =
            std::env::temp_dir().join(format!("keel-hosted-macro-flags-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("hosted.c");
        let output = dir.join("hosted.i");
        std::fs::write(&input, "__STDC_HOSTED__\n").unwrap();
        let cases: &[(&[&str], &str)] = &[
            (&[], "1"),
            (&["-fno-builtin"], "1"),
            (&["-ffreestanding"], "0"),
            (&["-ffreestanding", "-fbuiltin"], "0"),
            (&["-ffreestanding", "-fhosted"], "1"),
            (&["-fhosted", "-ffreestanding"], "0"),
            (&["-ffreestanding", "-D__STDC_HOSTED__=7"], "7"),
        ];
        for &(flags, expected) in cases {
            let mut argv = vec![
                "cc".into(),
                "--target".into(),
                "x86_64-unknown-linux-gnu".into(),
                "-E".into(),
                input.display().to_string(),
                "-o".into(),
                output.display().to_string(),
            ];
            argv.extend(flags.iter().map(|f| f.to_string()));
            run(argv).unwrap();
            let text = std::fs::read_to_string(&output).unwrap();
            assert_eq!(
                text.lines().last().unwrap().trim(),
                expected,
                "{flags:?}: {text}"
            );
        }
    }

    #[test]
    fn unsupported_builtin_names_and_non_c_options_are_diagnosed() {
        for flag in [
            "-fno-builtin-",
            "-fno-builtin-strcpy",
            "-fno-builtin-__builtin_memcpy",
        ] {
            let error = run(vec!["cc".into(), flag.into()]).unwrap_err();
            assert!(
                error.contains("unsupported builtin opt-out"),
                "{flag}: {error}"
            );
        }
        for flag in [
            "-fbuiltin",
            "-fno-builtin",
            "-ffreestanding",
            "-fhosted",
            "-fno-builtin-memcpy",
        ] {
            let error = run(vec!["compile".into(), flag.into()]).unwrap_err();
            assert!(error.starts_with("unknown flag"), "{flag}: {error}");
        }
    }
}
