//! Mach-O images for an in-process loader such as keel-jit.
//!
//! A JIT image is an `MH_DYLIB` laid out at the address where the loader
//! will place it, so it needs no rebasing. It names no dylibs: every name the
//! inputs leave undefined is resolved through [`JitSymbols`] to an absolute
//! address, which the linker writes into GOT entries, pointers and direct
//! references. The image therefore carries no dyld binds or rebases.
use crate::{Input, ObjectInput, Options, Result, fail, read::Object};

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
    /// The absolute address of each entry of `Linker::imports`.
    pub imports: Vec<u64>,
    /// Redirected global function definitions, by (object, symbol).
    pub redirects: std::collections::BTreeMap<(usize, usize), u64>,
    /// Outside GOT words, by GOT key.
    pub slots: std::collections::BTreeMap<String, u64>,
}

/// Link owned units and Mach-O object or archive bytes into an image laid
/// out at `base`, a multiple of 16 KiB. Archive members are extracted only
/// for names that neither the inputs nor `symbols.prior` define. Returns the
/// image bytes in file layout: each segment's file range belongs at its
/// `vmaddr`, and the rest of its VM size is zero.
///
/// # Errors
/// Returns a link error for invalid inputs or names nothing resolves.
pub fn link_jit(
    objects: Vec<ObjectInput>,
    inputs: &[Input<'_>],
    base: u64,
    symbols: &mut dyn JitSymbols,
) -> Result<Vec<u8>> {
    if !base.is_multiple_of(crate::PAGE as u64) {
        return fail("JIT image base must be 16 KiB aligned");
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
    let linker = crate::prepare_inputs(inputs, objects, options, Some((base, symbols)))?;
    let mut image = std::io::Cursor::new(Vec::new());
    linker.emit_to(&mut image, |image, size| image.get_mut().reserve(size))?;
    Ok(image.into_inner())
}
