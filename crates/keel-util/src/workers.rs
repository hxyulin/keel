//! Worker reservations shared by compiler stages.

/// Grants up to the requested number of additional workers without waiting.
pub type BorrowWorkers<'a> = dyn Fn(usize) -> WorkerSlots<'a> + 'a;

/// A reservation for workers in addition to the calling thread.
/// Keep it alive until all workers have joined.
#[must_use]
pub struct WorkerSlots<'a> {
    count: usize,
    release: Option<Box<dyn FnOnce() + 'a>>,
}

impl<'a> WorkerSlots<'a> {
    pub fn empty() -> Self {
        Self {
            count: 0,
            release: None,
        }
    }

    /// Hold `count` extra workers and return them with `release` on drop.
    pub fn new(count: usize, release: impl FnOnce() + 'a) -> Self {
        Self {
            count,
            release: Some(Box::new(release)),
        }
    }

    pub fn count(&self) -> usize {
        self.count
    }
}

impl std::fmt::Debug for WorkerSlots<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerSlots")
            .field("count", &self.count)
            .finish_non_exhaustive()
    }
}

impl Drop for WorkerSlots<'_> {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

/// Joins scoped worker threads, including their thread-local destructors,
/// before the caller can reuse their slots.
#[derive(Debug, Default)]
pub struct WorkerJoins<'scope>(Vec<std::thread::ScopedJoinHandle<'scope, ()>>);

impl<'scope> WorkerJoins<'scope> {
    pub fn push(&mut self, thread: std::thread::ScopedJoinHandle<'scope, ()>) {
        self.0.push(thread);
    }
}

impl Drop for WorkerJoins<'_> {
    fn drop(&mut self) {
        let mut first_panic = None;
        for thread in self.0.drain(..) {
            if let Err(panic) = thread.join()
                && first_panic.is_none()
            {
                first_panic = Some(panic);
            }
        }
        if let Some(panic) = first_panic
            && !std::thread::panicking()
        {
            std::panic::resume_unwind(panic);
        }
    }
}
