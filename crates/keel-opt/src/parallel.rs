//! Execute independent function passes between serial module barriers.

use crate::{ClearScratch, NOT_CLEAN, OptimizationContext, Pass, Versions, analysis, canonicalize};
use keel_ir::Function;

/// Large modules amortize starting workers and publishing clean stamps.
pub(super) const MIN_FUNCTIONS: usize = 1024;
/// Each distinct pass instance occupies a bit in the clean mask.
pub(super) const MAX_PASSES: usize = u64::BITS as usize;
pub(super) const MAX_WORKERS: usize = 32;

pub(super) enum Workers {
    Fixed(usize),
    Borrowed(usize),
}

pub(super) struct Batch<'a, 'scope> {
    pub(super) passes: &'scope [&'a dyn Pass],
    pub(super) repeats: bool,
    pub(super) scope: Option<&'scope (dyn Fn(&Function) -> bool + Sync)>,
}

// A batch contains only audited function passes. A worker keeps its
// analysis session and scratch across the batch for its own functions.
pub(super) fn run_batch<'a>(
    functions: &mut [Function],
    canonical: &mut [bool],
    versions: &mut Versions<'a>,
    batch: Batch<'a, '_>,
    context: OptimizationContext,
    workers: Workers,
) {
    #[derive(Default, Clone, Copy)]
    struct Outcome {
        clean: u64,
        /// A pass changed more than the arrangement of values.
        renewed: bool,
        changed: bool,
    }

    let (workers, balance) = match workers {
        Workers::Fixed(count) => (count, false),
        Workers::Borrowed(count) => (count, count > 1),
    };
    let mut slots = Vec::new();
    let mut schedule = Vec::new();
    for &pass in batch.passes {
        debug_assert!(pass.deterministic());
        let slot = versions.slot(pass);
        let bit_index = slots.iter().position(|&s| s == slot).unwrap_or_else(|| {
            slots.push(slot);
            slots.len() - 1
        });
        schedule.push((
            pass,
            1_u64 << bit_index,
            pass.requires_canonical_form(),
            pass.produces_canonical_form(),
        ));
    }
    let mut outcomes = vec![Outcome::default(); functions.len()];
    let chunk = functions
        .len()
        .div_ceil(if balance { workers * 8 } else { workers });
    let input = &*versions;
    let run_shard = |shard: usize,
                     functions: &mut [Function],
                     canonical: &mut [bool],
                     outcomes: &mut [Outcome]| {
        for (offset, ((func, canonical), outcome)) in functions
            .iter_mut()
            .zip(canonical)
            .zip(outcomes)
            .enumerate()
        {
            let index = shard * chunk + offset;
            if batch.repeats && input.is_settled(index) {
                continue;
            }
            for (bit, &slot) in slots.iter().enumerate() {
                if input.clean[slot].1.get(index) == Some(&input.version[index]) {
                    outcome.clean |= 1 << bit;
                }
            }
            for &(pass, bit, needs_canonical, makes_canonical) in &schedule {
                if !pass.enabled_for(func) || batch.scope.is_some_and(|enabled| !enabled(func)) {
                    continue;
                }
                if outcome.clean & bit != 0 {
                    *canonical |= needs_canonical || makes_canonical;
                    continue;
                }
                if needs_canonical && !*canonical {
                    if canonicalize::run(func) {
                        outcome.changed = true;
                        outcome.clean = 0;
                    }
                    *canonical = true;
                }
                let context = OptimizationContext {
                    canonical: needs_canonical,
                    ..context
                };
                let changed = pass.run(func, &context);
                if changed {
                    outcome.changed = true;
                    outcome.renewed |= !pass.arranges_values();
                    outcome.clean = 0;
                } else {
                    outcome.clean |= bit;
                }
                *canonical = makes_canonical || (*canonical && !changed);
            }
            // This worker has run every pass in the batch for this function.
            analysis::forget(func);
        }
    };
    let shards = functions
        .chunks_mut(chunk)
        .zip(canonical.chunks_mut(chunk))
        .zip(outcomes.chunks_mut(chunk))
        .enumerate();
    if balance {
        // A few large bodies can dominate an otherwise even function count.
        // Keep the original indices for version publication after the work.
        let mut pending: Vec<_> = shards.collect();
        pending.sort_unstable_by_key(|(_, ((functions, _), _))| {
            functions.iter().map(Function::num_insts).sum::<usize>()
        });
        let pending = std::sync::Mutex::new(pending);
        let run = || {
            let _clear = ClearScratch;
            let _analyses = analysis::Session::new();
            loop {
                let work = pending.lock().expect("optimizer queue poisoned").pop();
                let Some((index, ((functions, canonical), outcomes))) = work else {
                    break;
                };
                run_shard(index, functions, canonical, outcomes);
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
            for (index, ((functions, canonical), outcomes)) in shards {
                let run = move || {
                    let _clear = ClearScratch;
                    let _analyses = analysis::Session::new();
                    run_shard(index, functions, canonical, outcomes);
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
    // Only equality between stamps matters. Advance once per function that
    // changed, then publish the passes known clean on its final revision.
    for (index, outcome) in outcomes.into_iter().enumerate() {
        if outcome.renewed {
            versions.renew(index);
        } else if outcome.changed {
            versions.rearrange(index);
        }
        for (bit, &slot) in slots.iter().enumerate() {
            if outcome.clean & (1 << bit) != 0 {
                let clean = &mut versions.clean[slot].1;
                if clean.len() <= index {
                    clean.resize(versions.version.len(), NOT_CLEAN);
                }
                clean[index] = versions.version[index];
            }
        }
    }
}
