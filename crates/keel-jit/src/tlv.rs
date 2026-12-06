//! Thread-local variables of JIT images.
//!
//! Mach-O code reaches a thread-local through a descriptor of three words in
//! `__thread_vars`: a thunk, a key and an offset into the image's TLS
//! template. The code loads the thunk and calls it with the descriptor in
//! x0, and the thunk returns the variable's address in x0. dyld points each
//! thunk at its `tlv_get_addr` and allocates a key per image, but only for
//! images it loads itself and with no API for other images.
//!
//! The JIT does the same with its own thunk. The linker resolves the
//! descriptors' `__tlv_bootstrap` reference to [`thunk`]. The loader
//! creates one pthread key per image that has thread-locals and writes it
//! into each descriptor. The thunk reads the thread's block for the key
//! from the thread-specific data array that `TPIDRRO_EL0` points to, which
//! is what `pthread_getspecific` reads. A thread's first access allocates
//! the block, copies the template into it and stores it with
//! `pthread_setspecific`; the key's destructor frees it when the thread
//! exits. Callers assume the thunk preserves every register except x0, x16
//! and x17, so its slow path saves the rest around the allocation.
use std::collections::HashMap;
use std::sync::RwLock;

#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
std::arch::global_asm!(
    ".globl _keel_jit_tlv_get_addr",
    ".p2align 2",
    "_keel_jit_tlv_get_addr:",
    "ldr x16, [x0, #8]",
    "mrs x17, TPIDRRO_EL0",
    "and x17, x17, #-8",
    "ldr x17, [x17, x16, lsl #3]",
    "cbz x17, 1f",
    "ldr x16, [x0, #16]",
    "add x0, x17, x16",
    "ret",
    "1:",
    "stp x29, x30, [sp, #-16]!",
    "mov x29, sp",
    "stp x1, x2, [sp, #-16]!",
    "stp x3, x4, [sp, #-16]!",
    "stp x5, x6, [sp, #-16]!",
    "stp x7, x8, [sp, #-16]!",
    "stp x9, x10, [sp, #-16]!",
    "stp x11, x12, [sp, #-16]!",
    "stp x13, x14, [sp, #-16]!",
    "stp x15, x18, [sp, #-16]!",
    "stp q0, q1, [sp, #-32]!",
    "stp q2, q3, [sp, #-32]!",
    "stp q4, q5, [sp, #-32]!",
    "stp q6, q7, [sp, #-32]!",
    "stp q8, q9, [sp, #-32]!",
    "stp q10, q11, [sp, #-32]!",
    "stp q12, q13, [sp, #-32]!",
    "stp q14, q15, [sp, #-32]!",
    "stp q16, q17, [sp, #-32]!",
    "stp q18, q19, [sp, #-32]!",
    "stp q20, q21, [sp, #-32]!",
    "stp q22, q23, [sp, #-32]!",
    "stp q24, q25, [sp, #-32]!",
    "stp q26, q27, [sp, #-32]!",
    "stp q28, q29, [sp, #-32]!",
    "stp q30, q31, [sp, #-32]!",
    "stp x0, xzr, [sp, #-16]!",
    "bl _keel_jit_tlv_allocate",
    "mov x17, x0",
    "ldp x0, xzr, [sp], #16",
    "ldp q30, q31, [sp], #32",
    "ldp q28, q29, [sp], #32",
    "ldp q26, q27, [sp], #32",
    "ldp q24, q25, [sp], #32",
    "ldp q22, q23, [sp], #32",
    "ldp q20, q21, [sp], #32",
    "ldp q18, q19, [sp], #32",
    "ldp q16, q17, [sp], #32",
    "ldp q14, q15, [sp], #32",
    "ldp q12, q13, [sp], #32",
    "ldp q10, q11, [sp], #32",
    "ldp q8, q9, [sp], #32",
    "ldp q6, q7, [sp], #32",
    "ldp q4, q5, [sp], #32",
    "ldp q2, q3, [sp], #32",
    "ldp q0, q1, [sp], #32",
    "ldp x15, x18, [sp], #16",
    "ldp x13, x14, [sp], #16",
    "ldp x11, x12, [sp], #16",
    "ldp x9, x10, [sp], #16",
    "ldp x7, x8, [sp], #16",
    "ldp x5, x6, [sp], #16",
    "ldp x3, x4, [sp], #16",
    "ldp x1, x2, [sp], #16",
    "ldp x29, x30, [sp], #16",
    "ldr x16, [x0, #16]",
    "add x0, x17, x16",
    "ret",
);

unsafe extern "C" {
    fn keel_jit_tlv_get_addr();
}

/// The address JIT images' `__tlv_bootstrap` references resolve to.
pub(crate) fn thunk() -> u64 {
    keel_jit_tlv_get_addr as *const () as u64
}

/// The initial contents of one image's thread-locals.
#[derive(Debug)]
struct Template {
    /// Initialized bytes, from `__thread_data`.
    data: Vec<u8>,
    /// Bytes in the block, including zero-initialized `__thread_bss`.
    size: usize,
    alignment: usize,
}

static TEMPLATES: RwLock<Option<HashMap<libc::pthread_key_t, Template>>> = RwLock::new(None);

unsafe extern "C" fn free_block(block: *mut libc::c_void) {
    // SAFETY: blocks come from posix_memalign in keel_jit_tlv_allocate.
    unsafe { libc::free(block) };
}

/// Create the key for an image whose thread-locals start as `data`
/// followed by zeros up to `size` bytes, with the given alignment.
pub(crate) fn register(data: Vec<u8>, size: usize, alignment: usize) -> Result<u64, String> {
    let mut key: libc::pthread_key_t = 0;
    // SAFETY: `key` is a valid out pointer and the destructor frees blocks
    // that keel_jit_tlv_allocate allocated with posix_memalign.
    if unsafe { libc::pthread_key_create(&mut key, Some(free_block)) } != 0 {
        return Err("pthread_key_create failed for JIT thread-locals".into());
    }
    let alignment = alignment.max(std::mem::size_of::<usize>());
    TEMPLATES
        .write()
        .expect("TLV template lock")
        .get_or_insert_with(HashMap::new)
        .insert(
            key,
            Template {
                data,
                size,
                alignment,
            },
        );
    Ok(key as u64)
}

/// The thunk's slow path: allocate and initialize this thread's block for
/// the descriptor's key. Aborts if allocation fails, since the thunk cannot
/// report an error.
///
/// # Safety
/// `descriptor` must be a JIT TLV descriptor whose key came from
/// [`register`].
#[unsafe(no_mangle)]
unsafe extern "C" fn keel_jit_tlv_allocate(descriptor: *const u64) -> *mut u8 {
    // SAFETY: the thunk passes a descriptor of three words.
    let key = unsafe { *descriptor.add(1) } as libc::pthread_key_t;
    let templates = TEMPLATES.read().expect("TLV template lock");
    let Some(template) = templates.as_ref().and_then(|t| t.get(&key)) else {
        std::process::abort();
    };
    let mut block = std::ptr::null_mut();
    // SAFETY: `block` is a valid out pointer, and the alignment is a power
    // of two and a multiple of the pointer size.
    if unsafe { libc::posix_memalign(&mut block, template.alignment, template.size.max(1)) } != 0 {
        std::process::abort();
    }
    let block = block.cast::<u8>();
    // SAFETY: the block holds `size` bytes, and `data` is no longer.
    unsafe {
        std::ptr::copy_nonoverlapping(template.data.as_ptr(), block, template.data.len());
        std::ptr::write_bytes(
            block.add(template.data.len()),
            0,
            template.size - template.data.len(),
        );
    }
    // SAFETY: the key is live; the destructor frees the block at thread exit.
    unsafe { libc::pthread_setspecific(key, block.cast()) };
    block
}
