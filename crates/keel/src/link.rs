use crate::input::Source;
use crate::target::{parse_target, resolve_target};
use keel_codegen::Target;
use std::path::{Path, PathBuf};

// This is Keel's native syntax, not a partial Clang option table. Put --system
// before any Clang-only option: its entire remaining argument surface is opaque.
fn native_value_option(arg: &str) -> bool {
    matches!(
        arg,
        "-o" | "-e"
            | "-h"
            | "--soname"
            | "--entry"
            | "-T"
            | "-z"
            | "--script"
            | "--dynamic-linker"
            | "--rpath"
            | "-rpath"
            | "--sysroot"
            | "-syslibroot"
            | "-L"
            | "-l"
            | "-m"
            | "--require-export"
            | "--debug-map"
            | "--dsym"
            | "-mmacosx-version-min"
            | "-install_name"
            | "-dylib_install_name"
            | "-current_version"
            | "-compatibility_version"
    ) || elf_option(arg).is_some_and(|(kind, _, value)| kind == ElfOption::Value && value.is_none())
}

fn system_selector(args: &[String]) -> Option<usize> {
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        match arg.as_str() {
            "--system" => return Some(i),
            "--" => return None,
            "--target" | "-target" => i += 2,
            a if native_value_option(a) => i += 2,
            a if !a.starts_with('-')
                || matches!(
                    a,
                    "--dead-strip"
                        | "-dead_strip"
                        | "--icf"
                        | "-x"
                        | "--strip-local-symbols"
                        | "-r"
                        | "--relocatable"
                        | "--gc-sections"
                        | "--no-gc-sections"
                        | "--merge-constants"
                        | "--no-merge-constants"
                        | "--relax-got"
                        | "--no-relax-got"
                        | "-S"
                        | "--strip-debug"
                        | "-E"
                        | "--export-dynamic"
                        | "--no-export-dynamic"
                        | "--build-id"
                        | "-shared"
                        | "--shared"
                        | "-dylib"
                        | "-dynamiclib"
                        | "--static"
                        | "-static"
                        | "-Bstatic"
                        | "-Bdynamic"
                        | "-nostdlib"
                        | "-nostartfiles"
                        | "--pie"
                        | "-pie"
                        | "--no-pie"
                        | "-no-pie"
                        | "--whole-archive"
                        | "--no-whole-archive"
                        | "--start-group"
                        | "--end-group"
                        | "-("
                        | "-)"
                )
                || [
                    "--target=",
                    "--script=",
                    "-T",
                    "-target=",
                    "--sysroot=",
                    "--build-id=",
                    "--hash-style=",
                    "--soname=",
                    "-soname=",
                    "-mmacosx-version-min=",
                    "-l",
                    "-L",
                ]
                .iter()
                .any(|prefix| a.starts_with(prefix)) =>
            {
                i += 1
            }
            _ => return None,
        }
    }
    None
}

/// The link target, defaulting to the host, and the arguments without it.
pub(crate) fn split_target(args: &[String]) -> Result<(Target, Vec<String>), String> {
    let mut target_args = args.iter();
    while let Some(arg) = target_args.next() {
        if arg == "--" {
            break;
        }
        let target = if arg == "--target" || arg == "-target" {
            target_args.next().map(String::as_str)
        } else {
            if native_value_option(arg) {
                target_args.next();
                continue;
            }
            arg.strip_prefix("--target=")
                .or_else(|| arg.strip_prefix("-target="))
        };
        if target == Some("wasm32-unknown-unknown") {
            return Err(
                "unsupported target wasm32-unknown-unknown: native linking is unavailable".into(),
            );
        }
    }

    let mut native_args = Vec::new();
    let mut target = None;
    let mut emulation = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            native_args.push(arg.clone());
            native_args.extend(iter.cloned());
            break;
        } else if arg == "--target" || arg == "-target" {
            target = Some(parse_target(
                iter.next().ok_or("--target requires a target triple")?,
            )?);
        } else if let Some(value) = arg
            .strip_prefix("--target=")
            .or_else(|| arg.strip_prefix("-target="))
        {
            target = Some(parse_target(value)?);
        } else if let Some(name) = match arg.as_str() {
            "-m" => Some(iter.next().ok_or("-m requires an emulation name")?.as_str()),
            _ => arg.strip_prefix("-m").filter(|n| elf_emulation(n).is_ok()),
        } {
            emulation = Some(elf_emulation(name)?);
            native_args.extend(["-m".into(), name.into()]);
        } else {
            native_args.push(arg.clone());
            if native_value_option(arg)
                && let Some(value) = iter.next()
            {
                native_args.push(value.clone());
            }
        }
    }
    if let (Some(target), Some(emulation)) = (target, emulation)
        && target != emulation
    {
        return Err(format!(
            "the -m emulation is for {}, but --target is {}",
            emulation.triple(),
            target.triple()
        ));
    }
    Ok((resolve_target(target.or(emulation))?, native_args))
}

/// Whether the name that started this program is that of a linker, which a
/// link to `keel` gives it.
pub(crate) fn is_ld(program: &str) -> bool {
    let name = Path::new(program).file_name();
    name.is_some_and(|name| name == "ld" || name == "ld.keel")
}

/// Links as GNU ld does: for the host unless `-m` names a target, and with
/// only the inputs that the command line names.
pub(crate) fn run_as_ld(args: Vec<String>) -> Result<(), String> {
    let mut args = expand_response_files(&args)?;
    // Configuration scripts look for these words. libtool takes " 0." for the
    // version of an old GNU ld, so no space precedes the version.
    let version = concat!(
        "keel-",
        env!("CARGO_PKG_VERSION"),
        " (compatible with GNU ld)"
    );
    let has = |names: &[&str]| args.iter().any(|a| names.contains(&a.as_str()));
    if has(&["--version", "-version"]) {
        println!("{version}");
        return Ok(());
    }
    if has(&["--help", "-help"]) {
        println!(
            "{version}\nusage: ld.keel [options] file...\n\
             ld.keel: supported targets: elf64-x86-64 elf64-littleaarch64"
        );
        return Ok(());
    }
    let emulation = |a: &String| {
        let name = a.strip_prefix("-m");
        name.is_some_and(|name| name.is_empty() || elf_emulation(name).is_ok())
    };
    let verbose = args.len();
    args.retain(|a| !matches!(a.as_str(), "-v" | "-V"));
    if args.len() != verbose {
        println!("{version}");
        // Only `-m` is left when a script asks for the version of `$LD`.
        let rest = args
            .iter()
            .position(emulation)
            .map_or(0, |i| if args[i] == "-m" { 2 } else { 1 });
        if args.len() <= rest {
            return Ok(());
        }
    }
    if !args.iter().any(emulation) {
        let host = match resolve_target(None)? {
            Target::X86_64LinuxGnu => "elf_x86_64",
            Target::Aarch64LinuxGnu => "aarch64linux",
            _ => {
                return Err(
                    "this host has no ELF target; pass -m elf_x86_64 or -m aarch64linux".into(),
                );
            }
        };
        args.insert(0, format!("-m{host}"));
    }
    run(&args)
}

pub fn run(args: &[String]) -> Result<(), String> {
    // Only the Keel prefix selects the route. Once selected, Clang owns the
    // opaque argument surface (including response/config files and environment).
    if let Some(system) = system_selector(args) {
        let mut command = std::process::Command::new("clang");
        for (i, arg) in args.iter().enumerate() {
            if i == system {
                continue;
            }
            command.arg(if matches!(arg.as_str(), "--sysroot" | "-syslibroot") {
                "-isysroot"
            } else {
                arg
            });
        }
        let status = command
            .status()
            .map_err(|e| format!("system linker: {e}"))?;
        return if status.success() {
            Ok(())
        } else {
            Err(format!("system linker exited with {status}"))
        };
    }

    let args = &expand_response_files(args)?;
    let (target, native_args) = split_target(args)?;
    if target == Target::Thumbv7emNoneEabi {
        return crate::thumb::link(&native_args);
    }
    if let Some(machine) = keel_link::elf::Machine::for_target(target) {
        return run_elf(&native_args, machine);
    }
    let args = &native_args;

    let mut inputs = Vec::new();
    // `-l` names and dylib or TBD paths, in command-line order.
    let mut libraries: Vec<Result<String, PathBuf>> = Vec::new();
    let mut search = Vec::new();
    let mut rpaths = Vec::new();
    let mut dylib = false;
    let mut install_name = None;
    let mut current_version = 0x10000;
    let mut compatibility_version = 0x10000;
    let mut output = PathBuf::from("a.out");
    let mut root = None;
    let mut debug_directory = None;
    let mut dsym: Option<PathBuf> = None;
    let mut dead_strip = false;
    let mut icf = false;
    let mut strip_local_symbols = false;
    let mut required_exports = Vec::new();
    let mut minimum = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" => {
                for rest in args.by_ref() {
                    if rest.ends_with(".dylib") || rest.ends_with(".tbd") {
                        libraries.push(Err(PathBuf::from(rest)));
                    } else {
                        inputs.push(PathBuf::from(rest));
                    }
                }
                break;
            }
            "--dead-strip" | "-dead_strip" => dead_strip = true,
            "--icf" => icf = true,
            "-x" | "--strip-local-symbols" => strip_local_symbols = true,
            "--require-export" => required_exports.push(
                args.next()
                    .ok_or("--require-export requires a symbol")?
                    .clone(),
            ),
            "--debug-map" => {
                debug_directory = Some(PathBuf::from(
                    args.next().ok_or("--debug-map requires a directory")?,
                ))
            }
            "--dsym" => {
                dsym = Some(PathBuf::from(
                    args.next().ok_or("--dsym requires an output path")?,
                ))
            }
            "-o" => output = args.next().ok_or("-o requires a path")?.into(),
            "--sysroot" | "-syslibroot" => {
                root = Some(PathBuf::from(
                    args.next().ok_or("--sysroot requires a path")?,
                ))
            }
            "-l" => libraries.push(Ok(args.next().ok_or("-l requires a library")?.clone())),
            "-L" => search.push(PathBuf::from(args.next().ok_or("-L requires a directory")?)),
            "-dylib" | "-dynamiclib" | "-shared" | "--shared" => dylib = true,
            "-install_name" | "-dylib_install_name" => {
                install_name = Some(args.next().ok_or("-install_name requires a name")?.clone())
            }
            "-current_version" => {
                current_version =
                    version(args.next().ok_or("-current_version requires a version")?)?
            }
            "-compatibility_version" => {
                compatibility_version = version(
                    args.next()
                        .ok_or("-compatibility_version requires a version")?,
                )?
            }
            "-rpath" | "--rpath" => {
                rpaths.push(args.next().ok_or("-rpath requires a path")?.clone())
            }
            "-mmacosx-version-min" => {
                minimum = Some(version(args.next().ok_or("minimum version required")?)?)
            }
            a if a.starts_with("-l") => libraries.push(Ok(a[2..].into())),
            a if a.starts_with("-L") => search.push(PathBuf::from(&a[2..])),
            a if a.starts_with("--sysroot=") => {
                root = Some(PathBuf::from(a.strip_prefix("--sysroot=").unwrap()));
            }
            a if a.starts_with("-mmacosx-version-min=") => {
                minimum = Some(version(a.strip_prefix("-mmacosx-version-min=").unwrap())?)
            }
            a if a.starts_with('-') => {
                return Err(format!(
                    "unsupported native linker option `{a}`; use `keel link --system` for the Clang link path"
                ));
            }
            a if a.ends_with(".dylib") || a.ends_with(".tbd") => {
                libraries.push(Err(PathBuf::from(a)))
            }
            _ => inputs.push(PathBuf::from(arg)),
        }
    }
    if inputs.is_empty() {
        return Err("usage: keel link [--system] [--sysroot SDK] [-dylib] [-L DIR] [-l NAME] <input.o|input.a|lib.dylib>... -o output".into());
    }
    if !dylib
        && (install_name.is_some()
            || current_version != 0x10000
            || compatibility_version != 0x10000)
    {
        return Err("-install_name and dylib versions require -dylib".into());
    }
    let root = match root.or_else(|| {
        std::env::var_os("SDKROOT")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    }) {
        Some(root) => root,
        None => {
            if !cfg!(target_os = "macos") {
                return Err(
                    "macOS SDK required for Darwin linking; pass --sysroot or set SDKROOT".into(),
                );
            }
            macos_sdk().ok_or("SDK discovery failed; pass --sysroot")?
        }
    };
    // Imports bind to the first library that exports them, so libSystem comes
    // last, where Clang puts it. An explicit library can replace its functions.
    libraries.push(Ok("System".to_owned()));
    let mut interfaces = Vec::new();
    for library in libraries {
        match library {
            Ok(name) => {
                let path = find_library(&search, &root, &name)?;
                if path.extension().is_some_and(|e| e == "a") {
                    inputs.push(path);
                } else {
                    interfaces.push(path);
                }
            }
            Err(path) => interfaces.push(path),
        }
    }
    let dylibs = load_dylibs(&root, &interfaces, read_interface)?;
    let owned: Vec<_> = inputs
        .iter()
        .map(|p| {
            Source::open(p)
                .map(|b| (p.to_string_lossy().into_owned(), b))
                .map_err(|e| format!("{}: {e}", p.display()))
        })
        .collect::<Result<_, _>>()?;
    let mut inputs: Vec<_> = owned
        .iter()
        .map(|(name, source)| keel_link::Input {
            name,
            bytes: source.bytes(),
        })
        .collect();
    let runtime = inputs
        .iter()
        .any(|input| uses_complex_division(input.bytes))
        .then(darwin_builtins)
        .flatten();
    if let Some(bytes) = &runtime {
        inputs.push(keel_link::Input {
            name: "libclang_rt.osx.a",
            bytes,
        });
    }
    if dsym.is_some() && debug_directory.is_none() {
        debug_directory = Some(output.with_extension("debug-objects"));
    }
    let debug_directory = debug_directory
        .map(|p| {
            if p.is_absolute() {
                Ok(p)
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(p))
                    .map_err(|e| e.to_string())
            }
        })
        .transpose()?;
    // Like Clang, default the deployment target to `MACOSX_DEPLOYMENT_TARGET`,
    // then to the SDK version. macOS 11 is the floor for an unknown SDK.
    let sdk = sdk_version(&root);
    let minimum = match minimum {
        Some(minimum) => minimum,
        None => match std::env::var("MACOSX_DEPLOYMENT_TARGET") {
            Ok(value) if !value.is_empty() => {
                version(&value).map_err(|e| format!("MACOSX_DEPLOYMENT_TARGET: {e}"))?
            }
            _ => sdk.max(11 << 16),
        },
    };
    let warnings = keel_link::link_signed(
        &inputs,
        keel_link::Options {
            dylibs,
            dead_strip,
            icf,
            strip_local_symbols,
            required_exports,
            minimum_macos: minimum,
            sdk_version: sdk,
            debug_directory,
            // ld64 records the output path as given when no name is set.
            library: dylib.then(|| keel_link::Library {
                install_name: install_name.unwrap_or_else(|| output.to_string_lossy().into_owned()),
                current_version,
                compatibility_version,
            }),
            rpaths,
        },
        &output,
    )?;
    for warning in &warnings {
        eprintln!("keel link: warning: {warning}");
    }
    if let Some(path) = dsym {
        let result = std::process::Command::new("/usr/bin/dsymutil")
            .arg(&output)
            .arg("-o")
            .arg(path)
            .output()
            .map_err(|e| format!("dsymutil: {e}"))?;
        if !result.status.success() {
            return Err(format!(
                "dsymutil failed: {}",
                String::from_utf8_lossy(&result.stderr)
            ));
        }
        if !result.stderr.is_empty() {
            eprint!("{}", String::from_utf8_lossy(&result.stderr));
        }
    }
    Ok(())
}

pub(super) fn complex_division(name: &str) -> bool {
    matches!(name, "___divsc3" | "___divdc3")
}

fn contains_complex_division_name(bytes: &[u8]) -> bool {
    bytes
        .windows(9)
        .any(|w| w == b"___divsc3" || w == b"___divdc3")
}

pub(super) fn uses_complex_division(bytes: &[u8]) -> bool {
    use object::{Object, ObjectSymbol, read::archive::ArchiveFile};
    // Mach-O symbol names live uncompressed in the string table; skip object
    // and archive parsing altogether unless either helper name appears in bytes.
    if !contains_complex_division_name(bytes) {
        return false;
    }
    let imports = |data: &[u8]| {
        contains_complex_division_name(data)
            && object::read::macho::MachOFile64::<object::LittleEndian>::parse(data).is_ok_and(
                |object| {
                    object
                        .symbols()
                        .any(|s| s.is_undefined() && s.name().is_ok_and(complex_division))
                },
            )
    };
    if bytes.starts_with(b"!<arch>\n") {
        return ArchiveFile::parse(bytes).is_ok_and(|archive| {
            archive
                .members()
                .flatten()
                .any(|m| m.data(bytes).is_ok_and(imports))
        });
    }
    imports(bytes)
}

// Darwin exports complex multiplication from libSystem, but supplies division
// in compiler-rt. Append a fallback archive after explicit providers. Hosts
// without the Apple toolchain retain the normal undefined-symbol diagnostic.
pub(super) fn darwin_builtins() -> Option<Vec<u8>> {
    use object::read::archive::ArchiveFile;
    let output = std::process::Command::new("xcrun")
        .args([
            "--sdk",
            "macosx",
            "clang",
            "-arch",
            "arm64",
            "-print-libgcc-file-name",
        ])
        .output()
        .ok()
        .filter(|out| out.status.success())?;
    let file = Source::open(std::str::from_utf8(&output.stdout).ok()?.trim()).ok()?;
    let bytes = keel_link::archive::arm64_slice(file.bytes()).ok()?;
    let archive = ArchiveFile::parse(bytes).ok()?;
    let mut inputs = Vec::new();
    for member in archive.members() {
        let member = member.ok()?;
        if matches!(member.name(), b"divdc3.c.o" | b"divsc3.c.o") {
            inputs.push(keel_link::Input {
                name: std::str::from_utf8(member.name()).ok()?,
                bytes: member.data(bytes).ok()?,
            });
        }
    }
    keel_link::archive::build(&inputs, Target::Aarch64AppleDarwin).ok()
}

/// The SDK that `xcrun --sdk macosx --show-sdk-path` prints when `SDKROOT`
/// is unset. Running xcrun takes several milliseconds per process. For the
/// Command Line Tools developer directory, `/usr/bin/xcrun` answers
/// `SDKs/MacOSX.sdk` inside it, so read that directly. Other developer
/// directories, such as Xcode's, run their own xcrun, so ask it.
pub(crate) fn macos_sdk() -> Option<PathBuf> {
    const COMMAND_LINE_TOOLS: &str = "/Library/Developer/CommandLineTools";
    let developer = std::env::var_os("DEVELOPER_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::fs::read_link("/var/db/xcode_select_link").ok());
    if developer.as_deref() == Some(Path::new(COMMAND_LINE_TOOLS)) {
        let sdk = Path::new(COMMAND_LINE_TOOLS).join("SDKs/MacOSX.sdk");
        if sdk.is_dir() {
            return Some(sdk);
        }
    }
    xcrun_sdk()
}

fn xcrun_sdk() -> Option<PathBuf> {
    let out = std::process::Command::new("xcrun")
        .args(["--sdk", "macosx", "--show-sdk-path"])
        .output()
        .ok()
        .filter(|out| out.status.success())?;
    Some(PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

/// The file `-lNAME` names: `libNAME.tbd`, `.dylib` or `.a` in the first
/// `-L` directory that has one, as ld64 searches, then the SDK's TBD.
fn find_library(search: &[PathBuf], root: &Path, name: &str) -> Result<PathBuf, String> {
    if name.is_empty() || name.contains('/') {
        return Err("library names must be nonempty basenames".into());
    }
    for dir in search {
        for extension in ["tbd", "dylib", "a"] {
            let path = dir.join(format!("lib{name}.{extension}"));
            if path.is_file() {
                return Ok(path);
            }
        }
    }
    Ok(root.join("usr/lib").join(format!("lib{name}.tbd")))
}

/// A TBD file's interface, or a built dylib's.
fn read_interface(path: &Path, root: &Path) -> Result<keel_link::Dylib, String> {
    if path.extension().is_some_and(|e| e == "tbd") {
        return keel_link::Dylib::from_tbd(path, root).map_err(String::from);
    }
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    keel_link::Dylib::from_macho(&path.to_string_lossy(), &bytes).map_err(String::from)
}

fn load_dylibs(
    root: &Path,
    libraries: &[PathBuf],
    mut read: impl FnMut(&Path, &Path) -> Result<keel_link::Dylib, String>,
) -> Result<Vec<keel_link::Dylib>, String> {
    let mut dylibs = Vec::new();
    // This set belongs to one link with one sysroot and the parser's fixed
    // macOS arm64 target. Reuse the entire successfully parsed reexport graph
    // for aliases of that file, never for another file with the same install
    // name. Keep parsing the requested path so diagnostics retain its spelling.
    let mut parsed_files = std::collections::BTreeSet::new();
    for path in libraries {
        // Identity lookup is only an optimization. Let the reader report any
        // failure using its existing error handling rather than canonicalize's.
        let identity = path.canonicalize().ok();
        if identity.as_ref().is_some_and(|p| parsed_files.contains(p)) {
            continue;
        }
        let interface = read(path, root)?;
        if let Some(identity) = identity {
            parsed_files.insert(identity);
        }
        if !dylibs
            .iter()
            .any(|d: &keel_link::Dylib| d.install_name == interface.install_name)
        {
            dylibs.push(interface);
        }
    }
    Ok(dylibs)
}

fn version(s: &str) -> Result<u32, String> {
    let parts = s
        .split('.')
        .map(str::parse::<u32>)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "invalid macOS version")?;
    if parts.is_empty()
        || parts.len() > 3
        || parts[0] > 65535
        || parts.iter().skip(1).any(|v| *v > 255)
    {
        return Err("invalid macOS version".into());
    }
    Ok((parts[0] << 16)
        | (parts.get(1).copied().unwrap_or(0) << 8)
        | parts.get(2).copied().unwrap_or(0))
}
pub(crate) fn sdk_version(root: &Path) -> u32 {
    // Build-version SDK is informational; 0 means unspecified when the SDK
    // metadata isn't available, rather than guessing from a symlink name.
    let Ok(text) = std::fs::read_to_string(root.join("SDKSettings.json")) else {
        return 0;
    };
    text.split('"')
        .collect::<Vec<_>>()
        .windows(4)
        .find_map(|w| {
            if w[0] == "Version" {
                version(w[2]).ok()
            } else {
                None
            }
        })
        .unwrap_or(0)
}

fn append_elf_script(script: &mut Option<String>, path: &str) -> Result<(), String> {
    use std::io::Read;
    let combined = script.get_or_insert_with(String::new);
    let remaining = (1024usize * 1024).saturating_sub(combined.len().saturating_add(1));
    let file = std::fs::File::open(path).map_err(|e| format!("{path}: {e}"))?;
    let mut text = String::new();
    file.take(remaining as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|e| format!("{path}: {e}"))?;
    if text.len() > remaining {
        return Err("linker scripts exceed 1 MiB limit".into());
    }
    combined.push_str(&text);
    combined.push('\n');
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ElfOption {
    /// Takes no value.
    Flag,
    /// Takes a value, after `=` or as the next argument.
    Value,
    /// Takes a value only after `=`.
    Inline,
    /// Asks for what the linker does anyway, or tunes how another linker
    /// works without changing what the output does.
    Ignored,
    /// `Ignored`, with a value.
    IgnoredValue,
}

/// Splits a GNU ld long option into its kind, its two-dash name and the value
/// after `=`. GNU ld lets these names take one dash, so they must not be read
/// as a short option with an attached value (`-e`, `-T`, `-L`, `-l`).
fn elf_option(arg: &str) -> Option<(ElfOption, String, Option<&str>)> {
    use ElfOption::*;
    let rest = arg.strip_prefix('-')?;
    let rest = rest.strip_prefix('-').unwrap_or(rest);
    let (name, value) = match rest.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (rest, None),
    };
    let kind = match name {
        "Bdynamic"
        | "Bstatic"
        | "as-needed"
        | "no-as-needed"
        | "pop-state"
        | "push-state"
        | "build-id"
        | "end-group"
        | "export-dynamic"
        | "fix-cortex-a53-843419"
        | "gc-sections"
        | "merge-constants"
        | "no-export-dynamic"
        | "no-gc-sections"
        | "no-dynamic-linker"
        | "no-merge-constants"
        | "no-pie"
        | "no-relax"
        | "no-relax-got"
        | "no-whole-archive"
        | "print-map"
        | "nostartfiles"
        | "nostdlib"
        | "pie"
        | "relax"
        | "relax-got"
        | "relocatable"
        | "shared"
        | "start-group"
        | "static"
        | "strip-debug"
        | "strip-all"
        | "discard-all"
        | "discard-locals"
        | "whole-archive"
            if value.is_none() =>
        {
            Flag
        }
        "disable-new-dtags" | "enable-new-dtags" if value.is_none() => Flag,
        "Bno-symbolic"
        | "Bsymbolic"
        | "Bsymbolic-functions"
        | "Bsymbolic-non-weak-functions"
        | "fatal-warnings"
        | "no-fatal-warnings"
        | "no-undefined"
        | "no-undefined-version"
        | "undefined-version"
            if value.is_none() =>
        {
            Flag
        }
        "dynamic-linker" | "entry" | "library" | "library-path" | "rpath" | "script" | "soname"
        | "sysroot" => Value,
        "Map"
        | "compress-debug-sections"
        | "defsym"
        | "dependency-file"
        | "dynamic-list"
        | "exclude-libs"
        | "export-dynamic-symbol"
        | "undefined"
        | "wrap"
        | "version-script" => Value,
        "build-id" | "hash-style" | "Tbss" | "Tdata" | "Ttext" | "Ttext-segment"
        | "Trodata-segment" | "Tldata-segment" => Inline,
        "EL"
        | "allow-shlib-undefined"
        | "eh-frame-hdr"
        | "color-diagnostics"
        | "no-keep-memory"
        | "no-warn-execstack"
        | "no-warn-mismatch"
        | "no-warn-rwx-segments"
        | "warn-common"
        | "warn-shared-textrel"
        | "no-add-needed"
        | "no-copy-dt-needed-entries"
        | "sort-common"
        | "flto"
            if value.is_none() =>
        {
            Ignored
        }
        // Relative relocations stay in `.rela.dyn`, which every loader reads.
        "pack-dyn-relocs" | "color-diagnostics" | "icf" if value.is_some() => Ignored,
        "plugin" | "rpath-link" => IgnoredValue,
        "plugin-opt" => IgnoredValue,
        // Options that only exist to be rejected by their full name.
        "emit-relocs" | "error-unresolved-symbols" => Inline,
        _ => return None,
    };
    Some((kind, format!("--{name}"), value))
}

/// The target of a GNU ld emulation name (`-m NAME`).
fn elf_emulation(name: &str) -> Result<Target, String> {
    match name {
        "elf_x86_64" => Ok(Target::X86_64LinuxGnu),
        "aarch64linux" | "aarch64elf" => Ok(Target::Aarch64LinuxGnu),
        _ => Err(format!("unsupported linker emulation `{name}`")),
    }
}

/// Replaces each `@FILE` argument with the arguments in FILE, as GNU ld does:
/// whitespace separates them, quotes group and a backslash escapes. An
/// argument whose file does not exist stays as it is.
fn expand_response_files(args: &[String]) -> Result<Vec<String>, String> {
    fn expand(args: Vec<String>, depth: usize, out: &mut Vec<String>) -> Result<(), String> {
        for arg in args {
            let Some(path) = arg.strip_prefix('@').filter(|p| Path::new(p).is_file()) else {
                out.push(arg);
                continue;
            };
            if depth == 8 {
                return Err(format!("{path}: response files nest too deeply"));
            }
            let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
            expand(response_arguments(&text), depth + 1, out)?;
        }
        Ok(())
    }
    if !args.iter().any(|a| a.starts_with('@')) {
        return Ok(args.to_vec());
    }
    let mut out = Vec::new();
    expand(args.to_vec(), 0, &mut out)?;
    Ok(out)
}

fn response_arguments(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current: Option<String> = None;
    let mut quote = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (_, '\\') => current.get_or_insert_default().extend(chars.next()),
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => {
                quote = Some(c);
                current.get_or_insert_default();
            }
            (None, c) if c.is_whitespace() => out.extend(current.take()),
            _ => current.get_or_insert_default().push(c),
        }
    }
    out.extend(current);
    out
}

fn read_text(path: &str) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))
}

/// Parses an ELF `--build-id=STYLE` value.
fn elf_build_id(style: &str) -> Result<keel_link::elf::BuildId, String> {
    use keel_link::elf::BuildId;
    match style {
        "none" => Ok(BuildId::None),
        // The other names ask for any digest of the contents.
        "sha1" | "fast" | "tree" => Ok(BuildId::Sha1),
        "md5" => Ok(BuildId::Short),
        "uuid" => {
            use std::hash::{BuildHasher, RandomState};
            let random = || RandomState::new().hash_one(0u8).to_le_bytes();
            Ok(BuildId::Bytes([random(), random()].concat()))
        }
        hex => hex
            .strip_prefix("0x")
            .filter(|d| !d.is_empty() && d.len() % 2 == 0)
            .and_then(|d| {
                (0..d.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(d.get(i..i + 2)?, 16).ok())
                    .collect::<Option<Vec<_>>>()
            })
            .map(BuildId::Bytes)
            .ok_or_else(|| {
                format!(
                    "unsupported --build-id style `{style}`; use sha1, md5, uuid, none or 0x<hex>"
                )
            }),
    }
}

/// Applies a `-z KEYWORD` option.
fn elf_keyword(keyword: &str, options: &mut keel_link::elf::Options) -> Result<(), String> {
    match keyword {
        // Output is laid out, bound and protected this way in any case.
        "lazy"
        | "noexecstack"
        | "nopack-relative-relocs"
        | "nostart-stop-gc"
        | "now"
        | "relro"
        | "separate-code"
        | "text"
        | "undefs" => {}
        // Relative relocations stay in `.rela.dyn`, which every loader reads.
        "pack-relative-relocs" => {}
        _ if keyword.starts_with("common-page-size=") => {}
        "defs" => options.no_undefined = true,
        "nodelete" => options.loader_flags.no_delete = true,
        "origin" => options.loader_flags.origin = true,
        _ => {
            let number = |text: &str| {
                match text.strip_prefix("0x") {
                    Some(hex) => u64::from_str_radix(hex, 16),
                    None => text.parse(),
                }
                .map_err(|_| format!("invalid number in -z option `{keyword}`"))
            };
            if let Some(size) = keyword.strip_prefix("max-page-size=") {
                options.max_page_size =
                    Some(number(size).map_err(|_| format!("invalid maximum page size `{size}`"))?);
            } else if let Some(size) = keyword.strip_prefix("stack-size=") {
                options.stack_size = number(size)?;
            } else {
                return Err(format!("unsupported native ELF -z option `{keyword}`"));
            }
        }
    }
    Ok(())
}

fn run_elf(args: &[String], machine: keel_link::elf::Machine) -> Result<(), String> {
    use keel_link::elf::{Discard, Symbolic};
    use keel_link::elf_selection::{Request as SelectionRequest, Selection};
    enum Request {
        Path(PathBuf, Option<Source>),
        Library(String, bool),
        Control(SelectionRequest<'static>),
    }
    let mut requests = Vec::new();
    let mut directories = Vec::new();
    let mut sysroot = None;
    let mut output = PathBuf::from("a.out");
    let mut options = keel_link::elf::Options {
        machine,
        ..Default::default()
    };
    let mut force_static = false;
    let mut fatal_warnings = false;
    let mut dependency_file = None;
    let mut map = None;
    let mut wraps = Vec::new();
    let mut static_libraries = false;
    let mut group_depth = 0usize;
    // The `-Bstatic` setting saved by each `--push-state`.
    let mut states = Vec::new();
    let mut relocatable = false;
    // Compiler drivers always pass `-m` and name every runtime input
    // themselves, so nothing is added to their command lines.
    let mut driver = false;
    let mut nostdlib = false;
    let mut nostartfiles = false;
    let mut pie = None;
    let mut args = args.iter();
    while let Some(original) = args.next() {
        let parsed = elf_option(original);
        let (arg, inline) = match &parsed {
            Some((ElfOption::Ignored, ..)) => continue,
            Some((ElfOption::IgnoredValue, name, inline)) => {
                if inline.is_none() && args.next().is_none() {
                    return Err(format!("{name} requires a value"));
                }
                continue;
            }
            Some((_, name, inline)) => (name.as_str(), *inline),
            None => (original.as_str(), None),
        };
        let mut value = || {
            inline
                .map(str::to_owned)
                .or_else(|| args.next().cloned())
                .ok_or_else(|| format!("{arg} requires a value"))
        };
        match arg {
            "-o" => output = value()?.into(),
            "-e" | "--entry" => {
                options.entry = value()?;
                options.entry_override = Some(options.entry.clone());
            }
            "-m" => {
                value()?;
                driver = true;
            }
            "-z" => elf_keyword(&value()?, &mut options)?,
            "-T" | "--script" => append_elf_script(&mut options.script, &value()?)?,
            "-r" | "--relocatable" => relocatable = true,
            "--nostdlib" => nostdlib = true,
            "--nostartfiles" => nostartfiles = true,
            "--pie" => pie = Some(true),
            "--no-pie" => pie = Some(false),
            "--whole-archive" => requests.push(Request::Control(SelectionRequest::WholeArchive)),
            "--no-whole-archive" => {
                requests.push(Request::Control(SelectionRequest::NoWholeArchive))
            }
            "--start-group" | "-(" => {
                group_depth += 1;
                requests.push(Request::Control(SelectionRequest::StartGroup));
            }
            "--end-group" | "-)" => {
                group_depth = group_depth
                    .checked_sub(1)
                    .ok_or("--end-group without --start-group")?;
                requests.push(Request::Control(SelectionRequest::EndGroup));
            }
            "--as-needed" => requests.push(Request::Control(SelectionRequest::AsNeeded)),
            "--no-as-needed" => requests.push(Request::Control(SelectionRequest::NoAsNeeded)),
            "--push-state" => {
                states.push(static_libraries);
                requests.push(Request::Control(SelectionRequest::PushState));
            }
            "--pop-state" => {
                static_libraries = states.pop().ok_or("--pop-state without --push-state")?;
                requests.push(Request::Control(SelectionRequest::PopState));
            }
            "--gc-sections" => options.gc_sections = true,
            "--no-gc-sections" => options.gc_sections = false,
            "--merge-constants" => options.merge_constants = true,
            "--no-merge-constants" => options.merge_constants = false,
            "-S" | "--strip-debug" => options.strip_debug = true,
            "-s" | "--strip-all" => options.strip_all = true,
            "-x" | "--discard-all" => options.discard = Discard::All,
            "-X" | "--discard-locals" => options.discard = Discard::Temporaries,
            "-E" | "--export-dynamic" => options.export_dynamic = true,
            "--no-export-dynamic" => options.export_dynamic = false,
            "--shared" => options.shared = true,
            "--soname" | "-h" => options.soname = Some(value()?),
            "--build-id" => {
                options.build_id = match inline {
                    Some(style) => elf_build_id(style)?,
                    None => keel_link::elf::BuildId::Sha1,
                }
            }
            "--hash-style" => {
                use keel_link::elf::HashStyle;
                options.hash_style = match inline.unwrap_or_default() {
                    "sysv" => HashStyle::Sysv,
                    "gnu" => HashStyle::Gnu,
                    "both" => HashStyle::Both,
                    style => return Err(format!("unsupported --hash-style `{style}`")),
                }
            }
            // It names an AArch64 processor, so other targets ignore it.
            "--fix-cortex-a53-843419" => options.fix_cortex_a53_843419 = true,
            "--defsym" => {
                let definition = value()?;
                let (name, target) = definition
                    .split_once('=')
                    .ok_or("--defsym requires NAME=VALUE")?;
                options.defined.push((name.into(), target.into()));
            }
            "--dependency-file" => dependency_file = Some(PathBuf::from(value()?)),
            "--compress-debug-sections" => match value()?.as_str() {
                "none" => {}
                "zlib" | "zlib-gabi" | "zlib-gnu" | "zstd" => {
                    eprintln!("keel link: warning: debug sections are written uncompressed");
                }
                other => return Err(format!("unknown debug section compression `{other}`")),
            },
            "--Map" => map = Some(value()?),
            "-M" | "--print-map" => map = Some("-".to_owned()),
            "--disable-new-dtags" => options.legacy_rpath = true,
            "--enable-new-dtags" => options.legacy_rpath = false,
            "--version-script" => {
                let text = read_text(&value()?)?;
                if options.version_script.replace(text).is_some() {
                    return Err("--version-script can be given only once".into());
                }
            }
            "--undefined-version" => options.no_undefined_version = false,
            "--no-undefined-version" => options.no_undefined_version = true,
            "--dynamic-list" => options.dynamic_lists.push(read_text(&value()?)?),
            "--export-dynamic-symbol" => options.export_dynamic_symbols.push(value()?),
            "--exclude-libs" => options.exclude_libs.extend(
                value()?
                    .split([',', ':'])
                    .filter(|l| !l.is_empty())
                    .map(str::to_owned),
            ),
            "--Bsymbolic" => options.symbolic = Symbolic::All,
            "--Bsymbolic-functions" => options.symbolic = Symbolic::Functions,
            "--Bsymbolic-non-weak-functions" => options.symbolic = Symbolic::NonWeakFunctions,
            "--Bno-symbolic" => options.symbolic = Symbolic::None,
            "--no-undefined" => options.no_undefined = true,
            "-u" | "--undefined" => options.undefined.push(value()?),
            "--wrap" => wraps.push(keel_link::elf_selection::Wrap::new(&value()?)),
            "--fatal-warnings" => fatal_warnings = true,
            "--no-fatal-warnings" => fatal_warnings = false,
            "--relax" | "--relax-got" => options.relax_got = true,
            "--no-relax" | "--no-relax-got" => options.relax_got = false,
            "--dynamic-linker" => options.interpreter = value()?,
            "--no-dynamic-linker" => options.no_interpreter = true,
            "--rpath" => options.runpath.push(value()?),
            "--sysroot" => sysroot = Some(PathBuf::from(value()?)),
            "-L" | "--library-path" => directories.push(PathBuf::from(value()?)),
            "-l" | "--library" => requests.push(Request::Library(value()?, static_libraries)),
            "--static" => force_static = true,
            "--Bstatic" => static_libraries = true,
            "--Bdynamic" => static_libraries = false,
            "--" => {
                requests.extend(args.map(|a| Request::Path(a.into(), None)));
                break;
            }
            "--Ttext" | "--Tdata" | "--Tbss" => {
                return Err(format!(
                    "unsupported native ELF linker option `{original}`; set section addresses in a linker script (-T)"
                ));
            }
            _ if parsed.is_some() => {
                return Err(format!("unsupported native ELF linker option `{original}`"));
            }
            a if a.starts_with("-e") => {
                options.entry = a[2..].into();
                options.entry_override = Some(options.entry.clone());
            }
            a if a.starts_with("-u") => options.undefined.push(a[2..].into()),
            a if a.starts_with("-z") => elf_keyword(&a[2..], &mut options)?,
            a if a.starts_with("-h") => options.soname = Some(a[2..].to_owned()),
            a if a.starts_with("-T") => append_elf_script(&mut options.script, &a[2..])?,
            a if a.starts_with("-L") => directories.push(PathBuf::from(&a[2..])),
            a if a.starts_with("-l") => {
                requests.push(Request::Library(a[2..].into(), static_libraries))
            }
            // An optimization level for the linker's own work.
            a if a
                .strip_prefix("-O")
                .is_some_and(|n| n.parse::<u8>().is_ok()) => {}
            a if a.starts_with('-') => {
                return Err(format!("unsupported native ELF linker option `{original}`"));
            }
            _ => requests.push(Request::Path(PathBuf::from(arg), None)),
        }
    }
    if force_static {
        for request in &mut requests {
            if let Request::Library(_, static_only) = request {
                *static_only = true;
            }
        }
    }
    if group_depth != 0 {
        return Err("--start-group without --end-group".into());
    }
    if !requests.iter().any(|r| !matches!(r, Request::Control(_))) {
        return Err("no input files".into());
    }
    // Cross links consult only explicitly supplied paths or the target sysroot.
    // Native Linux links also search conventional target-library directories.
    if let Some(root) = sysroot
        .clone()
        .or_else(|| cfg!(target_os = "linux").then(|| PathBuf::from("/")))
    {
        for dir in [
            if machine == keel_link::elf::Machine::Aarch64 {
                "lib/aarch64-linux-gnu"
            } else {
                "lib/x86_64-linux-gnu"
            },
            if machine == keel_link::elf::Machine::Aarch64 {
                "usr/lib/aarch64-linux-gnu"
            } else {
                "usr/lib/x86_64-linux-gnu"
            },
            "lib64",
            "usr/lib64",
            "lib",
            "usr/lib",
        ] {
            directories.push(root.join(dir));
        }
    }
    fn find_library(
        name: &str,
        static_only: bool,
        directories: &[PathBuf],
    ) -> Result<PathBuf, String> {
        if name.is_empty() || name.contains('/') || name.contains('\0') {
            return Err("library names must be nonempty basenames".into());
        }
        let candidates = if let Some(exact) = name.strip_prefix(':') {
            vec![exact.to_owned()]
        } else if static_only {
            vec![format!("lib{name}.a")]
        } else {
            vec![format!("lib{name}.so"), format!("lib{name}.a")]
        };
        directories
            .iter()
            .flat_map(|d| candidates.iter().map(move |n| d.join(n)))
            .find(|p| p.is_file())
            .ok_or_else(|| format!("library `{name}` not found; pass -L or --sysroot"))
    }
    // Resolves `-l` names and replaces library scripts, such as glibc's
    // `libc.so`, with the inputs they name.
    fn resolve(
        request: Request,
        directories: &[PathBuf],
        sysroot: Option<&Path>,
        driver: bool,
        out: &mut Vec<Request>,
        depth: usize,
    ) -> Result<(), String> {
        use crate::elf_runtime::ScriptItem;
        let (path, static_only) = match request {
            Request::Library(name, static_only) => {
                (find_library(&name, static_only, directories)?, static_only)
            }
            Request::Path(path, Some(source)) => {
                out.push(Request::Path(path, Some(source)));
                return Ok(());
            }
            Request::Path(path, None) => (path, false),
            control => {
                out.push(control);
                return Ok(());
            }
        };
        let source = Source::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let Some(items) = crate::elf_runtime::library_script_from_bytes(&path, source.bytes())?
        else {
            out.push(Request::Path(path, Some(source)));
            return Ok(());
        };
        drop(source);
        if depth == 8 {
            return Err(format!(
                "{}: library scripts nest too deeply",
                path.display()
            ));
        }
        // Like GNU ld, look for absolute names from a script found inside the
        // sysroot within the sysroot.
        let inside = sysroot.filter(|root| path.starts_with(root));
        for item in items {
            let request = match item {
                ScriptItem::StartGroup => Request::Control(SelectionRequest::StartGroup),
                ScriptItem::EndGroup => Request::Control(SelectionRequest::EndGroup),
                ScriptItem::StartAsNeeded => {
                    out.push(Request::Control(SelectionRequest::PushState));
                    if !driver {
                        // Outside driver command lines, every library that a
                        // script lists is recorded as needed.
                        continue;
                    }
                    Request::Control(SelectionRequest::AsNeeded)
                }
                ScriptItem::EndAsNeeded => Request::Control(SelectionRequest::PopState),
                ScriptItem::Library(name) => Request::Library(name, static_only),
                ScriptItem::Path(name) => {
                    let named = PathBuf::from(&name);
                    Request::Path(
                        match inside {
                            Some(root) if named.is_absolute() => {
                                root.join(name.trim_start_matches('/'))
                            }
                            _ if named.is_absolute() || named.is_file() => named,
                            _ => directories
                                .iter()
                                .map(|d| d.join(&name))
                                .find(|p| p.is_file())
                                .ok_or_else(|| {
                                    format!("{}: input `{name}` not found", path.display())
                                })?,
                        },
                        None,
                    )
                }
            };
            resolve(request, directories, sysroot, driver, out, depth + 1)?;
        }
        Ok(())
    }
    let mut resolved = Vec::new();
    for request in requests {
        resolve(
            request,
            &directories,
            sysroot.as_deref(),
            driver,
            &mut resolved,
            0,
        )?;
    }
    let mut requests = resolved;
    let named = |requests: &[Request], names: &[&str]| {
        requests.iter().any(|r| {
            matches!(r, Request::Path(p, _)
                if p.file_name().is_some_and(|n| names.iter().any(|name| n == *name)))
        })
    };
    // An object that defines `main` without `_start` makes a hosted C
    // program: add the C runtime objects and C library a C driver supplies,
    // as the Mach-O path adds libSystem.
    let defines_main_without_start = || {
        let mut has_main = false;
        for request in &requests {
            if let Request::Path(_, Some(source)) = request {
                let (defines_main, defines_start) =
                    crate::elf_runtime::entry_symbols(source.bytes());
                if defines_start {
                    return false;
                }
                has_main |= defines_main;
            }
        }
        has_main
    };
    // A shared library gets the C runtime objects and C library that
    // `gcc -shared` adds, without a program entry.
    let hosted = !relocatable
        && !driver
        && !nostdlib
        && !force_static
        && options.script.is_none()
        && (options.shared
            || (options.entry_override.is_none()
                && !named(&requests, &["crt1.o", "Scrt1.o", "gcrt1.o"])
                && defines_main_without_start()));
    if options.shared && (force_static || relocatable) {
        return Err("-shared cannot be combined with -static or -r".into());
    }
    // Like a GCC built with --enable-default-pie, hosted links default to PIE.
    options.pie = !options.shared && pie.unwrap_or(hosted);
    // Nothing loads a static executable's relocations but its startup code.
    options.no_interpreter |= options.pie && force_static;
    if hosted {
        let root = sysroot
            .clone()
            .or_else(|| cfg!(target_os = "linux").then(|| PathBuf::from("/")))
            .ok_or(
                "linking a hosted Linux program needs --sysroot with the target's C library; pass -nostdlib for a freestanding link",
            )?;
        let arch = if machine == keel_link::elf::Machine::Aarch64 {
            "aarch64"
        } else {
            "x86_64"
        };
        let startup = (!nostartfiles)
            .then(|| {
                crate::elf_runtime::startup(&root, &directories, arch, options.pie, options.shared)
            })
            .transpose()?;
        let user = std::mem::take(&mut requests);
        if let Some(startup) = &startup {
            requests.extend(
                startup
                    .before
                    .iter()
                    .cloned()
                    .map(|p| Request::Path(p, None)),
            );
        }
        requests.extend(user);
        if !named(&requests, &["libc.so.6"]) {
            resolve(
                Request::Library("c".into(), false),
                &directories,
                sysroot.as_deref(),
                driver,
                &mut requests,
                0,
            )?;
        }
        if let Some(startup) = startup {
            requests.extend(startup.libgcc.map(|p| Request::Path(p, None)));
            requests.extend(startup.after.into_iter().map(|p| Request::Path(p, None)));
        }
    }
    let mut paths = requests
        .iter()
        .map(|r| match r {
            Request::Path(path, _) => Some(path.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    // Concrete glibc input opts into the runtime libraries a C driver supplies.
    // Keep raw freestanding and relocatable links independent of host libraries.
    if !driver
        && !force_static
        && !relocatable
        && paths
            .iter()
            .flatten()
            .any(|p| p.file_name().is_some_and(|n| n == "libc.so.6"))
    {
        let loader = if machine == keel_link::elf::Machine::Aarch64
            && options.interpreter == "/lib64/ld-linux-x86-64.so.2"
        {
            "/lib/ld-linux-aarch64.so.1"
        } else {
            &options.interpreter
        };
        let root = sysroot.as_deref().unwrap_or_else(|| Path::new("/"));
        let loader_path = root.join(loader.trim_start_matches('/'));
        for name in [
            "libgcc_s.so.1",
            Path::new(loader)
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("invalid dynamic loader path")?,
        ] {
            if paths
                .iter()
                .flatten()
                .any(|p| p.file_name().is_some_and(|n| n == name))
            {
                continue;
            }
            let path = if name != "libgcc_s.so.1" && loader_path.is_file() {
                loader_path.clone()
            } else {
                directories
                    .iter()
                    .map(|d| d.join(name))
                    .find(|p| p.is_file())
                    .ok_or_else(|| {
                        format!("runtime library `{name}` not found; pass -L or --sysroot")
                    })?
            };
            requests.push(Request::Path(path.clone(), None));
            paths.push(Some(path));
        }
    }
    if !driver && !force_static && !relocatable {
        // The glibc and libm linker scripts also name these companions. Some
        // runtime-only sysroots omit them, so discover them when available and
        // leave missing symbol diagnostics to normal resolution otherwise.
        for (primary, companion) in [
            ("libc.so.6", "libc_nonshared.a"),
            ("libm.so.6", "libmvec.so.1"),
        ] {
            if !paths
                .iter()
                .flatten()
                .any(|p| p.file_name().is_some_and(|n| n == primary))
                || paths
                    .iter()
                    .flatten()
                    .any(|p| p.file_name().is_some_and(|n| n == companion))
            {
                continue;
            }
            if let Some(path) = directories
                .iter()
                .map(|d| d.join(companion))
                .find(|p| p.is_file())
            {
                // Append archives after user objects so their unresolved
                // references can select the required helper members.
                requests.push(Request::Path(path.clone(), None));
                paths.push(Some(path));
            }
        }
    }
    let mut owned = requests
        .iter_mut()
        .map(|request| match request {
            Request::Path(p, slot) => {
                let source = match slot.take() {
                    Some(source) => source,
                    None => Source::open(&*p).map_err(|e| format!("{}: {e}", p.display()))?,
                };
                Ok(Some((p.to_string_lossy().into_owned(), source)))
            }
            _ => Ok(None),
        })
        .collect::<Result<Vec<_>, String>>()?;
    for (path, input) in paths.iter().zip(&mut owned) {
        let (Some(path), Some((_, source))) = (path, input) else {
            continue;
        };
        if source.bytes().starts_with(b"!<thin>\n") {
            let regular =
                keel_link::archive::materialize_thin(source.bytes(), machine.target(), |name| {
                    let member = path.parent().unwrap_or_else(|| Path::new(".")).join(name);
                    let metadata = std::fs::metadata(&member)
                        .map_err(|e| format!("{}: {e}", member.display()))?;
                    if metadata.len() > 512 * 1024 * 1024 {
                        return Err("thin archive member exceeds 512 MiB limit".into());
                    }
                    std::fs::read(&member).map_err(|e| format!("{}: {e}", member.display()).into())
                })
                .map_err(|e| format!("{}: {e}", path.display()))?;
            *source = Source::Read(regular);
        }
    }
    if relocatable
        && (options.gc_sections
            || options.merge_constants
            || !options.runpath.is_empty()
            || options.script.is_some()
            || map.is_some()
            || options.max_page_size.is_some())
    {
        return Err("partial linking does not support -Map, scripts, maximum-page-size overrides, --gc-sections, --merge-constants or --rpath".into());
    }
    if force_static
        && owned.iter().flatten().any(|(_, source)| {
            let b = source.bytes();
            b.len() >= 18 && &b[..4] == b"\x7fELF" && b[16..18] == [3, 0]
        })
    {
        return Err("--static cannot link shared libraries".into());
    }
    if relocatable && !wraps.is_empty() {
        return Err("partial linking does not support --wrap".into());
    }
    let undefined = options.demanded();
    let requests = undefined
        .iter()
        .map(|name| SelectionRequest::Undefined(name))
        .chain(wraps.iter().map(SelectionRequest::Wrap))
        .chain(
            requests
                .iter()
                .zip(&owned)
                .map(|(request, source)| match request {
                    Request::Control(control) => *control,
                    _ => {
                        let (name, source) = source.as_ref().expect("file request was loaded");
                        SelectionRequest::File {
                            name,
                            bytes: source.bytes(),
                        }
                    }
                }),
        )
        .collect::<Vec<_>>();
    options.map = map.is_some();
    options.defer_build_id = true;
    let entry = if relocatable {
        String::new()
    } else {
        options.effective_entry()?
    };
    let selection = Selection::prepare(&requests, &entry)?;
    let executable = if relocatable {
        keel_link::elf::relocatable::link_selected(&selection, machine)?
    } else {
        keel_link::elf::link_selected(&selection, options)?
    };
    for warning in &executable.warnings {
        eprintln!("keel link: warning: {warning}");
    }
    if fatal_warnings && !executable.warnings.is_empty() {
        return Err("warnings are errors with --fatal-warnings".into());
    }
    // The rules name the inputs, which go away below.
    let rules = dependency_file.is_some().then(|| {
        let inputs = owned.iter().flatten().map(|(name, _)| name.as_str());
        dependency_rules(&output.to_string_lossy(), inputs)
    });
    // Unmapping the inputs of a large link takes as long as writing its
    // output, so another thread does it meanwhile.
    drop(selection);
    let bytes = &executable.bytes;
    let build_id = executable.pending_build_id;
    std::thread::scope(|scope| {
        let mapped: usize = owned.iter().flatten().map(|(_, s)| s.bytes().len()).sum();
        if mapped >= UNMAPPED_ALONE {
            // Without another thread, the inputs go away at once.
            let _ = std::thread::Builder::new().spawn_scoped(scope, move || drop(owned));
        }
        let digest = build_id.filter(|_| bytes.len() >= DIGESTED_ALONE);
        let digest = digest.and_then(|id| {
            let digest = move || id.compute(bytes);
            std::thread::Builder::new().spawn_scoped(scope, digest).ok()
        });
        keel_util::fs::replace(&output, !relocatable, |file| {
            use std::io::{Seek, SeekFrom, Write};
            file.write_all(bytes)?;
            if let Some(id) = build_id {
                let digest = match digest {
                    Some(digest) => digest.join().expect("build ID thread panicked"),
                    None => id.compute(bytes),
                };
                file.seek(SeekFrom::Start(id.offset as u64))?;
                file.write_all(&digest)?;
            }
            Ok(())
        })
    })
    .map_err(|e| format!("{}: {e}", output.display()))?;
    if let (Some(path), Some(text)) = (map, &executable.map) {
        if path == "-" {
            print!("{text}");
        } else {
            std::fs::write(&path, text).map_err(|e| format!("{path}: {e}"))?;
        }
    }
    if let (Some(path), Some(rules)) = (dependency_file, rules) {
        std::fs::write(&path, rules).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}

/// Bytes of output whose build ID another thread computes during the write.
const DIGESTED_ALONE: usize = 1 << 20;

/// Bytes of input that keep a thread busy long enough while unmapping them.
const UNMAPPED_ALONE: usize = 16 << 20;

/// Make rules like those GNU ld and LLD write: the output depends on every
/// input, and each input has an empty rule, so that it may disappear.
fn dependency_rules<'a>(output: &str, inputs: impl Iterator<Item = &'a str>) -> String {
    let escape = |name: &str| {
        name.replace('$', "$$")
            .replace('#', "\\#")
            .replace(' ', "\\ ")
    };
    let mut names: Vec<_> = Vec::new();
    for name in inputs.map(escape) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let mut rules = format!("{}:", escape(output));
    for name in &names {
        rules.push_str(" \\\n  ");
        rules.push_str(name);
    }
    rules.push('\n');
    for name in &names {
        rules.push_str(&format!("\n{name}:\n"));
    }
    rules
}

#[cfg(test)]
mod tbd_tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Sdk(PathBuf);
    impl Sdk {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let root = std::env::temp_dir().join(format!(
                "keel-cli-tbd-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(root.join("usr/lib")).unwrap();
            Self(root)
        }
        fn path(&self, name: &str) -> PathBuf {
            self.0.join("usr/lib").join(format!("lib{name}.tbd"))
        }
        fn write(&self, name: &str, install: &str, symbol: &str) {
            std::fs::write(
                self.path(name),
                format!(
                    "--- !tapi-tbd\ntbd-version: 4\ntargets: [arm64-macos]\ninstall-name: '{install}'\nexports:\n  - targets: [arm64-macos]\n    symbols: [{symbol}]\n"
                ),
            )
            .unwrap();
        }
        fn load(&self, names: &[&str]) -> Result<(Vec<keel_link::Dylib>, Vec<PathBuf>), String> {
            let mut reads = Vec::new();
            let libraries = names
                .iter()
                .map(|name| find_library(&[], &self.0, name))
                .collect::<Result<Vec<_>, _>>()?;
            let dylibs = load_dylibs(&self.0, &libraries, |path, root| {
                reads.push(path.to_owned());
                keel_link::Dylib::from_tbd(path, root).map_err(String::from)
            })?;
            Ok((dylibs, reads))
        }
    }
    impl Drop for Sdk {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_aliases_parse_one_interface_graph_in_request_order() {
        let sdk = Sdk::new();
        sdk.write("System.B", "/usr/lib/libSystem.B.dylib", "_system");
        for (alias, target) in [
            ("System", "System.B"),
            ("m", "System"),
            ("pthread", "System.B"),
        ] {
            std::os::unix::fs::symlink(format!("lib{target}.tbd"), sdk.path(alias)).unwrap();
        }
        sdk.write("other", "/usr/lib/libother.dylib", "_other");
        let (dylibs, reads) = sdk
            .load(&["System", "m", "other", "pthread", "System"])
            .unwrap();
        assert_eq!(reads, [sdk.path("System"), sdk.path("other")]);
        assert_eq!(dylibs.len(), 2);
        assert_eq!(dylibs[0].install_name, "/usr/lib/libSystem.B.dylib");
        assert_eq!(dylibs[1].install_name, "/usr/lib/libother.dylib");
    }

    #[test]
    fn distinct_files_with_same_install_name_are_validated_and_first_exports_win() {
        let sdk = Sdk::new();
        sdk.write("first", "/usr/lib/libsame.dylib", "_first");
        sdk.write("second", "/usr/lib/libsame.dylib", "_second");
        for (names, selected, absent) in [
            (["first", "second", "second"], "_first", "_second"),
            (["second", "first", "first"], "_second", "_first"),
        ] {
            let (dylibs, reads) = sdk.load(&names).unwrap();
            assert_eq!(reads, [sdk.path(names[0]), sdk.path(names[1])]);
            assert_eq!(dylibs.len(), 1);
            assert_eq!(dylibs[0].exports, BTreeSet::from([selected.into()]));
            let object = keel_asm::assemble(&format!(".globl _main\n_main:\nb {absent}\n"))
                .unwrap()
                .to_macho()
                .unwrap();
            let error = keel_link::link(
                &[keel_link::Input {
                    name: "missing.o",
                    bytes: &object,
                }],
                keel_link::Options {
                    dylibs,
                    ..Default::default()
                },
            )
            .err()
            .unwrap();
            assert!(
                error.contains(&format!("undefined symbol `{absent}`")),
                "{error}"
            );
        }
    }

    #[test]
    fn distinct_files_with_same_install_name_still_report_parser_failures() {
        let sdk = Sdk::new();
        sdk.write("first", "/usr/lib/libsame.dylib", "_first");
        for text in [
            "--- !tapi-tbd\ntbd-version: 4\ntargets: [x86_64-macos]\ninstall-name: '/usr/lib/libsame.dylib'\n",
            "--- !tapi-tbd\ntbd-version: 4\ntargets: [arm64-macos]\ninstall-name: '/usr/lib/libsame.dylib'\nexports: [\n",
            "--- !tapi-tbd\ntbd-version: 3\ninstall-name: '/usr/lib/libsame.dylib'\n",
        ] {
            std::fs::write(sdk.path("second"), text).unwrap();
            let expected = keel_link::Dylib::from_tbd(&sdk.path("second"), &sdk.0)
                .unwrap_err()
                .to_string();
            assert_eq!(sdk.load(&["first", "second"]).unwrap_err(), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn aliases_preserve_requested_path_diagnostics_and_missing_file_errors() {
        let sdk = Sdk::new();
        std::fs::write(sdk.path("bad"), "exports: [").unwrap();
        std::os::unix::fs::symlink("libbad.tbd", sdk.path("alias")).unwrap();
        std::os::unix::fs::symlink("libabsent.tbd", sdk.path("dangling")).unwrap();
        for name in ["alias", "missing", "dangling"] {
            let path = sdk.path(name);
            let expected = keel_link::Dylib::from_tbd(&path, &sdk.0)
                .unwrap_err()
                .to_string();
            assert!(expected.starts_with(&format!("{}:", path.display())));
            assert_eq!(sdk.load(&[name]).unwrap_err(), expected);
        }
        for name in ["", "../bad"] {
            assert_eq!(
                sdk.load(&[name]).unwrap_err(),
                "library names must be nonempty basenames"
            );
        }
    }

    #[test]
    fn reexports_keep_sysroot_target_filtering_and_weak_exports_per_invocation() {
        let sdk = Sdk::new();
        let other_sdk = Sdk::new();
        // Both roots deliberately reference the exact same umbrella file. Its
        // external reexports must be resolved separately against each sysroot.
        let umbrella = r#"--- !tapi-tbd
tbd-version: 4
targets: [arm64e-macos]
install-name: '/usr/lib/libumbrella.dylib'
exports:
  - targets: [arm64-macos]
    symbols: [_right]
    weak-symbols: [_weak]
    thread-local-symbols: [_thread]
  - targets: [x86_64-macos, arm64-ios, arm64e.x1-macos]
    symbols: [_wrong]
reexported-libraries:
  - targets: [arm64-macos]
    libraries: ['/usr/lib/libchild.dylib', '/usr/lib/libembedded.dylib']
  - targets: [arm64-ios]
    libraries: ['/usr/lib/libmissing.dylib']
--- !tapi-tbd
tbd-version: 4
targets: [arm64-macos]
install-name: '/usr/lib/libembedded.dylib'
exports:
  - targets: [arm64-macos]
    symbols: [_embedded]
--- !tapi-tbd
tbd-version: 4
targets: [arm64-macos]
install-name: '/usr/lib/libunreachable.dylib'
exports:
  - targets: [arm64-macos]
    symbols: [_unreachable]
"#;
        std::fs::write(sdk.path("umbrella"), umbrella).unwrap();
        std::fs::hard_link(sdk.path("umbrella"), other_sdk.path("umbrella")).unwrap();
        for (root, symbol) in [(&sdk, "_child"), (&other_sdk, "_other_child")] {
            root.write("child", "/usr/lib/libchild.dylib", symbol);
            let (dylibs, reads) = root.load(&["umbrella", "umbrella"]).unwrap();
            assert_eq!(reads, [root.path("umbrella")]);
            assert_eq!(
                dylibs[0].exports,
                BTreeSet::from([
                    "_right".into(),
                    "_weak".into(),
                    "_thread".into(),
                    "_embedded".into(),
                    symbol.into(),
                ])
            );
            assert_eq!(dylibs[0].weak_exports, BTreeSet::from(["_weak".into()]));
        }
        sdk.write("child", "/usr/lib/libchild.dylib", "_updated");
        let (dylibs, _) = sdk.load(&["umbrella"]).unwrap();
        assert!(dylibs[0].exports.contains("_updated"));
        assert!(!dylibs[0].exports.contains("_child"));
    }

    #[test]
    fn missing_and_cyclic_reexport_failures_are_preserved() {
        let sdk = Sdk::new();
        sdk.write("parent", "/usr/lib/libparent.dylib", "_parent");
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(sdk.path("parent"))
            .unwrap();
        writeln!(file, "reexported-libraries:\n  - targets: [arm64-macos]\n    libraries: ['/usr/lib/libchild.dylib']").unwrap();
        for cycle in [false, true] {
            if cycle {
                sdk.write("child", "/usr/lib/libchild.dylib", "_child");
                let mut child = std::fs::OpenOptions::new()
                    .append(true)
                    .open(sdk.path("child"))
                    .unwrap();
                writeln!(child, "reexported-libraries:\n  - targets: [arm64-macos]\n    libraries: ['/usr/lib/libparent.dylib']").unwrap();
            }
            let expected = keel_link::Dylib::from_tbd(&sdk.path("parent"), &sdk.0)
                .unwrap_err()
                .to_string();
            assert_eq!(sdk.load(&["parent", "parent"]).unwrap_err(), expected);
        }
    }

    #[test]
    fn system_selector_handles_nostdlib_nostartfiles_and_pie() {
        for flag in [
            "-nostdlib",
            "-nostartfiles",
            "--pie",
            "-pie",
            "--no-pie",
            "-no-pie",
        ] {
            let args = vec![flag.to_owned(), "--system".to_owned(), "a.o".to_owned()];
            assert_eq!(system_selector(&args), Some(1), "flag={flag}");
        }
    }

    #[test]
    fn macho_link_accepts_sysroot_equals_and_double_dash() {
        let sdk = Sdk::new();
        sdk.write("System", "/usr/lib/libSystem.B.dylib", "_exit");
        let obj = keel_asm::assemble_object(".globl _main\n_main:\nmov w0, #0\nret\n").unwrap();
        let dash_obj = sdk.0.join("-input.o");
        let out = sdk.0.join("out");
        std::fs::write(&dash_obj, &obj).unwrap();
        let args = vec![
            "--target".to_owned(),
            "aarch64-apple-darwin".to_owned(),
            format!("--sysroot={}", sdk.0.display()),
            "-o".to_owned(),
            out.to_string_lossy().into_owned(),
            "--".to_owned(),
            dash_obj.to_string_lossy().into_owned(),
        ];
        run(&args).unwrap();
        assert!(out.is_file());
    }

    #[test]
    fn elf_link_does_not_misclassify_option_value_named_static() {
        let dir = keel_test_support::TempDir::new("elf-link-static-arg");
        let obj = keel_asm::x86::assemble_object(".text\n.globl _start\n_start: ret\n").unwrap();
        let obj_path = dir.join("main.o");
        std::fs::write(&obj_path, &obj).unwrap();
        // Passing `-e -static` with `--pie` must not mistake `-static` (the
        // entry symbol argument) for the `-static` flag (which conflicts with `--pie`).
        let out = dir.join("pie.out");
        let args = vec![
            "--target".to_owned(),
            "x86_64-unknown-linux-gnu".to_owned(),
            "--pie".to_owned(),
            "-nostdlib".to_owned(),
            "-e".to_owned(),
            "-static".to_owned(),
            obj_path.to_string_lossy().into_owned(),
            "-o".to_owned(),
            out.to_string_lossy().into_owned(),
        ];
        let err = run(&args).unwrap_err();
        assert!(err.contains("missing entry symbol `-static`"), "{err}");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(target_os = "macos")]
    fn macos_sdk_matches_xcrun() {
        assert_eq!(super::macos_sdk(), super::xcrun_sdk());
    }
}
