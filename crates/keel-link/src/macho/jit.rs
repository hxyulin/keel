//! Mach-O images for an in-process loader such as keel-jit.
//!
//! A JIT image is an `MH_DYLIB` laid out at the address where the loader
//! will place it, so it needs no rebasing. It names no dylibs: every name the
//! inputs leave undefined is resolved through [`JitSymbols`] to an absolute
//! address, which the linker writes into GOT entries, pointers and direct
//! references. The image therefore carries no dyld binds or rebases.
use super::read::Object;
use crate::{ErrorKind, Input, ObjectInput, Options, Result, fail_kind};

/// Symbol resolution for one JIT image, consulted in this order for a name
/// the image's own inputs do not define: [`JitSymbols::prior`], archive
/// members, section boundaries, then [`JitSymbols::system`].
pub trait JitSymbols {
    /// The address of a definition outside the image that takes precedence
    /// over archive members, such as one in an earlier JIT image. Archive
    /// extraction treats such names as defined.
    fn prior(&mut self, name: &str) -> Option<u64>;
    /// The address of a system library definition, the last resort.
    fn system(&mut self, name: &str) -> Option<u64>;
    /// Whether the linker needs to ask about redirecting definitions.
    fn redirects_definitions(&self) -> bool {
        true
    }
    /// Whether to write a standalone program with `_main` as the first
    /// external symbol and no dyld export trie.
    fn standalone(&self) -> bool {
        false
    }
    /// An address that stands for the global function `name` this image
    /// defines. References from the image use it instead of the body;
    /// unwind records still name the body. `None` keeps references direct.
    fn redirect(&mut self, name: &str) -> Option<u64> {
        let _ = name;
        None
    }
    /// An 8-byte word outside the image that holds the address of `name`,
    /// asked for imports and redirected definitions. GOT loads and stubs
    /// use it instead of an image GOT entry, and such loads are never
    /// relaxed to `adrp`/`add`. `None` gives the image its own entry.
    fn slot(&mut self, name: &str) -> Option<u64> {
        let _ = name;
        None
    }
}

/// Resolved addresses of a JIT link, by import and redirected definition.
#[derive(Debug, Default)]
pub(crate) struct State {
    pub base: u64,
    pub standalone: bool,
    pub weak_definitions: bool,
    /// The absolute address of each entry of `Linker::imports`.
    pub imports: Vec<u64>,
    /// Redirected global function definitions, by (object, symbol).
    pub redirects: std::collections::BTreeMap<(usize, usize), u64>,
    /// Outside GOT words, by GOT key.
    pub slots: std::collections::BTreeMap<String, u64>,
}

/// One segment of a JIT image: its bytes in file layout and where it
/// belongs in memory. VM bytes past the file bytes are zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JitSegment {
    pub name: &'static str,
    pub file_offset: usize,
    pub file_size: usize,
    pub address: u64,
    pub vm_size: usize,
}

/// Where [`link_jit`] writes an image.
pub trait JitOutput {
    /// Called once, before any write, with the image's segments and its
    /// size in file layout.
    ///
    /// # Errors
    /// An error ends the link with that message.
    fn layout(&mut self, segments: &[JitSegment], size: usize) -> Result<()>;
    /// Write `data` at `offset` in file layout. A write may cross from one
    /// segment's file range into the next.
    ///
    /// # Errors
    /// An error ends the link with that message.
    fn write(&mut self, offset: usize, data: &[u8]) -> Result<()>;

    /// Optionally place a complete image from sorted, disjoint file ranges.
    /// Gaps up to `size` hold zeroes. Return `Ok(false)` to use individual writes.
    fn write_image(&mut self, _spans: &[(usize, &[u8])], _size: usize) -> Result<bool> {
        Ok(false)
    }
}

/// The image bytes in file layout.
impl JitOutput for Vec<u8> {
    fn layout(&mut self, _: &[JitSegment], size: usize) -> Result<()> {
        self.reserve(size);
        Ok(())
    }
    fn write(&mut self, offset: usize, data: &[u8]) -> Result<()> {
        let end = offset
            .checked_add(data.len())
            .ok_or("JIT image too large")?;
        if self.len() < end {
            self.resize(end, 0);
        }
        self[offset..end].copy_from_slice(data);
        Ok(())
    }
}

/// A seekable writer over a [`JitOutput`].
struct Sink<'a> {
    output: &'a mut dyn JitOutput,
    position: usize,
}

impl std::io::Write for Sink<'_> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.output
            .write(self.position, data)
            .map_err(|e| std::io::Error::other(e.message().to_owned()))?;
        self.position += data.len();
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl std::io::Seek for Sink<'_> {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        match to {
            std::io::SeekFrom::Start(at) => {
                self.position = usize::try_from(at).map_err(std::io::Error::other)?;
            }
            // The writer seeks only to absolute positions.
            _ => {
                return Err(std::io::Error::other(
                    "JIT output seeks only from the start",
                ));
            }
        }
        Ok(self.position as u64)
    }
}

/// Link owned units and Mach-O object or archive bytes into an image laid
/// out at `base`, a multiple of 16 KiB, and write it to `output`. Archive
/// members are extracted only for names that neither the inputs nor
/// `symbols.prior` define. Each segment's file range belongs at its
/// address, and the rest of its VM size is zero.
///
/// # Errors
/// Returns a link error for invalid inputs, names nothing resolves, or an
/// error from `output`.
pub fn link_jit(
    objects: Vec<ObjectInput>,
    inputs: &[Input<'_>],
    base: u64,
    symbols: &mut dyn JitSymbols,
    output: &mut dyn JitOutput,
) -> Result<()> {
    if !base.is_multiple_of(crate::PAGE as u64) {
        return fail_kind(
            ErrorKind::InvalidOption,
            "JIT image base must be 16 KiB aligned",
        );
    }
    let objects = objects
        .into_iter()
        .map(|input| Object::from_owned(input.name, input.object))
        .collect::<Result<Vec<_>>>()?;
    let options = Options {
        library: Some(crate::Library {
            install_name: "keel-jit".into(),
            current_version: 0x10000,
            compatibility_version: 0x10000,
        }),
        ..Options::default()
    };
    let linker = super::prepare_inputs(
        inputs.iter().copied().map(super::MachOInput::Bytes),
        objects,
        options,
        Some((base, symbols)),
    )?;
    let mut sink = Sink {
        output,
        position: 0,
    };
    linker.emit_to_with(
        &mut sink,
        |sink, segments, size| sink.output.layout(segments, size),
        |sink, spans, size| sink.output.write_image(spans, size),
    )?;
    Ok(())
}
