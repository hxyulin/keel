//! Native executable linkers for arm64 Mach-O ([`link`]), x86-64 and AArch64 Linux ELF
//! ([`elf::link`]), and bare-metal Thumb ELF32 ([`thumb::link`]).
//! See docs/linking/macho.md and docs/linking/elf.md.
//! `link` returns an unsigned executable image. `write_signed` and `link_signed`
//! produce linker ad-hoc signatures in process on any host and install atomically.
mod aarch64_fields;
pub mod archive;
pub mod elf;
pub mod elf_selection;
mod fx;
mod macho;
mod parallel;
pub mod tbd;
pub mod thumb;

pub use macho::{
    DebugObject, Executable, JitOutput, JitSegment, JitSymbols, Library, LinkArtifacts, LiveImport,
    MachOInput, ObjectInput, Options, PreparedObject, link, link_caches, link_jit, link_objects,
    link_signed, link_signed_prepared, link_to, live_imports, write_signed,
};
pub use tbd::{Dylib, SymbolSet};

/// Coarse category of a link failure, for callers that branch on failure mode
/// without parsing diagnostic messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    InvalidOption,
    InvalidInput,
    DuplicateSymbol,
    UndefinedSymbol,
    RelocationOverflow,
    Unsupported,
    Io,
    Other,
}

/// A link failure. The message names the input, section or symbol involved.
#[derive(Clone, Debug)]
pub struct Error {
    kind: ErrorKind,
    message: String,
    /// How many leading bytes of `message` are context that
    /// [`Self::with_context`] added.
    context: usize,
}

impl PartialEq for Error {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind && self.message == other.message
    }
}
impl Eq for Error {}

impl Error {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            context: 0,
        }
    }

    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    /// Prepend diagnostic context (such as an input name) while preserving [`Self::kind`].
    pub(crate) fn with_context(self, prefix: impl std::fmt::Display) -> Self {
        let message = format!("{prefix}: {}", self.message);
        Self {
            kind: self.kind,
            context: self.context + message.len() - self.message.len(),
            message,
        }
    }

    /// Replace `from` with `to` where the message starts with it after its
    /// context. Context names inputs, whose paths may hold the same text.
    pub(crate) fn with_prefix_renamed(mut self, from: &str, to: &str) -> Self {
        if self.message[self.context..].starts_with(from) {
            self.message
                .replace_range(self.context..self.context + from.len(), to);
        }
        self
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for Error {}
impl From<String> for Error {
    fn from(message: String) -> Self {
        Self::new(ErrorKind::Other, message)
    }
}
impl From<&str> for Error {
    fn from(message: &str) -> Self {
        Self::new(ErrorKind::Other, message)
    }
}
impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::new(ErrorKind::Io, error.to_string())
    }
}
impl From<Error> for String {
    fn from(error: Error) -> Self {
        error.message
    }
}
impl std::ops::Deref for Error {
    type Target = str;
    fn deref(&self) -> &str {
        &self.message
    }
}
impl PartialEq<str> for Error {
    fn eq(&self, other: &str) -> bool {
        self.message == *other
    }
}
impl PartialEq<String> for Error {
    fn eq(&self, other: &String) -> bool {
        self.message == *other
    }
}
impl PartialEq<&str> for Error {
    fn eq(&self, other: &&str) -> bool {
        self.message == *other
    }
}

pub type Result<T> = std::result::Result<T, Error>;
pub(crate) fn fail<T>(s: impl Into<String>) -> Result<T> {
    Err(Error::from(s.into()))
}
pub(crate) fn fail_kind<T>(kind: ErrorKind, s: impl Into<String>) -> Result<T> {
    Err(Error::new(kind, s))
}
pub(crate) const PAGE: usize = 0x4000;

/// Named input bytes. Accepted formats depend on the selected linker API.
#[derive(Clone, Copy, Debug)]
pub struct Input<'a> {
    pub name: &'a str,
    pub bytes: &'a [u8],
}

#[cfg(test)]
mod error_tests {
    use super::*;

    #[test]
    fn error_kind_and_string_compat_work_together() {
        let from_str = Error::from("plain failure");
        assert_eq!(from_str.kind(), ErrorKind::Other);
        assert_eq!(from_str, "plain failure");
        assert_eq!(&*from_str, "plain failure");
        assert_eq!(from_str.to_string(), "plain failure");
        assert_eq!(String::from(from_str), "plain failure");

        let from_string = Error::from(String::from("owned"));
        assert_eq!(from_string.kind(), ErrorKind::Other);
        assert_eq!(from_string, "owned");

        let typed = Error::new(ErrorKind::UndefinedSymbol, "undefined symbol `_foo`");
        assert_eq!(typed.kind(), ErrorKind::UndefinedSymbol);
        assert_eq!(typed, "undefined symbol `_foo`");
        let wrapped = typed.with_context("a.o");
        assert_eq!(wrapped.kind(), ErrorKind::UndefinedSymbol);
        assert_eq!(wrapped, "a.o: undefined symbol `_foo`");

        let io_err = Error::from(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "missing file",
        ));
        assert_eq!(io_err.kind(), ErrorKind::Io);
        assert!(io_err.contains("missing file"));
    }

    #[test]
    fn macho_and_elf_links_surface_typed_error_kinds() {
        let missing_inputs = elf::link(&[], elf::Options::default()).unwrap_err();
        assert_eq!(missing_inputs.kind(), ErrorKind::InvalidInput);

        let obj = keel_asm::x86::assemble_object(".text\n.globl _start\n_start:\nret\n").unwrap();
        let bad_page = elf::link(
            &[Input {
                name: "start.o",
                bytes: &obj,
            }],
            elf::Options {
                max_page_size: Some(123),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(bad_page.kind(), ErrorKind::InvalidOption);

        let dup = elf::link(
            &[
                Input {
                    name: "a.o",
                    bytes: &obj,
                },
                Input {
                    name: "b.o",
                    bytes: &obj,
                },
            ],
            elf::Options::default(),
        )
        .unwrap_err();
        assert_eq!(dup.kind(), ErrorKind::DuplicateSymbol);

        let undef_obj =
            keel_asm::x86::assemble_object(".text\n.globl _start\n_start:\ncall missing_fn\nret\n")
                .unwrap();
        let undef = elf::link(
            &[Input {
                name: "u.o",
                bytes: &undef_obj,
            }],
            elf::Options::default(),
        )
        .unwrap_err();
        assert_eq!(undef.kind(), ErrorKind::UndefinedSymbol);

        let overflow_use = keel_asm::x86::assemble_object(
            ".text\n.globl _start\n_start:\nret\n.data\n.long far\n",
        )
        .unwrap();
        let overflow_def =
            keel_asm::x86::assemble_object(".globl far\n.set far, 0x123456789\n").unwrap();
        let overflow = elf::link(
            &[
                Input {
                    name: "ov.o",
                    bytes: &overflow_use,
                },
                Input {
                    name: "far.o",
                    bytes: &overflow_def,
                },
            ],
            elf::Options::default(),
        )
        .unwrap_err();
        assert_eq!(overflow.kind(), ErrorKind::RelocationOverflow);

        let bad_tbd = tbd::install_name(std::path::Path::new(
            "/nonexistent-keel-link-error-kind-test/missing.tbd",
        ))
        .unwrap_err();
        assert_eq!(bad_tbd.kind(), ErrorKind::Io);
    }
}
