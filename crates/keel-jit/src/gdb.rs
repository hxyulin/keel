//! The GDB JIT interface, which lldb and gdb read to find JIT code.
//!
//! The debugger sets a breakpoint in `__jit_debug_register_code` and, when
//! it stops there, reads the entry that `__jit_debug_descriptor` names. An
//! entry's symbol file is the JIT image itself: a Mach-O dylib linked at the
//! address where it runs, with its symbol table in `__LINKEDIT`, so the
//! debugger needs no slide. lldb ignores the interface on macOS unless
//! `settings set plugin.jit-loader.gdb.enable on` is set.
use std::sync::Mutex;

#[repr(C)]
#[derive(Debug)]
pub struct JitCodeEntry {
    next: *mut JitCodeEntry,
    previous: *mut JitCodeEntry,
    symfile: *const u8,
    size: u64,
}

#[repr(C)]
#[derive(Debug)]
pub struct JitDescriptor {
    version: u32,
    action: u32,
    relevant: *mut JitCodeEntry,
    first: *mut JitCodeEntry,
}

const REGISTER: u32 = 1;

/// Read by the debugger; the names and layout are the interface.
#[unsafe(no_mangle)]
#[used]
pub static mut __jit_debug_descriptor: JitDescriptor = JitDescriptor {
    version: 1,
    action: 0,
    relevant: std::ptr::null_mut(),
    first: std::ptr::null_mut(),
};

/// The debugger's breakpoint. It must not be inlined or folded away.
#[unsafe(no_mangle)]
#[inline(never)]
pub extern "C" fn __jit_debug_register_code() {
    // Keep a distinct body so the function has its own address.
    std::hint::black_box(());
}

/// Serializes updates of the descriptor's list.
static LOCK: Mutex<()> = Mutex::new(());

/// Announce the image at `[address, address + size)` to an attached
/// debugger. The entry and the image stay alive for the process.
pub(crate) fn register(address: usize, size: usize) {
    let _guard = LOCK.lock().expect("GDB JIT lock");
    // SAFETY: entries are leaked and only linked under LOCK; the debugger
    // reads the descriptor only while this thread is stopped in
    // __jit_debug_register_code.
    unsafe {
        let descriptor = &raw mut __jit_debug_descriptor;
        let entry = Box::into_raw(Box::new(JitCodeEntry {
            next: (*descriptor).first,
            previous: std::ptr::null_mut(),
            symfile: address as *const u8,
            size: size as u64,
        }));
        if !(*descriptor).first.is_null() {
            (*(*descriptor).first).previous = entry;
        }
        (*descriptor).first = entry;
        (*descriptor).relevant = entry;
        (*descriptor).action = REGISTER;
    }
    __jit_debug_register_code();
}
