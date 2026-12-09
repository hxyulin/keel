#![cfg(unix)]

use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use keel_test_support::TempDir;

fn fifo(path: &Path) {
    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: path is a live, NUL-terminated name in the test directory.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
}

fn try_writer(path: &Path) -> io::Result<File> {
    File::options()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

struct Compile(Child);

impl Compile {
    fn writer(&mut self, input: &Path) -> File {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match try_writer(input) {
                Ok(writer) => return writer,
                Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                    assert_eq!(self.0.try_wait().unwrap(), None, "driver exited early");
                    assert!(Instant::now() < deadline, "no reader for {input:?}");
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(error) => panic!("open {input:?}: {error}"),
            }
        }
    }
}

impl Drop for Compile {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn batch_workers_borrow_one_token_and_return_it_after_failure() {
    let dir = TempDir::new("jobserver");
    for name in ["tokens fifo", "first.c", "second.c", "third.c"] {
        fifo(&dir.join(name));
    }
    let mut tokens = File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(dir.join("tokens fifo"))
        .unwrap();
    tokens.write_all(b"Z").unwrap();

    let mut compile = Compile(
        Command::new(env!("CARGO_BIN_EXE_keel"))
            .current_dir(dir.path())
            .env("MAKEFLAGS", r"-j2 --jobserver-auth=fifo:tokens\ fifo")
            .env_remove("KEEL_IGNORE_JOBSERVER")
            .args([
                "cc",
                "-c",
                "-j8",
                "--target=x86_64-linux-gnu",
                "-nostdinc",
                "first.c",
                "second.c",
                "third.c",
            ])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut first = compile.writer(&dir.join("first.c"));
    let mut second = compile.writer(&dir.join("second.c"));
    let mut byte = [0];
    assert_eq!(
        tokens.read(&mut byte).unwrap_err().kind(),
        io::ErrorKind::WouldBlock,
        "the second input has borrowed the token"
    );
    assert_eq!(
        try_writer(&dir.join("third.c")).unwrap_err().raw_os_error(),
        Some(libc::ENXIO),
        "the driver cannot start a third input while both slots are busy"
    );

    first.write_all(b"int first(void) { return 1; }\n").unwrap();
    second.write_all(b"#error deliberate failure\n").unwrap();
    drop(first);
    drop(second);
    compile
        .writer(&dir.join("third.c"))
        .write_all(b"int third(void) { return 3; }\n")
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = compile.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "driver failed to exit");
        std::thread::sleep(Duration::from_millis(2));
    };
    assert!(!status.success());
    let mut stderr = String::new();
    compile
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(stderr.contains("deliberate failure"), "{stderr}");
    for name in ["first.o", "third.o"] {
        assert!(fs::metadata(dir.join(name)).unwrap().len() > 0);
    }
    assert!(!dir.join("second.o").exists());
    tokens.read_exact(&mut byte).unwrap();
    assert_eq!(byte, *b"Z");
    assert_eq!(
        tokens.read(&mut byte).unwrap_err().kind(),
        io::ErrorKind::WouldBlock,
        "the driver returned exactly one token"
    );
}
