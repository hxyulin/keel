//! Execute independent function passes between serial module barriers.

use crate::{
    CANONICAL, ClearScratch, OptimizationContext, Pass, PassState, PassStates, SETTLED, Slot,
    analysis, canonicalize,
};
use keel_ir::Function;

/// Large modules amortize starting workers.
pub(super) const MIN_FUNCTIONS: usize = 1024;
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
    let (workers, balance) = match workers {
        Workers::Fixed(count) => (count, false),
        Workers::Borrowed(count) => (count, count > 1),
    };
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
        let mut pending: Vec<_> = shards.collect();
        pending.sort_unstable_by_key(|(functions, _)| {
            functions.iter().map(Function::num_insts).sum::<usize>()
        });
        let pending = std::sync::Mutex::new(pending);
        let run = || {
            let _clear = ClearScratch;
            let _analyses = analysis::Session::new();
            loop {
                let work = pending.lock().expect("optimizer queue poisoned").pop();
                let Some((functions, bits)) = work else {
                    break;
                };
                run_shard(functions, bits);
            }
        };
        std::thread::scope(|scope| {
            let mut threads = keel_util::workers::WorkerJoins::default();
            for _ in 1..workers {
                threads.push(scope.spawn(run));
            }
            run();
        });
    } else {
        std::thread::scope(|scope| {
            let mut caller = None;
            let run_shard = &run_shard;
            for (index, (functions, bits)) in shards.enumerate() {
                let run = move || {
                    let _clear = ClearScratch;
                    let _analyses = analysis::Session::new();
                    run_shard(functions, bits);
                };
                if index == 0 {
                    caller = Some(run);
                } else {
                    scope.spawn(run);
                }
            }
            if let Some(mut run) = caller {
                run();
            }
        });
    }
}
