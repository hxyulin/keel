//! Execute independent function passes between serial module barriers.

use crate::{
    CANONICAL, ClearScratch, OptimizationContext, Pass, PassState, PassStates, SETTLED, Slot,
    analysis, canonicalize,
};
use keel_ir::Function;

/// Modules with this many functions amortize starting workers.
pub(super) const MIN_FUNCTIONS: usize = 1024;
/// So do modules with fewer functions but this many instructions.
pub(super) const MIN_INSTRUCTIONS: usize = 8_192;
/// How much of such a module each worker the pipeline starts needs.
pub(super) const INSTRUCTIONS_PER_WORKER: usize = 4_096;
pub(super) const MAX_WORKERS: usize = 32;

pub(super) enum Workers {
    Fixed(usize),
    Borrowed(usize),
}

pub(super) struct Batch<'a, 'scope> {
    pub(super) passes: &'scope [(&'a dyn Pass, Slot)],
    pub(super) repeats: bool,
    pub(super) scope: Option<&'scope (dyn Fn(&Function) -> bool + Sync)>,
}

// A batch contains only audited function passes. A worker keeps its
// analysis session and scratch across the batch for its own functions.
pub(super) fn run_batch<'a>(
    functions: &mut [Function],
    states: &mut PassStates,
    batch: Batch<'a, '_>,
    context: OptimizationContext,
    workers: Workers,
) {
    // A borrowed worker can arrive late or not at all, so it takes every
    // shard from the queue. A fixed worker is a thread the caller reserved:
    // it starts with a shard of its own and then also takes from the queue.
    let (workers, own_shard) = match workers {
        Workers::Fixed(count) => (count, true),
        Workers::Borrowed(count) => (count, false),
    };
    // Shards much smaller than a worker's share let the queue even out
    // function sizes and core speeds.
    let balance = workers > 1;
    let chunk = functions
        .len()
        .div_ceil(if balance { workers * 8 } else { workers });
    // Each shard owns its functions and their clean bits. Changes are
    // immediately visible to later passes, including the next serial pass.
    let words = states.words;
    let run_shard = |functions: &mut [Function], bits: &mut [u64]| {
        for (func, row) in functions.iter_mut().zip(bits.chunks_exact_mut(words)) {
            let mut state = PassState(row);
            if batch.repeats && state.has(SETTLED) {
                continue;
            }
            for &(pass, slot) in batch.passes {
                if !pass.enabled_for(func) || batch.scope.is_some_and(|enabled| !enabled(func)) {
                    continue;
                }
                let canonical = pass.requires_canonical_form();
                if state.has(slot) {
                    if canonical || pass.produces_canonical_form() {
                        state.mark(CANONICAL);
                    }
                    continue;
                }
                if canonical && !state.has(CANONICAL) {
                    if canonicalize::run(func) {
                        state.invalidate(true);
                    }
                    state.mark(CANONICAL);
                }
                let changed = pass.run(
                    func,
                    &OptimizationContext {
                        canonical,
                        ..context
                    },
                );
                state.record(pass, Some(slot), changed);
            }
            analysis::forget(func);
        }
    };
    let shards = functions
        .chunks_mut(chunk)
        .zip(states.bits.chunks_mut(words * chunk));
    if balance {
        // A few large bodies can dominate an otherwise even function count.
        // The largest shards go first, so the small ones fill in at the end.
        let mut pending: Vec<Shard<'_>> = shards.collect();
        pending.sort_unstable_by_key(|(functions, _)| {
            functions.iter().map(Function::num_insts).sum::<usize>()
        });
        let mut first: Vec<Option<Shard<'_>>> = (0..if own_shard { workers } else { 0 })
            .map(|_| pending.pop())
            .collect();
        let pending = &std::sync::Mutex::new(pending);
        let run_shard = &run_shard;
        std::thread::scope(|scope| {
            let mut threads = keel_util::workers::WorkerJoins::default();
            for _ in 1..workers {
                let own = first.pop().flatten();
                threads.push(scope.spawn(move || drain(own, pending, run_shard)));
            }
            drain(first.pop().flatten(), pending, run_shard);
        });
    } else {
        // One worker: the calling thread runs the only shard.
        let _clear = ClearScratch;
        let _analyses = analysis::Session::new();
        for (functions, bits) in shards {
            run_shard(functions, bits);
        }
    }
}

/// A run of functions and their clean bits.
type Shard<'a> = (&'a mut [Function], &'a mut [u64]);

/// Runs `first`, if any, and then shards from `pending` until none are left.
fn drain<'a>(
    first: Option<Shard<'a>>,
    pending: &std::sync::Mutex<Vec<Shard<'a>>>,
    run_shard: &impl Fn(&mut [Function], &mut [u64]),
) {
    let _clear = ClearScratch;
    let _analyses = analysis::Session::new();
    let take = || pending.lock().expect("optimizer queue poisoned").pop();
    let mut work = first.or_else(take);
    while let Some((functions, bits)) = work {
        run_shard(functions, bits);
        work = take();
    }
}
