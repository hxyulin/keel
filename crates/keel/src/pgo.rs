//! CLI handling for native profile-guided layout.
use keel_ir::{Module, Target};
use keel_pgo::Profile;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering as AtomicOrdering},
};

#[derive(Clone, Default)]
pub(crate) enum Mode {
    #[default]
    Off,
    Generate(PathBuf),
    Use {
        profile: Arc<Profile>,
        warned: Arc<AtomicBool>,
    },
}

impl Mode {
    pub(crate) fn set(&mut self, flag: &str, value: Option<&str>) -> Result<(), String> {
        if !matches!(self, Self::Off) {
            return Err("specify only one profile option".into());
        }
        if value == Some("") {
            return Err(format!("{flag} needs a nonempty path"));
        }
        *self = if flag == "-fprofile-generate" {
            Self::Generate(PathBuf::from(value.unwrap_or(".")))
        } else {
            let path = value.ok_or("-fprofile-use requires -fprofile-use=file")?;
            let profile = read(Path::new(path))?;
            Self::Use {
                profile: Arc::new(profile),
                warned: Arc::default(),
            }
        };
        Ok(())
    }

    pub(crate) fn validate(&self, opts: &crate::Options) -> Result<(), String> {
        if matches!(self, Self::Off) {
            return Ok(());
        }
        if opts.freestanding || opts.emit_wasm || opts.preprocess_only || opts.emit_ir || opts.lto {
            return Err("PGO requires hosted native code generation without -flto".into());
        }
        let target = opts.target()?;
        keel_pgo::target_supported(target)?;
        if let Self::Use { profile, .. } = self {
            profile.validate_target(target)?;
        }
        Ok(())
    }
}

fn read(path: &Path) -> Result<Profile, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Profile::decode(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

pub(crate) fn command(args: &[String]) -> Result<(), String> {
    let [subcommand, output_flag, output, inputs @ ..] = args else {
        return Err("usage: keel profile merge -o <profile> <input>...".into());
    };
    if subcommand != "merge" || output_flag != "-o" || inputs.is_empty() {
        return Err("usage: keel profile merge -o <profile> <input>...".into());
    }
    let mut merged = read(Path::new(&inputs[0]))?;
    for input in &inputs[1..] {
        merged
            .merge(read(Path::new(input))?)
            .map_err(|e| format!("{input}: {e}"))?;
    }
    std::fs::write(output, merged.encode()?).map_err(|e| format!("{output}: {e}"))
}

pub(crate) fn configure(
    module: &mut Module,
    mode: &Mode,
    target: Target,
    input: Option<&str>,
) -> Result<(), String> {
    if matches!(mode, Mode::Off) {
        return Ok(());
    }
    let unit = input.and_then(|path| std::fs::canonicalize(path).ok());
    let unit = unit
        .as_deref()
        .and_then(Path::to_str)
        .or(input)
        .unwrap_or("<stdin>");
    match mode {
        Mode::Off => Ok(()),
        Mode::Generate(directory) => {
            std::fs::create_dir_all(directory).map_err(|e| {
                format!(
                    "{}: cannot create profile directory: {e}",
                    directory.display()
                )
            })?;
            keel_pgo::generate(module, target, unit, directory)
        }
        Mode::Use { profile, warned } => {
            if let Some(name) = profile.apply(module, target, unit)?
                && !warned.swap(true, AtomicOrdering::Relaxed)
            {
                crate::batch_objects::diagnostic(format_args!(
                    "keel: warning: ignoring stale PGO records, starting with {name}"
                ));
            }
            Ok(())
        }
    }
}
