//! GNU make jobserver reservations for compiler workers.

use std::fs::File;
use std::io::{self, Read, Write};

use keel_util::workers::WorkerSlots;

#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};

#[derive(Debug)]
pub(super) struct Jobserver {
    pipe: Option<Pipe>,
}

#[derive(Debug)]
struct Pipe {
    reader: File,
    writer: File,
}

impl Jobserver {
    pub(super) fn from_env() -> Option<Self> {
        #[cfg(unix)]
        {
            if std::env::var_os("KEEL_IGNORE_JOBSERVER").as_deref() == Some("1".as_ref()) {
                return None;
            }
            let flags = std::env::var_os("MAKEFLAGS")?;
            Self::from_flags(flags.as_bytes())
        }
        #[cfg(not(unix))]
        None
    }

    #[cfg(unix)]
    fn from_flags(flags: &[u8]) -> Option<Self> {
        let pipe = match parse(flags)? {
            Auth::Serial => None,
            Auth::Fifo(path) => Some(Pipe::fifo(&path)?),
            Auth::Descriptors(reader, writer) => Pipe::inherited(reader, writer)?,
        };
        Some(Self { pipe })
    }

    pub(super) fn reserve(&self, requested: usize) -> Reservation<'_> {
        let Some(pipe) = &self.pipe else {
            return Reservation::default();
        };
        let mut reservation = Reservation {
            count: 0,
            writer: Some(&pipe.writer),
            tokens: Vec::new(),
        };
        let mut reader = &pipe.reader;
        let mut byte = [0];
        while reservation.count < requested {
            match reader.read(&mut byte) {
                Ok(1) => {
                    reservation.tokens.push(byte[0]);
                    reservation.count += 1;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                _ => {
                    // The jobserver is no longer usable. Return any bytes we
                    // already read before restoring the local budget.
                    return Reservation {
                        count: requested,
                        writer: None,
                        tokens: Vec::new(),
                    };
                }
            }
        }
        reservation
    }

    pub(super) fn borrow(&self, requested: usize) -> WorkerSlots<'_> {
        let reservation = self.reserve(requested);
        if reservation.count == 0 {
            WorkerSlots::empty()
        } else {
            WorkerSlots::new(reservation.count, move || drop(reservation))
        }
    }
}

/// One job belongs to the driver. Each reserved byte covers one extra worker.
#[derive(Debug, Default)]
pub(super) struct Reservation<'a> {
    pub(super) count: usize,
    writer: Option<&'a File>,
    tokens: Vec<u8>,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if let Some(mut writer) = self.writer
            && !self.tokens.is_empty()
        {
            // Each byte we took made room for one return. Retry interrupted
            // writes. A jobserver that has gone away cannot take bytes back.
            let _ = writer.write_all(&self.tokens);
        }
    }
}

#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum Auth {
    Serial,
    Fifo(std::path::PathBuf),
    Descriptors(libc::c_int, libc::c_int),
}

#[cfg(unix)]
fn parse(flags: &[u8]) -> Option<Auth> {
    let mut escaped = false;
    let words = flags.split(|&byte| {
        if std::mem::take(&mut escaped) {
            return false;
        }
        escaped = byte == b'\\';
        byte.is_ascii_whitespace()
    });
    let mut serial = false;
    let mut auth = None;
    for word in words {
        if word == b"--" {
            break;
        }
        if let Some(value) = word.strip_prefix(b"--jobserver-auth=") {
            auth = Some((value, true));
        } else if let Some(value) = word.strip_prefix(b"--jobserver-fds=") {
            auth = Some((value, false));
        } else if word.starts_with(b"-j") || word.starts_with(b"--jobs=") {
            serial = matches!(word, b"-j1" | b"--jobs=1");
        }
    }
    let Some((value, supports_fifo)) = auth else {
        return serial.then_some(Auth::Serial);
    };
    if let Some(path) = value.strip_prefix(b"fifo:").filter(|_| supports_fifo) {
        let mut unescaped = Vec::new();
        let mut bytes = path.iter().copied();
        while let Some(byte) = bytes.next() {
            unescaped.push(if byte == b'\\' { bytes.next()? } else { byte });
        }
        return (!unescaped.is_empty() && !unescaped.contains(&0))
            .then(|| Auth::Fifo(std::ffi::OsString::from_vec(unescaped).into()));
    }
    let (reader, writer) = std::str::from_utf8(value).ok()?.split_once(',')?;
    let descriptor = |fd: &str| {
        fd.bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| fd.parse().ok())
            .flatten()
    };
    Some(Auth::Descriptors(descriptor(reader)?, descriptor(writer)?))
}

#[cfg(unix)]
impl Pipe {
    fn fifo(path: &std::path::Path) -> Option<Self> {
        use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
        if !path.metadata().ok()?.file_type().is_fifo() {
            return None;
        }
        let reader = File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        if !reader.metadata().ok()?.file_type().is_fifo() {
            return None;
        }
        let writer = reader.try_clone().ok()?;
        Some(Self { reader, writer })
    }

    /// A valid blocking pipe may still limit keel to its implicit job.
    fn inherited(reader: libc::c_int, writer: libc::c_int) -> Option<Option<Self>> {
        use std::os::fd::AsRawFd;
        let (mut reader, reader_flags) = pipe_end(reader, libc::O_RDONLY)?;
        let (writer, _) = pipe_end(writer, libc::O_WRONLY)?;
        if reader_flags & libc::O_NONBLOCK == 0 {
            // Linux can reopen the pipe with independent status flags.
            // Darwin's /dev/fd duplicates the existing description, so it
            // cannot turn a blocking read into a safe try-read.
            if cfg!(target_os = "linux") {
                use std::os::unix::fs::OpenOptionsExt;
                let reopened = File::options()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(format!("/proc/self/fd/{}", reader.as_raw_fd()));
                let Ok(reopened) = reopened else {
                    return Some(None);
                };
                reader = reopened;
            } else {
                return Some(None);
            }
        }
        Some(Some(Self { reader, writer }))
    }
}

#[cfg(unix)]
fn pipe_end(fd: libc::c_int, mode: libc::c_int) -> Option<(File, libc::c_int)> {
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::FileTypeExt;
    // SAFETY: fcntl validates the raw descriptor and returns a new owned one.
    let cloned = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if cloned < 0 {
        return None;
    }
    // SAFETY: the successful duplication transferred ownership to this call.
    let file = unsafe { File::from_raw_fd(cloned) };
    // SAFETY: file owns the descriptor throughout this call.
    let flags = unsafe { libc::fcntl(cloned, libc::F_GETFL) };
    (flags >= 0 && flags & libc::O_ACCMODE == mode && file.metadata().ok()?.file_type().is_fifo())
        .then_some((file, flags))
}

#[cfg(all(test, unix))]
mod tests {
    use super::{Auth, Jobserver, parse};
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};

    #[test]
    fn parses_makeflags() {
        for (flags, expected) in [
            ("w -j8 --jobserver-auth=3,4", Some(Auth::Descriptors(3, 4))),
            (" --jobserver-fds=5,6 -j", Some(Auth::Descriptors(5, 6))),
            (
                r"-j8 --jobserver-auth=fifo:/tmp/build\ dir/GMfifo123 -- X=1",
                Some(Auth::Fifo("/tmp/build dir/GMfifo123".into())),
            ),
            (
                "--jobserver-auth=3,4 --jobserver-fds=5,6",
                Some(Auth::Descriptors(5, 6)),
            ),
            ("-j1", Some(Auth::Serial)),
            ("-j8 -j1 -- VAR=--jobserver-auth=5,6", Some(Auth::Serial)),
            ("-j1 -j8", None),
            ("-- --jobserver-auth=3,4", None),
            ("VAR=--jobserver-auth=3,4", None),
            ("-j", None),
            ("", None),
            ("--jobserver-auth=", None),
            ("--jobserver-auth=-1,-1", None),
            ("--jobserver-auth=3,4 --jobserver-auth=-2,-2", None),
            ("--jobserver-auth=3,4,5", None),
            ("--jobserver-auth=x,5", None),
            ("--jobserver-auth=2147483648,5", None),
            ("--jobserver-auth=3", None),
            ("--jobserver-auth=fifo:", None),
            ("--jobserver-auth=fifo:/tmp/pipe\\", None),
            ("--jobserver-fds=fifo:/tmp/pipe", None),
        ] {
            assert_eq!(parse(flags.as_bytes()), expected, "{flags}");
        }
    }

    #[test]
    fn unwinding_returns_the_original_token_bytes() {
        use std::fs::File;
        let mut fds = [-1; 2];
        // SAFETY: fds has space for the two returned descriptors.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: the successful pipe call transferred the two descriptors.
        let (mut reader, mut writer) =
            unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) };
        // SAFETY: the test owns the pipe, including its status flags.
        let result = unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
        assert_eq!(result, 0);
        writer.write_all(b"xY").unwrap();
        let flags = format!("--jobserver-auth={},{}", fds[0], fds[1]);
        let client = Jobserver::from_flags(flags.as_bytes()).expect("test pipe is usable");
        let result = std::panic::catch_unwind(|| {
            let reservation = client.reserve(8);
            assert_eq!(reservation.count, 2);
            assert_eq!(client.reserve(1).count, 0);
            std::panic::resume_unwind(Box::new("worker panic"));
        });
        assert_eq!(
            result.unwrap_err().downcast_ref::<&str>(),
            Some(&"worker panic")
        );
        let mut bytes = [0; 2];
        reader.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"xY");
    }

    #[test]
    fn invalid_descriptors_and_paths_disable_the_jobserver() {
        assert!(Jobserver::from_flags(b"--jobserver-auth=2147483646,2147483647").is_none());
        assert!(Jobserver::from_flags(b"--jobserver-auth=fifo:/dev/null").is_none());
    }
}
