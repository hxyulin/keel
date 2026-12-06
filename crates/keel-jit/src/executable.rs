//! `_NSGetExecutablePath` for JIT code. A program run from a file that its
//! host loads into the JIT should see that file as its executable, not the
//! host. The loader resolves JIT references to `_NSGetExecutablePath` to
//! [`keel_jit_executable_path`], which reports the path set with
//! [`crate::Jit::set_executable_path`] and otherwise calls the real function.
use std::ffi::{CString, c_char, c_int};
use std::sync::RwLock;

static PATH: RwLock<Option<CString>> = RwLock::new(None);

pub(crate) fn set(path: Option<CString>) {
    *PATH.write().expect("JIT executable path lock") = path;
}

/// The address JIT code calls for `_NSGetExecutablePath`.
pub(crate) fn address() -> u64 {
    let f: unsafe extern "C" fn(*mut c_char, *mut u32) -> c_int = keel_jit_executable_path;
    f as usize as u64
}

unsafe extern "C" {
    fn _NSGetExecutablePath(buf: *mut c_char, bufsize: *mut u32) -> c_int;
}

/// `_NSGetExecutablePath` with the path set for JIT code: when `*bufsize`
/// holds the path and its NUL, copy both to `buf` and return 0; otherwise
/// set `*bufsize` to that size and return -1.
///
/// # Safety
/// As for `_NSGetExecutablePath`: `bufsize` is valid for reads and writes,
/// and `buf` for writes of `*bufsize` bytes.
unsafe extern "C" fn keel_jit_executable_path(buf: *mut c_char, bufsize: *mut u32) -> c_int {
    let path = PATH.read().expect("JIT executable path lock");
    let Some(path) = path.as_ref() else {
        drop(path);
        // SAFETY: the caller's arguments, passed through unchanged.
        return unsafe { _NSGetExecutablePath(buf, bufsize) };
    };
    let bytes = path.as_bytes_with_nul();
    let needed = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    // SAFETY: the caller passes a valid size pointer.
    if unsafe { *bufsize } < needed {
        // SAFETY: as above.
        unsafe { *bufsize = needed };
        return -1;
    }
    // SAFETY: `buf` has room for `*bufsize` bytes, at least `needed`.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr().cast(), buf, bytes.len()) };
    0
}
