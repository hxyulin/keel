//! Replaceable function entries.
//!
//! In `Calls::Slots` mode every JIT-defined global function has an entry in
//! executable memory, and every reference to the function resolves to its
//! entry rather than its body. The entry is the function's identity: function
//! pointers taken before and after a replacement compare equal, and calls
//! through them reach the current body.
//!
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
//! Entries live in 16 KiB chunks aligned to 16 KiB. A chunk starts with two
//! words: the resolver thunk's address, which every lazy path loads, and the
//! address of the table's first chunk, a stable key for the resolver.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::memory::{Arena, WriteScope, invalidate_icache};

pub(crate) const CHUNK: usize = 16384;
const HEADER: usize = 16;
pub const ENTRY: usize = 24;
const PER_CHUNK: usize = (CHUNK - HEADER) / ENTRY;
/// Offset of the lazy path, which a lazy slot points at.
pub(crate) const LAZY: u64 = 8;
/// Offset of the slot word.
pub(crate) const SLOT: usize = 16;

/// One entry per function name, grouped in chunks.
#[derive(Debug)]
pub struct Slots {
    thunk: u64,
    first: Option<usize>,
    current: usize,
    used: usize,
    by_name: HashMap<String, u64>,
    names: HashMap<u64, String>,
}

impl Slots {
    pub fn new(thunk: u64) -> Self {
        Slots {
            thunk,
            first: None,
            current: 0,
            used: PER_CHUNK,
            by_name: HashMap::new(),
            names: HashMap::new(),
        }
    }

    /// Used chunks stay mapped, so this key cannot be reused by a later table.
    pub fn owner(&self) -> Option<usize> {
        self.first
    }

    /// Only a new entry inherits a prior image's body. Otherwise it starts lazy.
    pub fn entry(&mut self, arena: &Arena, name: &str, body: Option<u64>) -> Result<u64, String> {
        if let Some(&entry) = self.by_name.get(name) {
            return Ok(entry);
        }
        if self.used == PER_CHUNK {
            let chunk = arena.alloc_code(CHUNK, CHUNK)?.address;
            assert_eq!(chunk % CHUNK, 0, "entry chunks must be 16 KiB aligned");
            let owner = *self.first.get_or_insert(chunk);
            let _write = WriteScope::new();
            // SAFETY: the chunk is fresh, writable and 16 KiB long.
            unsafe { (chunk as *mut [u64; 2]).write([self.thunk, owner as u64]) };
            self.current = chunk;
            self.used = 0;
        }
        let offset = HEADER + self.used * ENTRY;
        self.used += 1;
        let at = self.current + offset;
        let entry = at as u64;
        let words = encode(offset, body.unwrap_or(entry + LAZY));
        {
            let _write = WriteScope::new();
            // SAFETY: the entry is unused, writable and 8-byte aligned.
            unsafe { (at as *mut [u32; 6]).write(words) };
        }
        invalidate_icache(at, ENTRY);
        self.by_name.insert(name.to_owned(), entry);
        self.names.insert(entry, name.to_owned());
        Ok(entry)
    }

    /// The entry for `name`, if it has one.
    pub fn get(&self, name: &str) -> Option<u64> {
        self.by_name.get(name).copied()
    }

    /// The function an entry belongs to.
    pub fn name(&self, entry: u64) -> Option<&str> {
        self.names.get(&entry).map(String::as_str)
    }

    /// The body `entry` currently calls; `entry + LAZY` while uncompiled.
    pub fn body(&self, entry: u64) -> u64 {
        self.slot(entry).load(Ordering::Acquire)
    }

    /// Points `entry` at `body`. Callers must have made `body` executable and
    /// visible to instruction fetch first.
    pub fn set(&self, entry: u64, body: u64) {
        let _write = WriteScope::new();
        self.slot(entry).store(body, Ordering::Release);
    }

    fn slot(&self, entry: u64) -> &AtomicU64 {
        assert!(self.names.contains_key(&entry), "not an entry: {entry:#x}");
        // SAFETY: entries are 8-byte aligned, never unmapped, and their slot
        // word is only accessed atomically.
        unsafe { &*((entry as usize + SLOT) as *const AtomicU64) }
    }
}

/// The six words of an entry at byte `offset` in its chunk, with slot `body`.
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
    fn entries_encode_literal_loads() {
        let words = encode(16, 0x1122_3344_5566_7788);
        assert_eq!(words[0], 0x5800_0090, "ldr x16, #16");
        // ldr x17, #-24: imm19 = -6.
        assert_eq!(words[2], 0x5800_0000 | ((-6i32 as u32 & 0x7ffff) << 5) | 17);
        assert_eq!(words[4..], [0x5566_7788, 0x1122_3344]);
    }

    #[test]
    fn replacing_a_body_redirects_calls_and_keeps_the_entry() {
        let arena = Arena::new(1 << 20).unwrap();
        let mut slots = Slots::new(0);
        let add = |n: u32| body(&arena, &[0x1100_0000 | (n << 10), RET]); // add w0, w0, #n
        let entry = slots.entry(&arena, "inc", None).unwrap();
        slots.set(entry, add(1));
        // SAFETY: the entry jumps to a body with this signature.
        let f: extern "C" fn(u32) -> u32 = unsafe { std::mem::transmute(entry) };
        assert_eq!(f(41), 42);
        slots.set(entry, add(2));
        assert_eq!(f(41), 43);
        assert_eq!(slots.entry(&arena, "inc", None).unwrap(), entry);
    }

    #[test]
    fn chunks_fill_before_a_new_one_is_mapped() {
        let arena = Arena::new(1 << 20).unwrap();
        let mut slots = Slots::new(0);
        let entries: Vec<_> = (0..=PER_CHUNK)
            .map(|i| slots.entry(&arena, &format!("f{i}"), None).unwrap())
            .collect();
        let owner = slots.owner().unwrap();
        assert_eq!(entries[0] as usize, owner + HEADER);
        assert_ne!(slots.current, owner);
        for chunk in [owner, slots.current] {
            // SAFETY: this is the aligned owner word of a live chunk.
            assert_eq!(unsafe { *((chunk + 8) as *const usize) }, owner);
        }
        assert_eq!(entries[1] - entries[0], ENTRY as u64);
        assert_eq!(entries[PER_CHUNK] % CHUNK as u64, HEADER as u64);
        assert!(entries.iter().all(|&e| slots.body(e) == e + LAZY));
    }

    pub(crate) const RET: u32 = 0xd65f_03c0;

    /// Copies `words` into fresh code memory and returns its address.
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
        invalidate_icache(block.address, words.len() * 4);
        block.address as u64
    }
}
