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

/// Whether `arg` names an input rather than an option or option value.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn is_input(arg: &str) -> bool {
    !arg.starts_with('-')
        && [".c", ".i", ".o", ".a"]
            .iter()
            .any(|extension| arg.ends_with(extension))
}

/// Libraries and their search directories, taken out of the cc options.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[derive(Default)]
struct Libraries {
    names: Vec<(String, keel_jit::LibraryKind)>,
    library_dirs: Vec<std::path::PathBuf>,
    framework_dirs: Vec<std::path::PathBuf>,
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn take_libraries(options: Vec<String>) -> Result<(Vec<String>, Libraries), String> {
    use keel_jit::LibraryKind;
    let mut libraries = Libraries::default();
    let mut rest = Vec::new();
    let mut args = options.into_iter();
    while let Some(arg) = args.next() {
        let mut value = |flag: &str| -> Result<String, String> {
            match arg.strip_prefix(flag).filter(|v| !v.is_empty()) {
                Some(value) => Ok(value.to_owned()),
                None => args.next().ok_or(format!("`{flag}` needs a value")),
            }
        };
        if arg == "-framework" {
            let name = args.next().ok_or("`-framework` needs a name")?;
            libraries.names.push((name, LibraryKind::Framework));
        } else if arg.starts_with("-l") {
            libraries.names.push((value("-l")?, LibraryKind::Dylib));
        } else if arg.starts_with("-L") {
            libraries.library_dirs.push(value("-L")?.into());
        } else if arg.starts_with("-F") {
            libraries.framework_dirs.push(value("-F")?.into());
        } else {
            rest.push(arg);
        }
    }
    Ok((rest, libraries))
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub(crate) fn run(args: &[String]) -> Result<(), String> {
    let (compile, program): (Vec<_>, Vec<_>) =
        if let Some(split) = args.iter().position(|a| a == "--") {
            (args[..split].to_vec(), args[split + 1..].to_vec())
        } else {
            let first = args
                .iter()
                .position(|a| is_input(a))
                .ok_or("usage: keel run [cc options] <input.c> [arguments]")?;
            (args[..=first].to_vec(), args[first + 1..].to_vec())
        };
    let (inputs, options): (Vec<_>, Vec<_>) = compile.into_iter().partition(|a| is_input(a));
    if inputs.is_empty() {
        return Err("`keel run` needs an input".into());
    }
    let (options, libraries) = take_libraries(options)?;
    let mut opts = super::parse_options(&options, super::OptionCommand::Cc)?;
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
    let mut units = Vec::new();
    for input in &inputs {
        if input.ends_with(".a") || input.ends_with(".o") {
            let bytes = std::fs::read(input).map_err(|e| format!("{input}: {e}"))?;
            if input.ends_with(".a") {
                jit.add_archive(input.clone(), bytes);
            } else {
                units.push(keel_jit::Unit::MachO {
                    name: input.clone(),
                    bytes: bytes.into(),
                });
            }
            continue;
        }
        let mut module = super::c_module(&opts, input, None)?;
        opts.optimize(&mut module)
            .map_err(|e| format!("{input}: {e}"))?;
        let object = super::module_unit(&opts, module).map_err(|e| format!("{input}: {e}"))?;
        units.push(keel_jit::Unit::Object {
            name: input.clone(),
            object,
        });
    }
    let sdk = opts.sysroot.or_else(super::link::macos_sdk);
    let mut library_dirs = libraries.library_dirs;
    let mut framework_dirs = libraries.framework_dirs;
    if let Some(sdk) = &sdk {
        library_dirs.push(sdk.join("usr/lib"));
        framework_dirs.push(sdk.join("System/Library/Frameworks"));
    }
    for (name, kind) in &libraries.names {
        let dirs = match kind {
            keel_jit::LibraryKind::Dylib => &library_dirs,
            keel_jit::LibraryKind::Framework => &framework_dirs,
        };
        jit.load_library(name, *kind, dirs)?;
    }
    jit.load(units)?;
    // argv[0] names the program after its first input, as `cc -o` would.
    let name = std::path::Path::new(&inputs[0])
        .file_stem()
        .map_or_else(|| inputs[0].clone(), |s| s.to_string_lossy().into_owned());
    let argv: Vec<String> = std::iter::once(name).chain(program).collect();
    let status = jit.run_main(&argv)?;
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
