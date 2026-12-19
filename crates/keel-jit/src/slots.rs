//! Replaceable function entries.
//!
//! In `Calls::Slots` mode every JIT-defined global function has an entry in
//! executable memory, and every reference to the function resolves to its
//! entry rather than its body. The entry is the function's identity: function
//! pointers taken before and after a replacement compare equal, and calls
//! through them reach the current body.
//!
//! Linux puts the slot at the same offset in a separate writable chunk.
//! The x86-64 entry jumps through that slot with RIP-relative addressing.
//! On macOS the layout is
//! ```text
//! entry+0   ldr  x16, entry+16    load the slot
//! entry+4   br   x16
//! entry+8   ldr  x17, chunk+0     lazy path: load the resolver thunk
//! entry+12  br   x17              x16 = entry+8 names the function
//! entry+16  .quad body            the slot; entry+8 until compiled
//! ```
//!
//! A replacement is one aligned 8-byte store to the slot. The slot is data,
//! so the store needs no instruction cache maintenance. Threads already in
//! the old body finish there; old bodies stay mapped.
//!
//! Each 16 KiB chunk starts with the thunk address and a pointer to the
//! owner record in the first chunk. Both outlive the function table.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crate::lazy::Functions;
use crate::memory::{Arena, WriteScope};

pub(crate) const CHUNK: usize = 16384;
const HEADER: usize = 16;
const DATA_OFFSET: usize = if cfg!(target_os = "linux") { CHUNK } else { 0 };
pub const ENTRY: usize = 24;
const PER_CHUNK: usize = (CHUNK - HEADER) / ENTRY;
// Only the first chunk spends entry space on the owner record.
const OWNER_ENTRIES: usize = size_of::<Owner>().div_ceil(ENTRY);
/// Offset of the lazy path, which a lazy slot points at.
pub(crate) const LAZY: u64 = 8;
/// Offset of the slot word.
#[cfg(target_os = "macos")]
pub(crate) const SLOT: usize = 16;
#[cfg(target_os = "linux")]
pub(crate) const SLOT: usize = CHUNK;

/// The thunk may arrive after the table was dropped. Synchronize the
/// weak upgrade with teardown in the permanent chunk, never across tables.
pub(crate) struct Owner(Mutex<Weak<Functions>>);

impl Owner {
    pub fn get(&self) -> Option<Arc<Functions>> {
        // Even an uncontended mutex writes to its lock word.
        let _write = WriteScope::new();
        self.0.lock().expect("lazy owner lock").upgrade()
    }
}

pub(crate) enum Binding {
    Lazy,
    Import(u64),
    Define(u64),
}

/// One entry per function name, grouped in chunks.
pub struct Slots {
    thunk: u64,
    owner: Option<&'static Owner>,
    chunks: Vec<usize>,
    by_name: HashMap<Arc<str>, u64>,
    names: Vec<Arc<str>>,
    pending: usize,
}

impl Drop for Slots {
    fn drop(&mut self) {
        if let Some(owner) = self.owner {
            let _write = WriteScope::new();
            *owner.0.lock().expect("lazy owner lock") = Weak::new();
        }
    }
}

impl Slots {
    pub fn new(thunk: u64) -> Self {
        Slots {
            thunk,
            owner: None,
            chunks: Vec::new(),
            by_name: HashMap::new(),
            names: Vec::new(),
            pending: 0,
        }
    }

    pub fn needs_source(&self) -> bool {
        self.pending != 0
    }

    #[cfg(test)]
    pub fn owner(&self) -> &'static Owner {
        self.owner.unwrap()
    }

    fn allocate_chunk(&mut self, arena: &Arena, table: &Weak<Functions>) -> Result<(), String> {
        let chunk = arena.alloc_code(CHUNK + DATA_OFFSET, CHUNK)?.address;
        #[cfg(target_os = "linux")]
        Self::prepare_code(chunk)?;
        self.add_chunk(chunk, table);
        Ok(())
    }

    fn add_chunk(&mut self, chunk: usize, table: &Weak<Functions>) {
        let data = chunk + DATA_OFFSET;
        assert_eq!(chunk % CHUNK, 0, "entry chunks must be 16 KiB aligned");
        let _write = WriteScope::new();
        let owner =
            *self.owner.get_or_insert_with(|| {
                const {
                    assert!(HEADER.is_multiple_of(align_of::<Owner>()) && OWNER_ENTRIES < PER_CHUNK)
                };
                let ptr = (data + HEADER) as *mut Owner;
                // SAFETY: the fresh, aligned header reserves this record permanently.
                // Only the mutex contents are modified after publication.
                unsafe {
                    ptr.write(Owner(Mutex::new(table.clone())));
                    &*ptr
                }
            });
        // SAFETY: these two words precede the owner and all entries.
        unsafe { (data as *mut [u64; 2]).write([self.thunk, owner as *const Owner as u64]) };
        self.chunks.push(chunk);
    }

    #[cfg(target_os = "linux")]
    fn prepare_code(chunk: usize) -> Result<(), String> {
        // Prepare all immutable entries before publishing any slot.
        for index in 0..PER_CHUNK {
            let offset = HEADER + index * ENTRY;
            let mut code = [0x90u8; ENTRY];
            // jmp [rip + slot]
            code[..2].copy_from_slice(&[0xff, 0x25]);
            code[2..6].copy_from_slice(&((SLOT - 6) as i32).to_le_bytes());
            // lea r11, [rip - 7] (lazy address), jmp [rip + thunk]
            code[8..17].copy_from_slice(&[0x4c, 0x8d, 0x1d, 0xf9, 0xff, 0xff, 0xff, 0xff, 0x25]);
            code[17..21].copy_from_slice(&((CHUNK - offset - 21) as i32).to_le_bytes());
            // SAFETY: each entry fits in the fresh writable code chunk.
            unsafe { ((chunk + offset) as *mut [u8; ENTRY]).write(code) };
        }
        crate::memory::protect(chunk, CHUNK, libc::PROT_READ | libc::PROT_EXEC)?;
        Ok(())
    }

    /// Plan missing entries without publishing names or changing existing
    /// slots. The caller holds the table lock across placement and sealing.
    #[cfg(target_os = "linux")]
    pub(super) fn stage(
        &mut self,
        arena: &Arena,
        table: &Weak<Functions>,
        entries: &[(&str, u64)],
        install: impl FnOnce(&[u64]) -> Result<(), String>,
    ) -> Result<(), String> {
        let missing = entries
            .iter()
            .filter(|(name, _)| !self.by_name.contains_key(*name))
            .count();
        let first = self.names.len() + OWNER_ENTRIES;
        let extra = if missing == 0 {
            0
        } else {
            (first + missing).div_ceil(PER_CHUNK) - self.chunks.len()
        };
        let stride = CHUNK + DATA_OFFSET;
        arena.stage_code(extra * stride, CHUNK, |start| {
            let chunks: Vec<_> = (0..extra).rev().map(|i| start + i * stride).collect();
            for &chunk in &chunks {
                Self::prepare_code(chunk)?;
            }
            let mut next = first;
            let addresses: Vec<_> = entries
                .iter()
                .map(|(name, _)| {
                    self.get(name).unwrap_or_else(|| {
                        let index = next;
                        next += 1;
                        let n = index / PER_CHUNK;
                        let chunk = self
                            .chunks
                            .get(n)
                            .copied()
                            .unwrap_or_else(|| chunks[n - self.chunks.len()]);
                        (chunk + HEADER + index % PER_CHUNK * ENTRY) as u64
                    })
                })
                .collect();
            install(&addresses)?;
            for chunk in chunks {
                self.add_chunk(chunk, table);
            }
            for (&(name, body), address) in entries.iter().zip(addresses) {
                if !self.by_name.contains_key(name) {
                    // SAFETY: the planned slot is fresh and remains writable.
                    unsafe { slot(address) }.store(body, Ordering::Release);
                    self.record(name, address);
                }
            }
            Ok(())
        })
    }

    fn record(&mut self, name: &str, entry: u64) {
        let name: Arc<str> = name.into();
        self.by_name.insert(name.clone(), entry);
        self.names.push(name);
    }

    pub fn entry(
        &mut self,
        arena: &Arena,
        table: &Weak<Functions>,
        name: &str,
        binding: Binding,
    ) -> Result<u64, String> {
        if let Some(&entry) = self.by_name.get(name) {
            // An import seeds a missing entry but never replaces a local declaration.
            if let Binding::Define(body) = binding {
                // SAFETY: the table recorded this entry on allocation.
                let slot = unsafe { slot(entry) };
                // The table lock serializes all writers.
                self.pending -= usize::from(slot.load(Ordering::Relaxed) == entry + LAZY);
                self.pending += usize::from(body == entry + LAZY);
                let _write = WriteScope::new();
                slot.store(body, Ordering::Release);
            }
            return Ok(entry);
        }
        let index = self.names.len() + OWNER_ENTRIES;
        if index / PER_CHUNK == self.chunks.len() {
            self.allocate_chunk(arena, table)?;
        }
        let offset = HEADER + (index % PER_CHUNK) * ENTRY;
        let at = self.chunks.last().expect("allocated chunk") + offset;
        let entry = at as u64;
        let body = match binding {
            Binding::Lazy => entry + LAZY,
            Binding::Import(body) | Binding::Define(body) => body,
        };
        self.pending += usize::from(body == entry + LAZY);
        #[cfg(target_os = "linux")]
        // SAFETY: this chunk owns the corresponding writable slot.
        unsafe { slot(entry) }.store(body, Ordering::Release);
        #[cfg(target_os = "macos")]
        {
            let words = encode(offset, body);
            {
                let _write = WriteScope::new();
                // SAFETY: the entry is unused, writable and 8-byte aligned.
                unsafe { (at as *mut [u32; 6]).write(words) };
            }
            crate::memory::invalidate_icache(at, ENTRY);
        }
        self.record(name, entry);
        Ok(entry)
    }

    /// The entry for `name`, if it has one.
    pub fn get(&self, name: &str) -> Option<u64> {
        self.by_name.get(name).copied()
    }

    /// Validate the entry before reading its slot. Names follow allocation
    /// order, so the chunk and offset replace a second hash table.
    pub fn lookup(&self, entry: u64) -> Option<(&Arc<str>, &'static AtomicU64)> {
        let at = entry as usize;
        let offset = (at % CHUNK).checked_sub(HEADER)?;
        if !offset.is_multiple_of(ENTRY) || offset / ENTRY >= PER_CHUNK {
            return None;
        }
        // Code blocks grow downwards. Images and other tables may interleave.
        let base = at - at % CHUNK;
        let chunk = self.chunks.binary_search_by(|probe| base.cmp(probe)).ok()?;
        let index = (chunk * PER_CHUNK + offset / ENTRY).checked_sub(OWNER_ENTRIES)?;
        let name = self.names.get(index)?;
        // SAFETY: the checks above establish that this entry was allocated.
        Some((name, unsafe { slot(entry) }))
    }
}

/// # Safety
/// `entry` must be an allocated entry.
pub(crate) unsafe fn slot(entry: u64) -> &'static AtomicU64 {
    // SAFETY: allocated entries stay mapped, and the aligned slot is
    // accessed only atomically after publication.
    unsafe { &*((entry as usize + SLOT) as *const AtomicU64) }
}

/// The six words of an entry at byte `offset` in its chunk, with slot `body`.
#[cfg(target_os = "macos")]
fn encode(offset: usize, body: u64) -> [u32; 6] {
    const LDR_LITERAL: u32 = 0x5800_0000;
    let literal = |from: usize, to: usize, rt: u32| {
        let delta = (to as isize - from as isize) / 4;
        LDR_LITERAL | ((delta as u32 & 0x7ffff) << 5) | rt
    };
    [
        literal(offset, offset + SLOT, 16),
        0xd61f_0200, // br x16
        literal(offset + LAZY as usize, 0, 17),
        0xd61f_0220, // br x17
        body as u32,
        (body >> 32) as u32,
    ]
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "macos")]
    fn entries_encode_literal_loads() {
        let words = encode(16, 0x1122_3344_5566_7788);
        assert_eq!(words[0], 0x5800_0090, "ldr x16, #16");
        // ldr x17, #-24: imm19 = -6.
        assert_eq!(words[2], 0x5800_0000 | ((-6i32 as u32 & 0x7ffff) << 5) | 17);
        assert_eq!(words[4..], [0x5566_7788, 0x1122_3344]);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn replacing_a_body_redirects_calls_and_keeps_the_entry() {
        let arena = Arena::new(1 << 20).unwrap();
        let mut slots = Slots::new(0);
        let add = |n: u32| body(&arena, &[0x1100_0000 | (n << 10), RET]); // add w0, w0, #n
        let mut bind = |binding| slots.entry(&arena, &Weak::new(), "inc", binding).unwrap();
        let entry = bind(Binding::Define(add(1)));
        // SAFETY: the entry jumps to a body with this signature.
        let f: extern "C" fn(u32) -> u32 = unsafe { std::mem::transmute(entry) };
        assert_eq!(f(41), 42);
        assert_eq!(bind(Binding::Define(add(2))), entry);
        assert_eq!(f(41), 43);
        assert_eq!(bind(Binding::Lazy), entry);
        assert!(!slots.needs_source());
    }

    #[test]
    fn lookup_checks_chunk_membership_and_entry_boundaries() {
        let arena = Arena::new(1 << 20).unwrap();
        let mut slots = Slots::new(0);
        let mut entries = Vec::new();
        let second = PER_CHUNK - OWNER_ENTRIES;
        for i in 0..=second {
            if i == second {
                arena.alloc_code(CHUNK, CHUNK).unwrap();
            }
            entries.push(
                slots
                    .entry(&arena, &Weak::new(), &format!("f{i}"), Binding::Lazy)
                    .unwrap(),
            );
        }
        let owner = slots.owner() as *const Owner as usize;
        assert_eq!(slots.chunks.len(), 2);
        for &chunk in &slots.chunks {
            let word = chunk + DATA_OFFSET + 8;
            // SAFETY: this is the aligned owner word of a live chunk.
            assert_eq!(unsafe { *(word as *const usize) }, owner);
        }
        assert_eq!(entries[1] - entries[0], ENTRY as u64);
        assert_eq!(entries[second] % CHUNK as u64, HEADER as u64);
        for (i, &entry) in entries.iter().enumerate() {
            let (name, slot) = slots.lookup(entry).unwrap();
            assert_eq!(&**name, format!("f{i}"));
            assert_eq!(slot.load(Ordering::Acquire), entry + LAZY);
        }
        for invalid in [
            entries[0] - ENTRY as u64,
            entries[0] + 8,
            entries[0] - CHUNK as u64,
            entries[second] - 8,
            entries[second] + ENTRY as u64,
        ] {
            assert!(slots.lookup(invalid).is_none());
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) const RET: u32 = 0xd65f_03c0;

    /// Copies `words` into fresh code memory and returns its address.
    #[cfg(target_os = "macos")]
    pub(crate) fn body(arena: &Arena, words: &[u32]) -> u64 {
        let block = arena.alloc_code(words.len() * 4, 4).unwrap();
        {
            let _write = WriteScope::new();
            // SAFETY: the block is fresh, writable and large enough.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    words.as_ptr(),
                    block.address as *mut u32,
                    words.len(),
                )
            };
        }
        crate::memory::invalidate_icache(block.address, words.len() * 4);
        block.address as u64
    }
}
