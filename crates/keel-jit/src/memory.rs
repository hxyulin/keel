//! Executable memory for JIT images and code blocks.
//!
//! Linux reserves inaccessible pages and seals code RX after placement.
//! On macOS the arena is one `MAP_JIT` mapping, reserved up front so that every image
//! and code block lies within ADRP range (±4 GiB) of every other.
//! `MAP_JIT | MAP_FIXED` over an existing reservation fails on macOS, so the
//! whole arena is mapped `MAP_JIT`, and data ranges are replaced with
//! ordinary anonymous mappings. Data then stays writable while a thread runs
//! JIT code, because `pthread_jit_write_protect_np` only switches `MAP_JIT`
//! pages between writable and executable for the calling thread.
//!
//! Images grow upward from the start of the arena and code blocks downward
//! from its end, so a block can be allocated while an image is being linked.
#[cfg(target_os = "macos")]
use std::cell::Cell;
use std::sync::Mutex;

/// Page granularity for the native loader.
#[cfg(target_os = "linux")]
pub const PAGE: usize = 4096;
#[cfg(target_os = "macos")]
pub const PAGE: usize = 0x4000;

fn align_up(n: usize, a: usize) -> Option<usize> {
    Some(n.checked_add(a - 1)? & !(a - 1))
}

fn os_error(what: &str) -> String {
    format!("{what}: {}", std::io::Error::last_os_error())
}

/// A reserved range of virtual memory.
#[derive(Debug)]
pub struct Arena {
    start: usize,
    size: usize,
    cursors: Mutex<Cursors>,
}

#[derive(Debug)]
struct Cursors {
    /// The end of the last image.
    low: usize,
    /// The start of the last code block.
    high: usize,
}

/// Memory from [`Arena::alloc_code`]. On Linux the initial protection is
/// read-write. Seal the pages with `mprotect` before running them.
/// On macOS write inside a `WriteScope` and call `invalidate_icache`.
#[derive(Clone, Copy, Debug)]
pub struct CodeBlock {
    pub address: usize,
    pub size: usize,
}

impl Arena {
    /// Reserve `size` bytes, rounded up to whole pages. Dropping an unused
    /// arena releases the reservation. Once allocated, code and images can
    /// outlive the arena and stay mapped until process exit.
    ///
    /// # Errors
    /// Returns the system error if the mapping fails.
    pub fn new(size: usize) -> Result<Self, String> {
        let size = align_up(size, PAGE).ok_or("arena size overflow")?;
        #[cfg(target_os = "linux")]
        let (protection, flags) = (libc::PROT_NONE, libc::MAP_PRIVATE | libc::MAP_ANON);
        #[cfg(target_os = "macos")]
        let (protection, flags) = (
            libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
            libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_JIT,
        );
        // SAFETY: an anonymous private mapping at an address the kernel
        // chooses aliases no existing memory.
        let start = unsafe { libc::mmap(std::ptr::null_mut(), size, protection, flags, -1, 0) };
        if start == libc::MAP_FAILED {
            return Err(os_error("JIT arena mapping failed"));
        }
        let start = start as usize;
        Ok(Self {
            start,
            size,
            cursors: Mutex::new(Cursors {
                low: start,
                high: start + size,
            }),
        })
    }

    /// The first address of the arena.
    pub fn start(&self) -> usize {
        self.start
    }

    /// Whether `[address, address + size)` lies in the arena.
    pub fn contains(&self, address: usize, size: usize) -> bool {
        address >= self.start
            && address
                .checked_add(size)
                .is_some_and(|end| end <= self.start + self.size)
    }

    /// The page where the next image starts. Only one image may be placed
    /// at a time; the loader serializes loads.
    pub(crate) fn next_image(&self) -> usize {
        self.cursors.lock().expect("arena lock").low
    }

    /// Claim `[base, base + size)` for an image that starts at
    /// [`Arena::next_image`].
    pub(crate) fn claim_image(&self, base: usize, size: usize) -> Result<(), String> {
        let mut cursors = self.cursors.lock().expect("arena lock");
        let end = align_up(size, PAGE)
            .and_then(|size| base.checked_add(size))
            .ok_or("image size overflow")?;
        if base != cursors.low || end > cursors.high {
            return Err("JIT arena is full".into());
        }
        cursors.low = end;
        Ok(())
    }

    /// Only the serialized image loader advances low. Code allocations can
    /// still advance high while an image is being installed.
    #[cfg(target_os = "linux")]
    pub(crate) fn install_image(
        &self,
        base: usize,
        size: usize,
        install: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        self.claim_image(base, size)?;
        let result =
            protect(base, size, libc::PROT_READ | libc::PROT_WRITE).and_then(|()| install());
        if result.is_err() {
            discard(base, size)?;
            self.cursors.lock().expect("arena lock").low = base;
        }
        result
    }

    /// Hold the high cursor while the slot table plans new chunks. No
    /// pointer to these pages can escape until the callback succeeds.
    #[cfg(target_os = "linux")]
    pub(crate) fn stage_code(
        &self,
        size: usize,
        align: usize,
        install: impl FnOnce(usize) -> Result<(), String>,
    ) -> Result<(), String> {
        if size == 0 {
            return install(0);
        }
        let mut cursors = self.cursors.lock().expect("arena lock");
        let start = cursors
            .high
            .checked_sub(size)
            .map(|a| a & !(align - 1))
            .filter(|&a| a >= cursors.low)
            .ok_or("JIT arena is full for function entries")?;
        protect(start, size, libc::PROT_READ | libc::PROT_WRITE)?;
        if let Err(error) = install(start) {
            discard(start, size)?;
            return Err(error);
        }
        cursors.high = start;
        Ok(())
    }

    /// Allocate `size` bytes of executable memory aligned to `align`, a power
    /// of two no larger than 16 KiB. Blocks are never freed.
    ///
    /// # Errors
    /// Returns an error when the arena is full.
    pub fn alloc_code(&self, size: usize, align: usize) -> Result<CodeBlock, String> {
        if !align.is_power_of_two() || align > 16384 {
            return Err("code alignment must be a power of two up to 16 KiB".into());
        }
        let mut cursors = self.cursors.lock().expect("arena lock");
        #[cfg(target_os = "linux")]
        let align = align.max(PAGE);
        let address = cursors
            .high
            .checked_sub(size)
            .map(|a| a & !(align - 1))
            .filter(|&a| a >= cursors.low)
            .ok_or("JIT arena is full")?;
        #[cfg(target_os = "linux")]
        protect(
            address,
            cursors.high - address,
            libc::PROT_READ | libc::PROT_WRITE,
        )?;
        cursors.high = address;
        Ok(CodeBlock { address, size })
    }

    /// Replace `[address, address + size)` (whole pages in the arena) with
    /// ordinary read-write memory, which never becomes executable.
    #[cfg(target_os = "macos")]
    pub(crate) fn map_data(&self, address: usize, size: usize) -> Result<(), String> {
        if !address.is_multiple_of(PAGE) || !size.is_multiple_of(PAGE) {
            return Err("data mapping must cover whole pages".into());
        }
        if size == 0 {
            return Ok(());
        }
        if !self.contains(address, size) {
            return Err("data mapping outside the JIT arena".into());
        }
        // SAFETY: the range is page-aligned, inside the arena, and part of an
        // image claimed by this loader that nothing references yet.
        let mapped = unsafe {
            libc::mmap(
                address as *mut libc::c_void,
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        if mapped as usize != address {
            return Err(os_error("JIT data mapping failed"));
        }
        Ok(())
    }

    /// Make data pages read-only.
    #[cfg(target_os = "macos")]
    pub(crate) fn protect_read_only(&self, address: usize, size: usize) -> Result<(), String> {
        if size == 0 {
            return Ok(());
        }
        // SAFETY: the pages are data pages of an image this loader mapped.
        if unsafe { libc::mprotect(address as *mut libc::c_void, size, libc::PROT_READ) } != 0 {
            return Err(os_error("JIT mprotect failed"));
        }
        Ok(())
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        if let Ok(cursors) = self.cursors.get_mut()
            && cursors.low == self.start
            && cursors.high == self.start + self.size
        {
            // SAFETY: neither cursor moved. This is still the entire original
            // mapping, with no image, code block or debugger registration.
            unsafe { libc::munmap(self.start as *mut libc::c_void, self.size) };
        }
    }
}

#[cfg(target_os = "macos")]
thread_local! {
    static WRITE_DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// Makes `MAP_JIT` memory writable, and not executable, for the current
/// thread until dropped. Scopes nest. Other threads keep executing.
#[derive(Debug)]
pub struct WriteScope {
    _not_send: std::marker::PhantomData<*const ()>,
}

impl WriteScope {
    pub fn new() -> Self {
        #[cfg(target_os = "macos")]
        WRITE_DEPTH.with(|depth| {
            if depth.get() == 0 {
                // SAFETY: toggles this thread's MAP_JIT permissions only.
                unsafe { libc::pthread_jit_write_protect_np(0) };
            }
            depth.set(depth.get() + 1);
        });
        Self {
            _not_send: std::marker::PhantomData,
        }
    }
}

impl Default for WriteScope {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for WriteScope {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        WRITE_DEPTH.with(|depth| {
            depth.set(depth.get() - 1);
            if depth.get() == 0 {
                // SAFETY: toggles this thread's MAP_JIT permissions only.
                unsafe { libc::pthread_jit_write_protect_np(1) };
            }
        });
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn sys_icache_invalidate(start: *mut libc::c_void, len: usize);
}

/// Discard stale instructions for `[address, address + size)` after writing
/// code, before any thread runs it.
#[cfg(target_os = "macos")]
pub fn invalidate_icache(address: usize, size: usize) {
    // SAFETY: cache maintenance on a range does not access its contents in
    // a way the caller can observe, and needs no particular mapping.
    unsafe { sys_icache_invalidate(address as *mut libc::c_void, size) };
}

#[cfg(target_os = "linux")]
pub(crate) fn protect(address: usize, size: usize, flags: i32) -> Result<(), String> {
    // SAFETY: callers supply whole pages of the reserved arena.
    if size != 0 && unsafe { libc::mprotect(address as *mut _, size, flags) } != 0 {
        return Err(os_error("JIT mprotect failed"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn discard(start: usize, size: usize) -> Result<(), String> {
    if size == 0 {
        return Ok(());
    }
    protect(start, size, libc::PROT_NONE)?;
    // SAFETY: these private anonymous pages are unpublished. Discarding
    // their contents restores zero-filled BSS for the next placement.
    if unsafe { libc::madvise(start as *mut _, size, libc::MADV_DONTNEED) } != 0 {
        return Err(os_error("discarding failed JIT allocation"));
    }
    Ok(())
}
