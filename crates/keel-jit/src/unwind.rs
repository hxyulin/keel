//! Unwind information of JIT images.
//!
//! Each image carries the linker's `__unwind_info` (compact unwind, with
//! DWARF-mode entries that point into the image's `__eh_frame`), exactly as
//! in a linked file. libunwind finds those sections for loaded images
//! through dyld. For JIT images the loader registers a callback with
//! `__unw_add_find_dynamic_unwind_sections` (libunwind in macOS 14 and
//! later), which returns the same sections for a JIT address. C++
//! exceptions and Rust panics therefore unwind through JIT frames with the
//! same encodings, personalities and LSDAs as in a linked program.
use std::sync::{OnceLock, RwLock};

/// libunwind's `unw_dynamic_unwind_sections`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct Sections {
    dso_base: usize,
    dwarf_section: usize,
    dwarf_section_length: usize,
    compact_unwind_section: usize,
    compact_unwind_section_length: usize,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Image {
    /// `[start, end)` of the image's code.
    pub start: usize,
    pub end: usize,
    pub base: usize,
    pub eh_frame: (usize, usize),
    pub unwind_info: (usize, usize),
}

static IMAGES: RwLock<Vec<Image>> = RwLock::new(Vec::new());
static FINDER: OnceLock<Result<(), String>> = OnceLock::new();

unsafe extern "C" fn find(address: usize, info: *mut Sections) -> libc::c_int {
    let Ok(images) = IMAGES.read() else {
        return 0;
    };
    let Some(image) = images.iter().find(|i| (i.start..i.end).contains(&address)) else {
        return 0;
    };
    // SAFETY: libunwind passes a valid out pointer.
    unsafe {
        *info = Sections {
            dso_base: image.base,
            dwarf_section: image.eh_frame.0,
            dwarf_section_length: image.eh_frame.1,
            compact_unwind_section: image.unwind_info.0,
            compact_unwind_section_length: image.unwind_info.1,
        };
    }
    1
}

type AddFinder =
    unsafe extern "C" fn(unsafe extern "C" fn(usize, *mut Sections) -> libc::c_int) -> libc::c_int;

/// Make libunwind find `image`'s unwind sections.
///
/// # Errors
/// Returns an error when this libunwind lacks dynamic unwind sections.
pub(crate) fn register(image: Image) -> Result<(), String> {
    FINDER
        .get_or_init(|| {
            // SAFETY: dlsym with a NUL-terminated name.
            let add = unsafe {
                libc::dlsym(
                    libc::RTLD_DEFAULT,
                    c"__unw_add_find_dynamic_unwind_sections".as_ptr(),
                )
            };
            if add.is_null() {
                return Err("libunwind lacks __unw_add_find_dynamic_unwind_sections (macOS 14 or later is required)".into());
            }
            // SAFETY: the symbol has this signature in libunwind.
            let add: AddFinder = unsafe { std::mem::transmute(add) };
            // SAFETY: `find` stays valid for the life of the process.
            if unsafe { add(find) } != 0 {
                return Err("__unw_add_find_dynamic_unwind_sections failed".into());
            }
            Ok(())
        })
        .clone()?;
    IMAGES.write().expect("unwind registry lock").push(image);
    Ok(())
}
