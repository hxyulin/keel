//! Output files that are replaced whole or not at all.

use std::fs::{File, OpenOptions};
use std::io::{self, Seek};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Write a regular file and rename it over `path`. If the destination cannot
/// be replaced atomically, return the error without writing to it in place.
pub fn replace_regular(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular output file",
            ));
        }
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "output path has no file name")
    })?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let (temporary, mut file) = Temporary::create(parent, name, false)?;
    write(&mut file)?;
    drop(file);
    std::fs::rename(&temporary.0, path)
}

/// Write a new file with `write` and rename it over `path`.
///
/// The temporary file sits in the destination's directory, so the rename
/// stays on one filesystem, and `create_new` keeps concurrent processes from
/// sharing it. The file is opened for reading and writing, so `write` can
/// read back what it wrote. The process umask gives its mode; `executable`
/// asks for execute permission. After `write` returns, the file
/// is renamed over `path`, so readers see either the old or the new file.
/// It is not flushed to disk: like other compilers and linkers, a crash can
/// lose the new output, and on macOS a full flush doubled link wall time. Any
/// failure removes the temporary file and leaves an existing `path`
/// unchanged.
///
/// The file is closed before the rename, so a running executable at `path`
/// keeps its old inode.
///
/// A device, FIFO or standard stream at `path` is never replaced. The finished
/// output is copied into it, and also into an existing file whose directory
/// does not accept new files, unless `executable` is set.
pub fn replace(
    path: &Path,
    executable: bool,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "output path has no file name")
    })?;
    let stream = open_stream(path).transpose()?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut in_place = stream.is_some();
    let created = if in_place {
        Temporary::create(&std::env::temp_dir(), name, false)
    } else {
        match Temporary::create(parent, name, executable) {
            // Overwriting an executable in place would change running processes.
            Err(e)
                if !executable
                    && matches!(
                        e.kind(),
                        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
                    )
                    && path.is_file() =>
            {
                in_place = true;
                Temporary::create(&std::env::temp_dir(), name, false)
            }
            created => created,
        }
    };
    let (temporary, mut file) = created?;
    write(&mut file)?;
    if in_place {
        file.rewind()?;
        let mut output = match stream {
            Some(stream) => stream,
            None => OpenOptions::new().write(true).truncate(true).open(path)?,
        };
        return io::copy(&mut file, &mut output).map(drop);
    }
    drop(file);
    std::fs::rename(&temporary.0, path)
}

/// Open `path` for writing in place if it is a device or FIFO, or names an open
/// file descriptor such as `/dev/stdout`. Those are never replaced by a file.
pub fn open_stream(path: &Path) -> Option<io::Result<File>> {
    // A standard stream redirected to a file looks regular. Appending keeps
    // what others wrote to it.
    let stream = path.starts_with("/proc")
        || path
            .parent()
            .is_some_and(|p| p == Path::new("/dev") || p == Path::new("/dev/fd"))
        || std::fs::metadata(path).is_ok_and(|m| !m.is_file() && !m.is_dir());
    stream.then(|| OpenOptions::new().append(true).open(path))
}

/// A file that is removed on drop, also when `write` panics. After the rename
/// no file has this name.
struct Temporary(PathBuf);
impl Temporary {
    fn create(parent: &Path, name: &std::ffi::OsStr, executable: bool) -> io::Result<(Self, File)> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        if executable {
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o777);
        }
        #[cfg(not(unix))]
        let _ = executable;
        loop {
            let mut temporary = std::ffi::OsString::from(".");
            temporary.push(name);
            temporary.push(format!(
                ".{}.{}.tmp",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let temporary = parent.join(temporary);
            match options.open(&temporary) {
                Ok(file) => return Ok((Self(temporary), file)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }
}
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, Write};

    struct Dir(std::path::PathBuf);
    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("keel-util-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn entries(&self) -> Vec<String> {
            let mut names: Vec<_> = std::fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn replaces_existing_file_and_can_read_back() {
        let dir = Dir::new("replace");
        let path = dir.0.join("out.o");
        std::fs::write(&path, b"old").unwrap();
        replace(&path, false, |file| {
            file.write_all(b"new contents")?;
            file.rewind()?;
            let mut back = String::new();
            file.read_to_string(&mut back)?;
            assert_eq!(back, "new contents");
            Ok(())
        })
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new contents");
        assert_eq!(dir.entries(), ["out.o"]);
    }

    #[test]
    fn failure_keeps_old_file_and_removes_temporary() {
        let dir = Dir::new("failure");
        let path = dir.0.join("out.o");
        std::fs::write(&path, b"old").unwrap();
        let error = replace(&path, false, |file| {
            file.write_all(b"partial")?;
            Err(io::Error::other("write failed"))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "write failed");
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert_eq!(dir.entries(), ["out.o"]);
    }

    #[test]
    fn a_panic_removes_the_temporary() {
        let dir = Dir::new("panic");
        let path = dir.0.join("out.s");
        let result = std::panic::catch_unwind(|| replace(&path, false, |_| panic!("stop")));
        assert!(result.is_err());
        assert_eq!(dir.entries(), [""; 0]);
    }

    #[cfg(unix)]
    #[test]
    fn executables_follow_the_umask() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Dir::new("mode");
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        // A directory shows the umask without changing it for other tests.
        let expected = mode(&dir.0);
        let path = dir.0.join("a.out");
        replace(&path, true, |file| file.write_all(b"x")).unwrap();
        assert_eq!(mode(&path), expected);
        replace(&path, false, |file| file.write_all(b"x")).unwrap();
        assert_eq!(mode(&path), expected & 0o666);
    }

    #[cfg(unix)]
    #[test]
    fn devices_and_files_in_closed_directories_are_written_in_place() {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        replace(Path::new("/dev/null"), true, |file| file.write_all(b"x")).unwrap();
        let null = std::fs::metadata("/dev/null").unwrap();
        assert!(null.file_type().is_char_device());

        let dir = Dir::new("closed");
        let path = dir.0.join("out.s");
        std::fs::write(&path, b"old contents").unwrap();
        let permissions = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&dir.0, permissions(0o555)).unwrap();
        let written = replace(&path, false, |file| file.write_all(b"new"));
        std::fs::set_permissions(&dir.0, permissions(0o755)).unwrap();
        written.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(dir.entries(), ["out.s"]);
    }
}
