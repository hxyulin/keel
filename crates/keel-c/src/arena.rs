//! Arenas for the syntax tree. Tree nodes are `Copy`, so nothing in an
//! arena needs dropping: freeing one frees its chunks and nothing else.
//!
//! File-scope nodes (global initializers) go in the compilation's arena,
//! with everything else that lives as long as it. Consecutive function
//! bodies share chunks in a non-`Sync` [`ParserBodyArena`] during parsing;
//! once a group rotates or parsing ends, consuming the [`ParserBodyArena`]
//! produces immutable, `Send + Sync` [`FrozenBodyArena`] handles that
//! lowering workers share and drop independently.

use bumpalo::Bump;
use std::marker::PhantomData;
use std::sync::Arc;

struct FrozenChunks {
    _bump: Box<Bump>,
}

// SAFETY: `FrozenChunks` is created exclusively by [`ParserBodyArena::freeze`],
// which consumes the mutable `ParserBodyArena` by value once all allocations
// into its `Bump` have ended. It exposes no `&Bump` or allocation methods;
// lowering threads only read the already-allocated immutable nodes and drop
// shared `Arc<FrozenChunks>` handles.
unsafe impl Sync for FrozenChunks {}

/// Mutable chunk group owned exclusively by the parser during body parsing.
///
/// Intentionally `!Send` and `!Sync`: no lowering worker can hold or read a
/// [`FrozenBodyArena`] referencing this `Bump` until [`Self::freeze`] consumes
/// it by value.
pub(crate) struct ParserBodyArena {
    bump: Box<Bump>,
    bodies: usize,
    _not_send_sync: PhantomData<*const ()>,
}

impl ParserBodyArena {
    /// Starts a fresh body arena group.
    pub(crate) fn new(initial: bool) -> Self {
        let bump = if initial {
            Bump::new()
        } else {
            Bump::with_capacity(4032)
        };
        Self {
            bump: Box::new(bump),
            bodies: 0,
            _not_send_sync: PhantomData,
        }
    }

    /// Whether the group should be frozen and replaced before the next body.
    pub(crate) fn should_rotate(&self) -> bool {
        // Fill most of the last chunk before rotating. Cap the number of
        // bodies and rotate after a large body even if its last chunk has room.
        const MIN_BATCH: usize = 24 * 1024;
        const MAX_BATCH: usize = 96 * 1024;
        const TAIL: usize = 4 * 1024;
        let capacity = self.bump.allocated_bytes();
        self.bodies == 8
            || capacity >= MAX_BATCH
            || (capacity >= MIN_BATCH && self.bump.chunk_capacity() < TAIL)
    }

    /// Begins allocating a body in this arena, returning its starting byte
    /// offset and the bump allocator reference.
    ///
    /// # Safety
    ///
    /// The caller must stop using the returned `&'a Bump` before calling
    /// [`Self::freeze`] or dropping `self`, and any allocated nodes must not
    /// outlive the [`FrozenBodyArena`] later produced by [`Self::freeze`].
    pub(crate) unsafe fn begin_body<'a>(&mut self) -> (usize, &'a Bump) {
        let start = used_bytes(&self.bump);
        // SAFETY: `self.bump` is heap-allocated behind `Box`, so its address is
        // stable; the caller guarantees it stops allocating before `freeze` or drop.
        let bump = unsafe { &*std::ptr::from_ref::<Bump>(&self.bump) };
        (start, bump)
    }

    /// Completes one body's allocation and returns its approximate byte count.
    pub(crate) fn end_body(&mut self, start_bytes: usize) -> usize {
        self.bodies += 1;
        used_bytes(&self.bump) - start_bytes
    }

    /// Freezes this arena group by consuming it, returning one immutable
    /// [`FrozenBodyArena`] handle per body in the group.
    pub(crate) fn freeze(
        self,
        body_bytes: impl IntoIterator<Item = usize>,
    ) -> Vec<FrozenBodyArena> {
        let chunks = Arc::new(FrozenChunks { _bump: self.bump });
        body_bytes
            .into_iter()
            .map(|bytes| FrozenBodyArena {
                chunks: Arc::clone(&chunks),
                bytes,
            })
            .collect()
    }
}

/// An immutable, `Send + Sync` owner for a function body's arena. The parser
/// hands out its nodes as `&'a`, like everything else in the tree, but they
/// live only as long as this frozen arena: only the function's own definition
/// may refer to them. A `static` local's initializer, which outlives the
/// function, goes in the compilation's arena instead.
pub struct FrozenBodyArena {
    chunks: Arc<FrozenChunks>,
    bytes: usize,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<FrozenBodyArena>();
};

impl FrozenBodyArena {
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

impl std::fmt::Debug for FrozenBodyArena {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FrozenBodyArena")
    }
}

#[cfg(test)]
mod tests {
    use super::ParserBodyArena;

    #[test]
    fn body_nodes_live_after_other_group_members_are_dropped() {
        let mut arena = ParserBodyArena::new(true);
        // SAFETY: this thread alone allocates, drops its `&Bump` before
        // freezing, and keeps each value alive via its `FrozenBodyArena`.
        let (first_start, bump) = unsafe { arena.begin_body() };
        let first_value = bump.alloc(5_u64);
        let first_bytes = arena.end_body(first_start);

        // SAFETY: this thread alone allocates, drops its `&Bump` before
        // freezing, and keeps the slice alive via its `FrozenBodyArena`.
        let (second_start, bump) = unsafe { arena.begin_body() };
        let second_value = bump.alloc_slice_copy(&[13_u64, 21]);
        let second_bytes = arena.end_body(second_start);

        let mut frozen = arena.freeze([first_bytes, second_bytes]).into_iter();
        let first = frozen.next().unwrap();
        let second = frozen.next().unwrap();

        assert_eq!(first.group(), second.group());
        assert_eq!(*first_value, 5);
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
