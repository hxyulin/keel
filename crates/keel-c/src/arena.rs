//! Arenas for the syntax tree. Tree nodes are `Copy`, so nothing in an
//! arena needs dropping: freeing one frees its chunks and nothing else.
//!
//! File-scope nodes (global initializers) go in the compilation's arena,
//! with everything else that lives as long as it. Consecutive function
//! bodies share chunks, released after their last definition is dropped.

use bumpalo::Bump;
use std::sync::Arc;

struct BodyChunks(Bump);

// SAFETY: only the parser can access the Bump. Lowering can read the
// allocated nodes and share ownership of the chunks after parsing ends.
unsafe impl Sync for BodyChunks {}

#[derive(Default)]
pub(crate) struct BodyArenas {
    current: Option<Arc<BodyChunks>>,
    bodies: usize,
}

impl BodyArenas {
    /// Begins a body in the current arena, or starts another arena.
    ///
    /// # Safety
    ///
    /// Only the parser may access the returned bump. Its allocations must
    /// not outlive the returned owner.
    pub(crate) unsafe fn begin<'a>(&mut self) -> (BodyArena, &'a Bump) {
        // Fill most of the last chunk before rotating. Cap the number of
        // bodies and rotate after a large body even if its last chunk has room.
        const MIN_BATCH: usize = 24 * 1024;
        const MAX_BATCH: usize = 96 * 1024;
        const TAIL: usize = 4 * 1024;
        if self.bodies == 8
            || self.current.as_deref().is_none_or(|BodyChunks(bump)| {
                let capacity = bump.allocated_bytes();
                capacity >= MAX_BATCH || (capacity >= MIN_BATCH && bump.chunk_capacity() < TAIL)
            })
        {
            let bump = self
                .current
                .as_ref()
                .map_or_else(Bump::new, |_| Bump::with_capacity(4032));
            self.current = Some(Arc::new(BodyChunks(bump)));
            self.bodies = 0;
        }
        self.bodies += 1;
        let chunks = self.current.as_ref().expect("body arena initialized");
        // SAFETY: the returned owner keeps the allocation stable, and the
        // caller guarantees its validity and exclusive allocation access.
        let bump = unsafe { &(*Arc::as_ptr(chunks)).0 };
        (
            BodyArena {
                chunks: Arc::clone(chunks),
                bytes: used_bytes(bump),
            },
            bump,
        )
    }
}

/// A function body's arena. The parser hands out its nodes as `&'a`, like
/// everything else in the tree, but they live only as long as the arena:
/// only the function's own definition may refer to them. A `static`
/// local's initializer, which outlives the function, goes in the
/// compilation's arena instead.
pub struct BodyArena {
    chunks: Arc<BodyChunks>,
    bytes: usize,
}

impl BodyArena {
    /// Records this body's approximate allocation size before lowering.
    pub(crate) fn finish(&mut self, bump: &Bump) {
        self.bytes = used_bytes(bump) - self.bytes;
    }

    /// Identity of the allocation shared by this group's bodies.
    pub(crate) fn group(&self) -> *const () {
        Arc::as_ptr(&self.chunks).cast()
    }

    /// An estimate of the bytes of nodes in this body.
    pub fn used_bytes(&self) -> usize {
        self.bytes
    }
}

fn used_bytes(bump: &Bump) -> usize {
    bump.allocated_bytes() - bump.chunk_capacity()
}

impl std::fmt::Debug for BodyArena {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BodyArena")
    }
}

#[cfg(test)]
mod tests {
    use super::BodyArenas;

    #[test]
    fn body_nodes_live_after_other_group_members_are_dropped() {
        let mut arenas = BodyArenas::default();
        // SAFETY: this thread alone allocates and each value is used only
        // while its returned body owner is live.
        let (mut first, bump) = unsafe { arenas.begin() };
        let first_value = bump.alloc(5_u64);
        first.finish(bump);
        // SAFETY: this thread alone allocates and the worker keeps the
        // returned owner until it has finished reading the value.
        let (mut second, bump) = unsafe { arenas.begin() };
        let second_value = bump.alloc_slice_copy(&[13_u64, 21]);
        second.finish(bump);
        assert_eq!(first.group(), second.group());
        assert_eq!(*first_value, 5);
        drop(arenas);
        std::thread::spawn(move || drop(first)).join().unwrap();
        let second = std::thread::spawn(move || {
            assert_eq!(second_value, [13, 21]);
            second
        })
        .join()
        .unwrap();
        drop(second);
    }
}
