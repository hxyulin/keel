//! Native libraries for later loads, found as ld64 finds `-l` and
//! `-framework` inputs and opened with `dlopen`.
use std::ffi::CString;
use std::path::{Path, PathBuf};

/// What [`crate::Jit::load_library`] looks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryKind {
    /// `-l<name>`: `lib<name>.tbd`, `.dylib` or `.a`.
    Dylib,
    /// `-framework <name>`: `<name>.framework/<name>`, or its `.tbd`.
    Framework,
}

/// A library that [`crate::Jit::load_library`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Library {
    /// Opened with `dlopen` from this path or install name. Later loads
    /// resolve names against it through `dlsym`.
    Opened(PathBuf),
    /// A static archive, added with [`crate::Jit::add_archive`].
    Archive(PathBuf),
}

/// The first file of `name` in `search_paths`, in ld64's order: every
/// candidate of one directory before the next directory.
pub(crate) fn find(name: &str, kind: LibraryKind, search_paths: &[PathBuf]) -> Option<PathBuf> {
    let candidates: Vec<String> = match kind {
        LibraryKind::Dylib => (if cfg!(target_os = "linux") {
            &["so", "a"][..]
        } else {
            &["tbd", "dylib", "a"][..]
        })
        .iter()
        .map(|extension| format!("lib{name}.{extension}"))
        .collect(),
        LibraryKind::Framework => vec![
            format!("{name}.framework/{name}.tbd"),
            format!("{name}.framework/{name}"),
        ],
    };
    search_paths.iter().find_map(|dir| {
        candidates
            .iter()
            .map(|candidate| dir.join(candidate))
            .find(|path| path.is_file())
    })
}

/// The path dyld knows a system library by when no search path has it.
/// System libraries live in the dyld shared cache, not on disk.
pub(crate) fn system_path(name: &str, kind: LibraryKind) -> PathBuf {
    match kind {
        LibraryKind::Dylib if cfg!(target_os = "linux") => format!("lib{name}.so").into(),
        LibraryKind::Dylib => PathBuf::from(format!("/usr/lib/lib{name}.dylib")),
        LibraryKind::Framework => PathBuf::from(format!(
            "/System/Library/Frameworks/{name}.framework/{name}"
        )),
    }
}

/// The `install-name` of a TAPI text stub, which is the path dyld opens.
pub(crate) fn install_name(tbd: &Path) -> Result<PathBuf, String> {
    keel_link::tbd::install_name(tbd)
        .map(PathBuf::from)
        .map_err(String::from)
}

/// Open `path` with its symbols visible to `dlsym(RTLD_DEFAULT, ..)`. The
/// library stays open for the life of the process.
pub(crate) fn open(path: &Path) -> Result<(), String> {
    let c = CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| format!("{}: path contains a NUL byte", path.display()))?;
    // SAFETY: dlopen with a NUL-terminated path. The library's
    // initializers run, as for any library a program links.
    let handle = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
    if handle.is_null() {
        // SAFETY: dlerror returns a thread-local message or null.
        let message = unsafe { libc::dlerror() };
        let message = if message.is_null() {
            "dlopen failed".into()
        } else {
            // SAFETY: a non-null dlerror result is a C string.
            unsafe { std::ffi::CStr::from_ptr(message) }
                .to_string_lossy()
                .into_owned()
        };
        return Err(format!("{}: {message}", path.display()));
    }
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn install_name_reads_tbd_v4_yaml_and_v5_json() {
        let dir = keel_test_support::TempDir::new("keel-jit-tbd");
        let v4 = dir.join("libv4.tbd");
        std::fs::write(
            &v4,
            "--- !tapi-tbd\ntbd-version: 4\ntargets: [arm64-macos]\ninstall-name: '/usr/lib/libSystem.B.dylib'\n",
        )
        .unwrap();
        assert_eq!(
            install_name(&v4).unwrap(),
            PathBuf::from("/usr/lib/libSystem.B.dylib")
        );

        let v5 = dir.join("libv5.tbd");
        std::fs::write(
            &v5,
            r#"{"tapi_tbd_version":5,"main_library":{"install_names":[{"name":"/usr/lib/libz.1.dylib","targets":["arm64-macos"]}]}}"#,
        )
        .unwrap();
        assert_eq!(
            install_name(&v5).unwrap(),
            PathBuf::from("/usr/lib/libz.1.dylib")
        );
    }
}
