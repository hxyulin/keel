//! A `dladdr` for JIT code. dyld knows nothing of JIT images, so a
//! backtrace or symbolizer in JIT code that calls `dladdr` would find no
//! image. The loader resolves JIT references to `dladdr` to
//! [`keel_jit_dladdr`], which answers for addresses inside JIT images and
//! passes every other address to the real `dladdr`.
use std::ffi::{CString, c_int, c_void};
use std::sync::RwLock;

struct Image {
    start: usize,
    end: usize,
    name: CString,
    /// Symbol addresses and names without the leading `_`, sorted by
    /// address.
    symbols: Vec<(usize, CString)>,
}

/// Registered images, sorted by start address. Images are never removed,
/// so the names stay valid for the life of the process.
static IMAGES: RwLock<Vec<Image>> = RwLock::new(Vec::new());

/// Record the image at `start..end`, named `name`, with its symbols as the
/// image's symbol table spells them.
pub(crate) fn register<'a>(
    start: usize,
    end: usize,
    name: &str,
    symbols: impl Iterator<Item = (&'a str, usize)>,
) {
    let mut symbols: Vec<(usize, CString)> = symbols
        .filter_map(|(name, address)| {
            let name = name.strip_prefix('_')?;
            Some((address, CString::new(name).ok()?))
        })
        .collect();
    symbols.sort_by_key(|(address, _)| *address);
    let name = CString::new(name.replace('\0', "")).unwrap_or_default();
    let mut images = IMAGES.write().expect("JIT dladdr lock");
    let at = images.partition_point(|image| image.start < start);
    images.insert(
        at,
        Image {
            start,
            end,
            name,
            symbols,
        },
    );
}

/// The address JIT code calls for `dladdr`.
pub(crate) fn address() -> u64 {
    let f: unsafe extern "C" fn(*const c_void, *mut libc::Dl_info) -> c_int = keel_jit_dladdr;
    f as usize as u64
}

/// `dladdr` with JIT images: for an address inside one, the image's name
/// and base, and the nearest symbol at or before the address (null if
/// none precedes it).
///
/// # Safety
/// `info` must be valid for writes, as for `dladdr`.
unsafe extern "C" fn keel_jit_dladdr(address: *const c_void, info: *mut libc::Dl_info) -> c_int {
    let at = address as usize;
    {
        let images = IMAGES.read().expect("JIT dladdr lock");
        let index = images.partition_point(|image| image.start <= at);
        if let Some(image) = index.checked_sub(1).map(|i| &images[i])
            && at < image.end
        {
            let symbol = image
                .symbols
                .partition_point(|(address, _)| *address <= at)
                .checked_sub(1)
                .map(|i| &image.symbols[i]);
            // SAFETY: the caller passes writable storage; the strings live
            // as long as the process because images are never removed.
            unsafe {
                info.write(libc::Dl_info {
                    dli_fname: image.name.as_ptr(),
                    dli_fbase: image.start as *mut c_void,
                    dli_sname: symbol.map_or(std::ptr::null(), |(_, name)| name.as_ptr()),
                    dli_saddr: symbol
                        .map_or(std::ptr::null_mut(), |(address, _)| *address as *mut c_void),
                });
            }
            return 1;
        }
    }
    // SAFETY: the caller's arguments, passed through unchanged.
    unsafe { libc::dladdr(address, info) }
}
