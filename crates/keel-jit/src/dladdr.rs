//! A `dladdr` for JIT code. dyld knows nothing of JIT images, so a
//! backtrace or symbolizer in JIT code that calls `dladdr` would find no
//! image. The loader resolves JIT references to `dladdr` to
//! [`keel_jit_dladdr`], which answers for addresses inside JIT images and
//! passes every other address to the real `dladdr`.
//!
//! Registration records where an image's symbol table lies in its mapped
//! `__LINKEDIT`. The first lookup in an image sorts its symbols by address;
//! names stay in the string table, which is never unmapped.
use crate::image::{Segment, Symtab, in_section};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::sync::{OnceLock, RwLock};

struct Image {
    start: usize,
    end: usize,
    name: CString,
    /// Addresses of the `nlist_64` entries and of the string table.
    symbols: usize,
    count: usize,
    strings: usize,
    strings_size: usize,
    /// Symbol addresses and string offsets of their names after the
    /// leading `_`, sorted by address; built on the first lookup.
    index: OnceLock<Vec<(usize, u32)>>,
}

/// Registered images, sorted by start address. Images are never removed.
static IMAGES: RwLock<Vec<Image>> = RwLock::new(Vec::new());

/// Record the image at `start..end`, named `name`, whose symbol table
/// `symtab` (in file offsets) lies in the mapped segment `linkedit`.
pub(crate) fn register(
    start: usize,
    end: usize,
    name: &str,
    linkedit: &Segment,
    symtab: Symtab,
) -> Result<(), String> {
    let address = |offset: usize, size: usize| {
        let within = offset.checked_sub(linkedit.file_offset)?;
        (within.checked_add(size)? <= linkedit.file_size).then_some(linkedit.address + within)
    };
    let symbols = address(
        symtab.symbols,
        symtab.count.checked_mul(16).ok_or("bad symtab")?,
    )
    .ok_or("JIT symbol table outside __LINKEDIT")?;
    let strings = address(symtab.strings, symtab.strings_size)
        .ok_or("JIT string table outside __LINKEDIT")?;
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
            count: symtab.count,
            strings,
            strings_size: symtab.strings_size,
            index: OnceLock::new(),
        },
    );
    Ok(())
}

impl Image {
    fn strings(&self) -> &[u8] {
        // SAFETY: registration checked that the string table lies in the
        // image's mapped __LINKEDIT, which stays mapped and unchanged.
        unsafe { std::slice::from_raw_parts(self.strings as *const u8, self.strings_size) }
    }

    fn index(&self) -> &[(usize, u32)] {
        self.index.get_or_init(|| {
            // SAFETY: registration checked that the entries lie in the
            // image's mapped __LINKEDIT, which stays mapped and unchanged.
            let entries =
                unsafe { std::slice::from_raw_parts(self.symbols as *const u8, self.count * 16) };
            let strings = self.strings();
            let mut index: Vec<(usize, u32)> = entries
                .as_chunks::<16>()
                .0
                .iter()
                .filter(|n| in_section(n[4]))
                .filter_map(|n| {
                    let strx = u32::from_le_bytes(n[..4].try_into().unwrap());
                    let name = CStr::from_bytes_until_nul(strings.get(strx as usize..)?).ok()?;
                    let name = name.to_str().ok()?;
                    if crate::is_linker_name(name) {
                        return None;
                    }
                    name.strip_prefix('_')?;
                    let address = u64::from_le_bytes(n[8..].try_into().unwrap()) as usize;
                    Some((address, strx + 1))
                })
                .collect();
            index.sort_unstable_by_key(|&(address, _)| address);
            index
        })
    }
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
            let symbols = image.index();
            let symbol = symbols
                .partition_point(|&(address, _)| address <= at)
                .checked_sub(1)
                .map(|i| symbols[i]);
            // A NUL-terminated name in the string table, checked when the
            // index was built.
            let name = symbol.map_or(std::ptr::null(), |(_, strx)| {
                (image.strings + strx as usize) as *const c_char
            });
            // SAFETY: the caller passes writable storage; the strings live
            // as long as the process because images are never removed.
            unsafe {
                info.write(libc::Dl_info {
                    dli_fname: image.name.as_ptr(),
                    dli_fbase: image.start as *mut c_void,
                    dli_sname: name,
                    dli_saddr: symbol
                        .map_or(std::ptr::null_mut(), |(address, _)| address as *mut c_void),
                });
            }
            return 1;
        }
    }
    // SAFETY: the caller's arguments, passed through unchanged.
    unsafe { libc::dladdr(address, info) }
}
