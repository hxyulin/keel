//! Read-only file mappings, so a host can pass slices of a large file to
//! [`crate::Jit::load`] without reading it into memory first.
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

/// A file mapped read-only into memory, unmapped on drop.
///
/// The mapping shows the file's current contents. Keep the file unchanged
/// while it is mapped: another process that writes it changes these bytes,
/// and one that truncates it makes reading past the new end fault.
/// Replacing the file by renaming a new one over it is safe, since the
/// mapping keeps the old file.
pub struct MappedFile {
    address: *const u8,
    len: usize,
}

// SAFETY: the mapping is read-only and owned by this value; shared reads
// from any thread are sound.
unsafe impl Send for MappedFile {}
// SAFETY: as above.
unsafe impl Sync for MappedFile {}

impl MappedFile {
    /// Map the whole file at `path`.
    ///
    /// # Safety
    /// The underlying file must not be modified or truncated by this or any
    /// other process while the returned [`MappedFile`] is alive. Concurrent
    /// writes violate Rust's shared-slice immutability guarantees for
    /// [`MappedFile::bytes`], and truncation can cause `SIGBUS` on read.
    ///
    /// # Errors
    /// Returns the error from opening, inspecting or mapping the file.
    pub unsafe fn open(path: &Path) -> io::Result<Self> {
        let file = std::fs::File::open(path)?;
        let len = usize::try_from(file.metadata()?.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "file too large to map"))?;
        if len == 0 {
            // mmap rejects empty mappings.
            return Ok(Self {
                address: std::ptr::NonNull::dangling().as_ptr(),
                len,
            });
        }
        // SAFETY: a new private read-only mapping of an open file; it
        // overlaps no existing memory. The descriptor may close afterwards.
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if address == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            address: address.cast(),
            len,
        })
    }

    /// The file's bytes.
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: `address` maps `len` readable bytes (or dangles with
        // `len` 0) until this value drops.
        unsafe { std::slice::from_raw_parts(self.address, self.len) }
    }
}

impl AsRef<[u8]> for MappedFile {
    fn as_ref(&self) -> &[u8] {
        self.bytes()
    }
}

impl std::fmt::Debug for MappedFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MappedFile")
            .field("len", &self.len)
            .finish()
    }
}

impl Drop for MappedFile {
    fn drop(&mut self) {
        if self.len != 0 {
            // SAFETY: this value owns the mapping, and no borrow of its
            // bytes outlives it.
            unsafe { libc::munmap(self.address.cast_mut().cast(), self.len) };
        }
    }
}
