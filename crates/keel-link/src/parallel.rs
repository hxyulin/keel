//! Scoped, cost-balanced work with results restored to input order.

pub(crate) use pool::run;
use std::sync::Mutex;

#[cfg(test)]
thread_local! {
    /// A worker count that tests force on the calling thread.
    pub(crate) static FORCED_WORKERS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

pub(crate) fn workers(cost: usize, grain: usize) -> usize {
    #[cfg(test)]
    if let Some(workers) = FORCED_WORKERS.get() {
        return workers;
    }
    if cost / grain < 2 {
        return 1;
    }
    (cost / grain).min(available())
}

pub(crate) fn available() -> usize {
    #[cfg(test)]
    if let Some(workers) = FORCED_WORKERS.get() {
        return workers;
    }
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

pub(crate) fn map<T: Send, R: Send>(
    items: Vec<T>,
    cost: impl Fn(&T) -> usize,
    grain: usize,
    apply: impl Fn(T) -> R + Sync,
) -> Vec<R> {
    let total = items.iter().map(&cost).fold(0usize, usize::saturating_add);
    map_with_workers(items, cost, workers(total, grain), apply)
}

pub(crate) fn map_with_workers<T: Send, R: Send>(
    items: Vec<T>,
    cost: impl Fn(&T) -> usize,
    workers: usize,
    apply: impl Fn(T) -> R + Sync,
) -> Vec<R> {
    let workers = workers.min(items.len());
    if workers <= 1 {
        return items.into_iter().map(apply).collect();
    }
    let mut jobs: Vec<_> = items
        .into_iter()
        .enumerate()
        .map(|(i, item)| (i, cost(&item), item))
        .collect();
    let count = jobs.len();
    // Threads take the cheapest jobs last, so that they end together.
    jobs.sort_unstable_by_key(|(_, cost, _)| *cost);
    // Take several cheap jobs at once, so that the lock stays free.
    let total = jobs.iter().map(|job| job.1).fold(0, usize::saturating_add);
    let share = total / (workers * SHARES_PER_WORKER);
    let jobs = Mutex::new(jobs);
    let results = Mutex::new(Vec::with_capacity(count));
    run(workers, &|| {
        let mut done = Vec::new();
        loop {
            let mut taken = Vec::new();
            {
                let mut jobs = jobs.lock().expect("link worker panicked");
                let mut planned = 0;
                while (planned < share || taken.is_empty())
                    && let Some((i, cost, item)) = jobs.pop()
                {
                    planned = planned.saturating_add(cost);
                    taken.push((i, item));
                }
            }
            if taken.is_empty() {
                break;
            }
            done.extend(taken.into_iter().map(|(i, item)| (i, apply(item))));
        }
        results
            .lock()
            .expect("link worker panicked")
            .append(&mut done);
    });
    let mut results = results.into_inner().expect("link worker panicked");
    results.sort_unstable_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, result)| result).collect()
}

/// How often a thread asks for more work while mapping.
const SHARES_PER_WORKER: usize = 8;

/// Run both, the second on another thread when `parallel`.
pub(crate) fn join<A, B: Send>(
    parallel: bool,
    first: impl FnOnce() -> A,
    second: impl FnOnce() -> B + Send,
) -> (A, B) {
    if !parallel {
        return (first(), second());
    }
    std::thread::scope(|scope| {
        let second = scope.spawn(second);
        let first = first();
        (first, second.join().expect("link worker panicked"))
    })
}

mod pool {
    //! Threads that stay for the next phase of a link.
    //!
    //! A link has many short parallel phases. Starting threads for each one costs
    //! more than some of the phases, and the allocator gives every new thread fresh
    //! memory. The threads end when no link has needed them for a while.
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
    use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
    use std::time::Duration;

    /// How long a thread without work stays.
    const IDLE: Duration = Duration::from_millis(100);

    type Work = dyn Fn() + Sync;

    struct State {
        /// The work of the current [`run`], and how many more threads may join it.
        work: Option<&'static Work>,
        openings: usize,
        /// Threads that are in `work`.
        active: usize,
        /// Threads that wait for work.
        idle: usize,
        /// Whether a [`run`] uses the pool.
        busy: bool,
        panicked: bool,
    }

    static STATE: Mutex<State> = Mutex::new(State {
        work: None,
        openings: 0,
        active: 0,
        idle: 0,
        busy: false,
        panicked: false,
    });
    static OPENED: Condvar = Condvar::new();
    static FINISHED: Condvar = Condvar::new();

    fn state() -> MutexGuard<'static, State> {
        // No code panics while it holds the lock.
        STATE.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Call `work` on this thread and on up to `threads - 1` others, and return
    /// when all calls have. A thread that arrives late does not call it, so `work`
    /// must take its tasks from a shared list until none is left.
    ///
    /// # Panics
    /// Panics if a call does.
    pub(crate) fn run(threads: usize, work: &(dyn Fn() + Sync)) {
        let mut pool = state();
        if pool.busy {
            // Another link, or work inside work.
            drop(pool);
            std::thread::scope(|scope| {
                for _ in 1..threads {
                    scope.spawn(work);
                }
                work();
            });
            return;
        }
        // SAFETY: `Close` removes the reference from the pool and waits for the
        // threads that took it, before this function returns or unwinds.
        let shared = unsafe { std::mem::transmute::<&(dyn Fn() + Sync), &'static Work>(work) };
        pool.busy = true;
        pool.panicked = false;
        pool.work = Some(shared);
        pool.openings = threads - 1;
        let missing = pool.openings.saturating_sub(pool.idle);
        drop(pool);
        let close = Close;
        OPENED.notify_all();
        for _ in 0..missing {
            // Without another thread, this one does all the work.
            let _ = std::thread::Builder::new().spawn(serve);
        }
        let result = catch_unwind(AssertUnwindSafe(work));
        drop(close);
        let panicked = state().panicked;
        if let Err(panic) = result {
            resume_unwind(panic);
        }
        assert!(!panicked, "link worker panicked");
    }

    /// Ends a [`run`].
    struct Close;
    impl Drop for Close {
        fn drop(&mut self) {
            let mut pool = state();
            pool.work = None;
            while pool.active != 0 {
                pool = FINISHED.wait(pool).unwrap_or_else(PoisonError::into_inner);
            }
            pool.busy = false;
        }
    }

    fn serve() {
        let mut pool = state();
        loop {
            if pool.openings != 0
                && let Some(work) = pool.work
            {
                pool.openings -= 1;
                pool.active += 1;
                drop(pool);
                let result = catch_unwind(AssertUnwindSafe(work));
                pool = state();
                pool.panicked |= result.is_err();
                pool.active -= 1;
                if pool.active == 0 {
                    FINISHED.notify_all();
                }
                continue;
            }
            pool.idle += 1;
            let (next, waited) = OPENED
                .wait_timeout(pool, IDLE)
                .unwrap_or_else(PoisonError::into_inner);
            pool = next;
            pool.idle -= 1;
            if waited.timed_out() && pool.work.is_none() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ordered_results_preserve_owned_inputs_and_first_error() {
        for workers in [1, 2, 8] {
            let inputs = vec![
                "first".to_owned(),
                "a much longer second".to_owned(),
                "third".to_owned(),
            ];
            let result = map_with_workers(inputs, String::len, workers, Err::<(), _>);
            assert_eq!(
                result.into_iter().collect::<Result<Vec<_>, _>>(),
                Err("first".to_owned())
            );
        }
    }

    #[test]
    fn work_inside_work_runs_and_a_panic_leaves_the_pool_usable() {
        let nested = || {
            map_with_workers(vec![1usize, 2, 3], usize::clone, 3, |i| {
                let inner = map_with_workers(vec![i; 4], usize::clone, 2, |i| i * 10);
                inner.into_iter().sum::<usize>()
            })
        };
        assert_eq!(nested(), [40, 80, 120]);
        let failed = std::panic::catch_unwind(|| {
            map_with_workers(vec![1usize, 2, 3], usize::clone, 3, |i| assert_ne!(i, 2))
        });
        assert!(failed.is_err());
        assert_eq!(nested(), [40, 80, 120]);
    }
}
