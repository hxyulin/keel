//! `keel run`: compile C and run it in this process under keel-jit.
//!
//! `keel run [cc options] <input.c> [program arguments]` runs one file.
//! With `--`, every input before it is loaded and every argument after it
//! goes to the program: `keel run [cc options] a.c b.c lib.a x.o -- args`.
//! Inputs are C sources (`.c`, `.i`), arm64 Mach-O objects (`.o`) and static
//! archives (`.a`). C sources compile as `keel cc` would compile them for an
//! executable; all inputs load as one image, archive members on demand, and
//! the rest resolves against the process's system libraries. `-l<name>`,
//! `-framework <name>`, `-L<dir>` and `-F<dir>` name further libraries, found
//! as `ld` finds them, in the given directories and then the SDK.

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub(crate) fn run(args: &[String]) -> Result<(), String> {
    use super::{input::Source, link};
    use keel_jit::{LibraryKind, Unit};
    let mut names = Vec::new();
    let mut library_dirs = Vec::new();
    let mut framework_dirs = Vec::new();
    let mut inputs = Vec::new();
    let split = args.iter().position(|arg| arg == "--");
    let (compile, mut program) =
        split.map_or((args, vec![]), |at| (&args[..at], args[at + 1..].to_vec()));
    let mut opts =
        super::parse_options_with(compile, super::OptionCommand::Cc, &mut |arg, args| {
            let mut value = |flag: &str| -> Result<String, String> {
                match arg.strip_prefix(flag).filter(|v| !v.is_empty()) {
                    Some(value) => Ok(value.to_owned()),
                    None => args
                        .next()
                        .cloned()
                        .ok_or_else(|| format!("`{flag}` needs a value")),
                }
            };
            if arg == "-framework" {
                names.push((value("-framework")?, LibraryKind::Framework));
            } else if arg.starts_with("-l") {
                names.push((value("-l")?, LibraryKind::Dylib));
            } else if arg.starts_with("-L") {
                library_dirs.push(value("-L")?.into());
            } else if arg.starts_with("-F") {
                framework_dirs.push(value("-F")?.into());
            } else if !arg.starts_with('-')
                && [".c", ".i", ".o", ".a"]
                    .iter()
                    .any(|suffix| arg.ends_with(suffix))
            {
                inputs.push(arg.to_owned());
                if split.is_none() {
                    program.extend(args.by_ref().cloned());
                }
            } else {
                return Ok(false);
            }
            Ok(true)
        })?;
    if let Some(input) = &opts.input {
        return Err(format!("unsupported run input `{input}`"));
    }
    let first = inputs.first().ok_or("`keel run` needs an input")?;
    if !matches!(opts.profile, crate::pgo::Mode::Off) {
        return Err("PGO options require cc or compile".into());
    }
    if opts.target()? != keel_codegen::Target::Aarch64AppleDarwin {
        return Err("`keel run` supports arm64 macOS only".into());
    }
    if opts.output.is_some() || opts.emit_ir || opts.emit_object || opts.preprocess_only {
        return Err("`keel run` takes no output options".into());
    }
    opts.link_intent = Some(super::CLinkIntent::Executable);
    let jit = keel_jit::Jit::new(keel_jit::Options::default())?;
    // Source owns mappings (or the read fallback) until the linker has consumed them.
    let files = inputs
        .iter()
        .map(|input| {
            (input.ends_with(".a") || input.ends_with(".o"))
                .then(|| Source::open(input).map_err(|e| format!("{input}: {e}")))
                .transpose()
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut units = Vec::with_capacity(inputs.len());
    for (input, file) in inputs.iter().zip(&files) {
        if let Some(file) = file {
            units.push(Unit::MachO {
                name: input.clone(),
                bytes: file.bytes().into(),
            });
            continue;
        }
        let mut module = super::c_module(&opts, input, None)?;
        opts.optimize(&mut module)
            .map_err(|e| format!("{input}: {e}"))?;
        let object = super::module_unit(&opts, module).map_err(|e| format!("{input}: {e}"))?;
        units.push(Unit::Object {
            name: input.clone(),
            object,
        });
    }
    let sdk = opts.sysroot.or_else(link::macos_sdk);
    if let Some(sdk) = &sdk {
        library_dirs.push(sdk.join("usr/lib"));
        framework_dirs.push(sdk.join("System/Library/Frameworks"));
    }
    let mut needs_runtime = units.iter().any(|unit| match unit {
        Unit::Object { object, .. } => object.symbols.iter().any(|s| {
            s.definition == keel_object::Definition::Undefined && link::complex_division(&s.name)
        }),
        Unit::MachO { bytes, .. } => link::uses_complex_division(bytes),
    });
    for (name, kind) in &names {
        let dirs = match kind {
            LibraryKind::Dylib => &library_dirs,
            LibraryKind::Framework => &framework_dirs,
        };
        if let keel_jit::Library::Archive(path) = jit.load_library(name, *kind, dirs)?
            && !needs_runtime
        {
            let archive = Source::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            needs_runtime = link::uses_complex_division(archive.bytes());
        }
    }
    if needs_runtime && let Some(runtime) = link::darwin_builtins() {
        jit.add_archive("libclang_rt.osx.a", runtime);
    }
    // argv[0] names the program after its first input, as `cc -o` would.
    let name = std::path::Path::new(first)
        .file_stem()
        .map_or_else(|| first.clone(), |s| s.to_string_lossy().into_owned());
    let argv: Vec<String> = std::iter::once(name).chain(program).collect();
    let status = jit.run_executable(units, &argv)?;
    // Returning from main calls exit, which runs atexit handlers and
    // flushes stdio, exactly as for a linked program.
    unsafe extern "C" {
        fn exit(status: std::ffi::c_int) -> !;
    }
    // SAFETY: exit ends the process; no Rust state needs unwinding.
    unsafe { exit(status) }
}

#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
pub(crate) fn run(_: &[String]) -> Result<(), String> {
    Err("`keel run` supports arm64 macOS only".into())
}
