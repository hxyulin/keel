//! Compile independent C translation units to objects under one worker budget.
use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::HashSet;
use std::fmt;
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::{Condvar, Mutex, OnceLock};

use super::{Options, c_module, codegen_threads, emit_module};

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
    // A large TU can spend longer in its frontend than the rest of the queue
    // spends compiling. Keep its preprocessing overlap even under load.
    const LARGE_SOURCE: u64 = 1 << 20;
    let reserve_frontend = total.get() >= 8
        && jobs.len() >= total.get()
        && order[0].size >= LARGE_SOURCE
        && !order[0].input.ends_with(".i")
        && !opts.save_temps
        && !opts.user_dependencies
        && frontend_workers(&opts).get() > 1;
    let budget = Budget {
        order: &order,
        reserve_frontend,
        dispatch: Mutex::new(Dispatch {
            next: 0,
            free: total.get(),
        }),
        released: Condvar::new(),
    };
    opts.atomic_object = true;
    let worker = || {
        profiling::register_thread!("keel C input");
        while let Some((job, _slot, frontend)) = budget.take() {
            DIAGNOSTICS.with(|buffer| *buffer.borrow_mut() = Some(Vec::new()));
            let result = compile(job, &opts, &budget, frontend);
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
    std::thread::scope(|scope| {
        for _ in 1..jobs.len().min(total.get()) {
            if std::thread::Builder::new()
                .stack_size(16 << 20)
                .spawn_scoped(scope, worker)
                .is_err()
            {
                // The caller and any workers already started drain the queue.
                break;
            }
        }
        worker();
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

fn path_key(path: &Path) -> std::path::PathBuf {
    if cfg!(target_os = "macos") {
        // Most macOS volumes alias case variants, including before a file exists.
        path.to_string_lossy().to_lowercase().into()
    } else {
        path.to_owned()
    }
}

fn compile(
    job: &Job,
    common: &Options,
    budget: &Budget<'_>,
    frontend: Option<Slots<'_>>,
) -> Result<(), String> {
    let mut opts = common.clone();
    opts.output = Some(job.output.clone());
    if opts.user_dependencies {
        opts.dependency_file = Some(dependency_name(&job.output));
    }
    let mut module = {
        let slots = frontend.unwrap_or_else(|| budget.lend(frontend_workers(&opts)));
        opts.frontend_threads = Some(slots.workers());
        c_module(&opts, &job.input, None)?
    };
    {
        let slots = budget.lend(optimizer_workers(&opts));
        opts.opt_threads = Some(slots.workers());
        opts.optimize(&mut module)
            .map_err(|e| format!("{}: {e}", job.input))?;
    }
    let requested = if opts.frame_warning_limit.is_some() {
        NonZeroUsize::MIN
    } else {
        let threads = codegen_threads(&opts, &module);
        opts.codegen_threads = Some(threads);
        if threads == NonZeroUsize::MIN {
            threads
        } else {
            threads.saturating_add(1)
        }
    };
    let slots = budget.lend(requested);
    opts.codegen_slots = Some(slots.workers());
    emit_module(&opts, module).map_err(|e| format!("{}: {e}", job.input))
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
        .unwrap_or_else(|| available_workers().min(NonZeroUsize::new(2).unwrap()))
}

pub(super) fn optimizer_workers(opts: &Options) -> NonZeroUsize {
    opts.opt_threads
        .unwrap_or_else(|| available_workers().min(NonZeroUsize::new(8).unwrap()))
}

struct Budget<'a> {
    order: &'a [&'a Job],
    reserve_frontend: bool,
    dispatch: Mutex<Dispatch>,
    released: Condvar,
}

struct Dispatch {
    next: usize,
    free: usize,
}

impl Budget<'_> {
    fn take(&self) -> Option<(&Job, Slots<'_>, Option<Slots<'_>>)> {
        let mut dispatch = self.dispatch.lock().expect("dispatch lock poisoned");
        while dispatch.free == 0 && dispatch.next < self.order.len() {
            dispatch = self
                .released
                .wait(dispatch)
                .expect("dispatch lock poisoned");
        }
        let job = self.order.get(dispatch.next)?;
        let frontend = (dispatch.next == 0 && self.reserve_frontend).then(|| self.slots(1));
        dispatch.next += 1;
        dispatch.free -= 1 + usize::from(frontend.is_some());
        Some((job, self.slots(1), frontend))
    }

    // Each queued input has first claim on one slot. A running input can
    // borrow surplus slots for its current stage using the existing stage
    // workers. It releases them before starting the next stage. A borrower
    // never waits for another input to finish or starts another input runner.
    fn lend(&self, requested: NonZeroUsize) -> Slots<'_> {
        let mut dispatch = self.dispatch.lock().expect("dispatch lock poisoned");
        let queued = self.order.len() - dispatch.next;
        let count = dispatch
            .free
            .saturating_sub(queued)
            .min(requested.get() - 1);
        dispatch.free -= count;
        self.slots(count)
    }

    fn slots(&self, count: usize) -> Slots<'_> {
        Slots {
            dispatch: &self.dispatch,
            released: &self.released,
            count,
        }
    }
}

struct Slots<'a> {
    dispatch: &'a Mutex<Dispatch>,
    released: &'a Condvar,
    count: usize,
}

impl Slots<'_> {
    fn workers(&self) -> NonZeroUsize {
        NonZeroUsize::new(self.count + 1).expect("includes the input worker")
    }
}

impl Drop for Slots<'_> {
    fn drop(&mut self) {
        if self.count != 0 {
            let mut dispatch = self.dispatch.lock().expect("dispatch lock poisoned");
            if dispatch.free == 0 {
                self.released.notify_one();
            }
            dispatch.free += self.count;
        }
    }
}
