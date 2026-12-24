//! Compile independent C translation units to objects under one worker budget.
use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::HashSet;
use std::fmt;
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, ScopedJoinHandle};

use keel_util::workers::WorkerSlots;

use super::{Options, c_module_with_workers, codegen_threads, emit_module, emit_module_to};

thread_local! {
    // Only input workers install a buffer. Single-file and LTO diagnostics
    // retain their existing immediate writes to stderr.
    static DIAGNOSTICS: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
}

fn with_diagnostics<T>(f: impl FnOnce(Option<&mut Vec<u8>>) -> T) -> T {
    DIAGNOSTICS.with(|buffer| f(buffer.borrow_mut().as_mut()))
}

pub(super) fn append_trace(trace: &[u8]) {
    with_diagnostics(|buffer| buffer.expect("input buffer").extend_from_slice(trace));
}

pub(super) fn diagnostic(message: fmt::Arguments<'_>) {
    with_diagnostics(|buffer| match buffer {
        Some(buffer) => writeln!(buffer, "{message}").expect("writing to memory"),
        None => eprintln!("{message}"),
    });
}

pub(super) fn object_name(input: &str) -> Option<String> {
    let name = Path::new(input).file_name()?.to_str()?;
    Some(
        Path::new(name)
            .with_extension("o")
            .to_string_lossy()
            .into_owned(),
    )
}

pub(super) fn dependency_name(output: &str) -> String {
    side_path(output, "d").to_string_lossy().into_owned()
}

pub(super) fn side_path(output: &str, extension: &str) -> std::path::PathBuf {
    let path = Path::new(output);
    if path.file_name().is_some_and(|name| name == ".o") {
        return path.with_file_name(format!(".{extension}"));
    }
    path.with_extension(extension)
}

struct Job {
    input: String,
    output: String,
    size: u64,
    result: OnceLock<(bool, Vec<u8>)>,
}

const LARGE_SOURCE: u64 = 64 << 10;
const VERY_LARGE_SOURCE: u64 = 1 << 20;

pub(super) fn run(mut opts: Options) -> Result<(), String> {
    let mut jobs = Vec::new();
    let mut destinations = HashSet::new();
    let cwd = std::env::current_dir()
        .and_then(|cwd| cwd.canonicalize())
        .map_err(|e| format!("current directory: {e}"))?;
    for input in opts
        .input
        .take()
        .into_iter()
        .chain(std::mem::take(&mut opts.more_inputs))
    {
        let name = Path::new(&input)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let source = name.strip_suffix(".c");
        let preprocessed = name.strip_suffix(".i");
        let stem = source.or(preprocessed).ok_or_else(|| {
            format!("{input}: `-c` with several inputs accepts only .c or .i files")
        })?;
        if preprocessed.is_some() && (opts.save_temps || opts.user_dependencies) {
            return Err(format!(
                "{input}: dependencies and saved temporaries require raw C"
            ));
        }
        let output = format!("{stem}.o");
        let mut artifacts = vec![output.clone()];
        if opts.save_temps {
            artifacts.extend(
                ["i", "s"].map(|ext| side_path(&output, ext).to_string_lossy().into_owned()),
            );
        }
        if opts.user_dependencies {
            artifacts.push(dependency_name(&output));
        }
        for artifact in artifacts {
            if !destinations.insert(path_key(&cwd.join(&artifact))) {
                return Err(format!("{input}: duplicate output name `{artifact}`"));
            }
        }
        let size = std::fs::metadata(&input).map_or(0, |meta| meta.len());
        jobs.push(Job {
            input,
            output,
            size,
            result: OnceLock::new(),
        });
    }
    for job in &jobs {
        if let Ok(input) = Path::new(&job.input).canonicalize()
            && destinations.contains(&path_key(&input))
        {
            return Err(format!("{}: input conflicts with an output", job.input));
        }
    }

    let total = opts.jobs.unwrap_or_else(available_workers);
    let mut order: Vec<_> = jobs.iter().collect();
    // Give larger files a head start. Only the result drain uses input order.
    order.sort_by_key(|job| Reverse(job.size));
    let second_large = order
        .get(1)
        .is_some_and(|job| job.size >= VERY_LARGE_SOURCE);
    // Unoptimized builds with several very large inputs can use a larger
    // share of the budget to lower and generate code for those inputs.
    let runners = if second_large && !opts.optimizes() {
        total.get().div_ceil(2)
    } else if opts.jobs.is_none() || order[0].size >= LARGE_SOURCE {
        total.get() - total.get() / 3
    } else {
        total.get()
    }
    .min(jobs.len());
    opts.atomic_object = true;
    let worker = |budget: &Budget<'_, '_>| {
        profiling::register_thread!("keel C input");
        while let Some(job) = budget.take() {
            DIAGNOSTICS.with(|buffer| *buffer.borrow_mut() = Some(Vec::new()));
            let result = compile(job, &opts, budget);
            if let Err(error) = &result {
                diagnostic(format_args!("keel: {error}"));
            }
            let output =
                DIAGNOSTICS.with(|buffer| buffer.borrow_mut().take().expect("input buffer"));
            assert!(
                job.result.set((result.is_ok(), output)).is_ok(),
                "input dispatched twice"
            );
        }
    };
    thread::scope(|scope| {
        let budget = Arc::new(Budget {
            order: &order,
            total: total.get(),
            jobserver: opts.jobserver.as_deref(),
            dispatch: Mutex::new(Dispatch {
                next: 0,
                borrowed: 0,
                starting: runners - 1,
                runners: Vec::with_capacity(runners - 1),
            }),
        });
        for _ in 1..runners {
            let reservation = budget.jobserver.map(|jobserver| jobserver.reserve(1));
            if reservation.as_ref().is_some_and(|slots| slots.count == 0) {
                budget
                    .dispatch
                    .lock()
                    .expect("dispatch lock poisoned")
                    .starting = 0;
                break;
            }
            let budget_for_runner = Arc::clone(&budget);
            let runner =
                thread::Builder::new()
                    .stack_size(16 << 20)
                    .spawn_scoped(scope, move || {
                        let _reservation = reservation;
                        worker(&budget_for_runner);
                    });
            let mut dispatch = budget.dispatch.lock().expect("dispatch lock poisoned");
            dispatch.starting -= 1;
            match runner {
                Ok(thread) => dispatch.runners.push(thread),
                Err(_) => {
                    // The caller and any workers already started drain the queue.
                    dispatch.starting = 0;
                    break;
                }
            }
        }
        worker(&budget);
    });

    let mut success = true;
    let mut stderr = io::stderr().lock();
    for job in jobs {
        let (compiled, messages) = job.result.into_inner().expect("every input was dispatched");
        stderr
            .write_all(&messages)
            .map_err(|e| format!("stderr: {e}"))?;
        success &= compiled;
    }
    if success {
        Ok(())
    } else {
        Err("one or more inputs failed".into())
    }
}

/// Compile multiple C translation units for `-flto` in parallel while keeping
/// deterministic module merge order, warning order, and first-error reporting.
pub(super) fn compile_lto_modules(
    opts: &Options,
    inputs: &[String],
) -> Result<Vec<keel_ir::Module>, String> {
    let total = opts.jobs.unwrap_or_else(available_workers);
    if inputs.len() <= 1 || total.get() == 1 {
        let mut cache = opts.reuse_header_lexing.then(keel_c::PreprocessCache::new);
        let mut modules = Vec::with_capacity(inputs.len());
        for path in inputs {
            modules.push(super::c_module(opts, path, cache.as_mut())?);
        }
        return Ok(modules);
    }

    let mut order: Vec<(usize, &str, u64)> = inputs
        .iter()
        .enumerate()
        .map(|(idx, path)| {
            let size = std::fs::metadata(path).map_or(0, |meta| meta.len());
            (idx, path.as_str(), size)
        })
        .collect();
    // Dispatch larger TUs first to reduce tail latency; drain in input order.
    order.sort_by_key(|&(idx, _, size)| (Reverse(size), idx));

    let runners = total.get().min(inputs.len());
    let per_tu_frontend = if opts.jobserver.is_some() {
        NonZeroUsize::MIN
    } else {
        NonZeroUsize::new((total.get() / runners).max(1))
            .unwrap()
            .min(frontend_workers(opts))
    };

    type LtoSlot = OnceLock<(Result<keel_ir::Module, String>, Vec<u8>)>;
    let next = AtomicUsize::new(0);
    let failed_at = AtomicUsize::new(usize::MAX);
    let results: Vec<LtoSlot> = (0..inputs.len()).map(|_| OnceLock::new()).collect();

    let worker = || {
        profiling::register_thread!("keel LTO C input");
        let mut cache = opts.reuse_header_lexing.then(keel_c::PreprocessCache::new);
        loop {
            let slot = next.fetch_add(1, Ordering::Relaxed);
            let Some(&(orig_idx, path, _)) = order.get(slot) else {
                break;
            };
            if orig_idx > failed_at.load(Ordering::Relaxed) {
                continue;
            }
            DIAGNOSTICS.with(|buffer| *buffer.borrow_mut() = Some(Vec::new()));
            let result = c_module_with_workers(opts, path, cache.as_mut(), per_tu_frontend, None);
            let messages =
                DIAGNOSTICS.with(|buffer| buffer.borrow_mut().take().expect("input buffer"));
            if result.is_err() {
                failed_at.fetch_min(orig_idx, Ordering::Relaxed);
            }
            assert!(
                results[orig_idx].set((result, messages)).is_ok(),
                "LTO input dispatched twice"
            );
        }
    };

    thread::scope(|scope| {
        for _ in 1..runners {
            let reservation = opts.jobserver.as_deref().map(|js| js.reserve(1));
            if reservation.as_ref().is_some_and(|slots| slots.count == 0) {
                break;
            }
            let spawned =
                thread::Builder::new()
                    .stack_size(16 << 20)
                    .spawn_scoped(scope, move || {
                        let _reservation = reservation;
                        worker();
                    });
            if spawned.is_err() {
                break;
            }
        }
        worker();
    });

    let mut modules = Vec::with_capacity(inputs.len());
    let mut stderr = io::stderr().lock();
    for slot in results {
        let (result, messages) = slot
            .into_inner()
            .expect("every LTO input up to the first error was compiled");
        stderr
            .write_all(&messages)
            .map_err(|e| format!("stderr: {e}"))?;
        modules.push(result?);
    }
    Ok(modules)
}

fn path_key(path: &Path) -> std::path::PathBuf {
    if cfg!(target_os = "macos") {
        // Most macOS volumes alias case variants, including before a file exists.
        path.to_string_lossy().to_lowercase().into()
    } else {
        path.to_owned()
    }
}

fn compile(job: &Job, common: &Options, budget: &Budget<'_, '_>) -> Result<(), String> {
    let mut opts = common.clone();
    opts.output = Some(job.output.clone());
    if !matches!(opts.profile, crate::pgo::Mode::Off) {
        opts.input = Some(job.input.clone());
    }
    if opts.user_dependencies {
        opts.dependency_file = Some(dependency_name(&job.output));
    }
    let parallel = budget.total > 1 && job.size >= LARGE_SOURCE;
    let moderate_batch =
        budget.order.len() <= budget.total / 4 && budget.order[0].size < VERY_LARGE_SOURCE;
    if !parallel {
        opts.frontend_threads = Some(NonZeroUsize::MIN);
        opts.opt_threads = Some(NonZeroUsize::MIN);
    } else if job.size >= VERY_LARGE_SOURCE && budget.order[1].size < VERY_LARGE_SOURCE {
        // A lone large input can keep lowering while the small jobs drain.
        opts.frontend_threads
            .get_or_insert(NonZeroUsize::new(4).unwrap());
    } else if moderate_batch {
        opts.opt_threads
            .get_or_insert(NonZeroUsize::new(2).unwrap());
    }
    if parallel {
        // Several large inputs share the budget, so each lowers on two workers.
        opts.frontend_threads
            .get_or_insert(NonZeroUsize::new(2).unwrap());
    }
    let borrow = |requested| budget.lend(requested);
    let schedule: Option<&keel_util::workers::BorrowWorkers<'_>> = parallel.then_some(&borrow);
    let mut module =
        c_module_with_workers(&opts, &job.input, None, frontend_workers(&opts), schedule)?;
    opts.optimize_with_schedule(&mut module, schedule)
        .map_err(|e| format!("{}: {e}", job.input))?;
    if parallel && opts.frame_warning_limit.is_none() {
        if opts.codegen_threads.is_none() {
            let cap = NonZeroUsize::new(if moderate_batch { 4 } else { 8 }).unwrap();
            opts.codegen_threads = Some(codegen_threads(&opts, &module).min(cap));
        }
        emit_module_to(&opts, module, None, schedule)
    } else {
        opts.codegen_slots = Some(NonZeroUsize::MIN);
        emit_module(&opts, module)
    }
    .map_err(|e| format!("{}: {e}", job.input))
}

pub(super) fn limit_frontend(opts: &mut Options, limit: NonZeroUsize) {
    opts.frontend_threads = Some(frontend_workers(opts).min(limit));
}

pub(super) fn limit_optimizer(opts: &mut Options, limit: NonZeroUsize) {
    opts.opt_threads = Some(optimizer_workers(opts).min(limit));
}

fn available_workers() -> NonZeroUsize {
    std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN)
}

pub(super) fn frontend_workers(opts: &Options) -> NonZeroUsize {
    opts.frontend_threads
        .unwrap_or_else(|| available_workers().min(NonZeroUsize::new(4).unwrap()))
}

pub(super) fn optimizer_workers(opts: &Options) -> NonZeroUsize {
    opts.opt_threads
        .unwrap_or_else(|| available_workers().min(NonZeroUsize::new(8).unwrap()))
}

struct Budget<'a, 'scope> {
    order: &'a [&'a Job],
    total: usize,
    jobserver: Option<&'a crate::jobserver::Jobserver>,
    dispatch: Mutex<Dispatch<'scope>>,
}

struct Dispatch<'scope> {
    next: usize,
    borrowed: usize,
    starting: usize,
    runners: Vec<ScopedJoinHandle<'scope, ()>>,
}

impl Budget<'_, '_> {
    fn take(&self) -> Option<&Job> {
        let mut dispatch = self.dispatch.lock().expect("dispatch lock poisoned");
        let job = self.order.get(dispatch.next)?;
        dispatch.next += 1;
        Some(job)
    }

    // Every input runner holds a slot, including the calling thread. Reuse
    // its slot only after joining it, even if it has finished compiling.
    fn lend(&self, requested: usize) -> WorkerSlots<'_> {
        if requested == 0 {
            return WorkerSlots::empty();
        }
        let mut dispatch = self.dispatch.lock().expect("dispatch lock poisoned");
        if dispatch.next == self.order.len() {
            let mut index = 0;
            while index < dispatch.runners.len() {
                if dispatch.runners[index].is_finished() {
                    if let Err(panic) = dispatch.runners.swap_remove(index).join() {
                        drop(dispatch);
                        std::panic::resume_unwind(panic);
                    }
                } else {
                    index += 1;
                }
            }
        }
        let inputs = 1 + dispatch.starting + dispatch.runners.len();
        let count = (self.total - inputs - dispatch.borrowed).min(requested);
        let reservation = self
            .jobserver
            .filter(|_| count != 0)
            .map(|js| js.reserve(count));
        let count = reservation.as_ref().map_or(count, |slots| slots.count);
        if count == 0 {
            return WorkerSlots::empty();
        }
        dispatch.borrowed += count;
        WorkerSlots::new(count, move || {
            drop(reservation);
            self.dispatch
                .lock()
                .expect("dispatch lock poisoned")
                .borrowed -= count;
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    use std::sync::mpsc::{self, Receiver};

    #[test]
    fn joins_input_runners_before_reusing_their_slots() {
        let job = Job {
            input: "bad.c".into(),
            output: "bad.o".into(),
            size: 0,
            result: OnceLock::new(),
        };
        let running = AtomicUsize::new(1); // The caller.
        let peak = AtomicUsize::new(1);
        thread::scope(|scope| {
            let (ready, arrived) = mpsc::channel();
            let observe = |stop: Receiver<()>| {
                let ready = ready.clone();
                let running = &running;
                let peak = &peak;
                move || {
                    peak.fetch_max(running.fetch_add(1, Relaxed) + 1, Relaxed);
                    ready.send(()).unwrap();
                    let _ = stop.recv();
                    running.fetch_sub(1, Relaxed);
                }
            };
            let (stop_runner, run_input) = mpsc::channel();
            let budget = Budget {
                order: &[&job],
                total: 4,
                jobserver: None,
                dispatch: Mutex::new(Dispatch {
                    next: 0,
                    borrowed: 0,
                    starting: 0,
                    runners: vec![scope.spawn(observe(run_input))],
                }),
            };
            assert!(budget.take().is_some());
            arrived.recv().unwrap();
            let fail_input = || -> Result<(), &'static str> {
                let stage = budget.lend(4);
                assert_eq!(stage.count(), 2);
                thread::scope(|scope| {
                    let mut workers = keel_util::workers::WorkerJoins::default();
                    let mut stops = Vec::new();
                    for _ in 0..stage.count() {
                        let (stop, run) = mpsc::channel();
                        stops.push(stop);
                        workers.push(scope.spawn(observe(run)));
                    }
                    for _ in 0..stage.count() {
                        arrived.recv().unwrap();
                    }
                    assert_eq!(budget.lend(1).count(), 0);
                });
                // Returning an input error also drops the stage reservation.
                Err("failed input")
            };
            assert_eq!(fail_input(), Err("failed input"));
            assert_eq!(peak.load(Relaxed), 4);
            assert_eq!(budget.lend(4).count(), 2);
            drop(stop_runner);
            // The runner may still be shutting down. A future stage can use
            // its slot as soon as it has joined.
            loop {
                let next_stage = budget.lend(4);
                if next_stage.count() == 3 {
                    assert_eq!(running.load(Relaxed), 1);
                    break;
                }
                assert_eq!(next_stage.count(), 2);
                thread::yield_now();
            }
            assert_eq!(budget.lend(4).count(), 3);
            assert!(budget.take().is_none());
        });
    }

    #[test]
    fn parallel_lto_preserves_input_order_and_first_error() {
        let dir = keel_test_support::TempDir::new("keel-lto-parallel");
        let a = dir.join("a.c");
        let b = dir.join("b.c");
        let c = dir.join("c.c");
        // Make `c.c` much larger so parallel dispatch schedules it before `a.c`.
        std::fs::write(&a, "int fn_a(void) { return 1; }\n").unwrap();
        std::fs::write(&b, "int fn_b(void) { return 2; }\n").unwrap();
        let padding = "// padding\n".repeat(400);
        std::fs::write(&c, format!("{padding}int fn_c(void) {{ return 3; }}\n")).unwrap();
        let inputs: Vec<String> = [&a, &b, &c]
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();

        let compile_ir = |jobs: usize| {
            let mut opts = Options {
                lto: true,
                jobs: Some(NonZeroUsize::new(jobs).unwrap()),
                ..Options::default()
            };
            let modules = compile_lto_modules(&opts, &inputs).unwrap();
            let (merged, _) = super::super::merge_inputs(&mut opts, modules).unwrap();
            merged.to_string()
        };
        let serial = compile_ir(1);
        let parallel = compile_ir(4);
        assert_eq!(parallel, serial);

        // When both an earlier small TU and a later large TU fail, the first
        // failing TU in command-line order must be reported.
        let bad_first = dir.join("bad_first.c");
        let bad_large = dir.join("bad_large.c");
        std::fs::write(&bad_first, "int bad1(void) { return missing_first; }\n").unwrap();
        std::fs::write(
            &bad_large,
            format!("{padding}int bad2(void) {{ return missing_large; }}\n"),
        )
        .unwrap();
        let bad_inputs: Vec<String> = [&a, &bad_first, &bad_large]
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let opts = Options {
            lto: true,
            jobs: Some(NonZeroUsize::new(4).unwrap()),
            ..Options::default()
        };
        let err = compile_lto_modules(&opts, &bad_inputs).unwrap_err();
        assert!(
            err.contains("bad_first.c"),
            "expected first error, got: {err}"
        );
    }
}
