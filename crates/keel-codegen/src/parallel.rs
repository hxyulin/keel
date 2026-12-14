//! Native function codegen on caller-started worker threads, with output
//! handed to the caller in module order.
use crate::emission::{self, Sink};
use crate::{
    CodegenError, CodegenPipeline, InstructionSelector, Request as SerialRequest,
    regalloc::RegisterAllocator,
};
use std::{
    collections::VecDeque,
    num::NonZeroUsize,
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
    },
};

/// One worker, borrowing the prepared module while it compiles functions.
pub struct Job<'job>(Box<dyn FnOnce() + Send + 'job>);

impl<'job> Job<'job> {
    fn new(work: impl FnOnce() + Send + 'job) -> Self {
        Self(Box::new(work))
    }

    /// Run this worker until no functions are left.
    pub fn run(self) {
        (self.0)();
    }
}

impl std::fmt::Debug for Job<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Job { .. }")
    }
}

/// Parallel-safe selection and allocation, without narrowing the serial traits.
#[derive(Clone, Copy)]
pub struct Pipeline<'a> {
    /// The same selector policy used for every function and module validation.
    pub selector: &'a (dyn InstructionSelector + Sync),
    /// The same allocation policy used for every function.
    pub allocator: &'a (dyn RegisterAllocator + Sync),
}
impl std::fmt::Debug for Pipeline<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.serial().fmt(f)
    }
}
impl<'a> Pipeline<'a> {
    fn serial(self) -> CodegenPipeline<'a> {
        CodegenPipeline {
            selector: self.selector,
            allocator: self.allocator,
        }
    }
}

pub(crate) struct Execution<'exec, 'a> {
    pipeline: Pipeline<'a>,
    spawn: &'exec dyn Fn(Job<'a>),
    borrow: Option<&'exec dyn Fn(usize) -> usize>,
    workers: NonZeroUsize,
    budget: NonZeroUsize,
    /// What a worker makes of its function's program for
    /// [`program_chunks_mapped`] while the calling thread is behind.
    pub(crate) map: Option<Map<'a>>,
    /// Finished functions that the calling thread has not taken yet.
    backlog: Arc<AtomicUsize>,
}

impl Execution<'_, '_> {
    /// The view a worker has of how far the calling thread is behind.
    pub(crate) fn lag(&self) -> Lag {
        Lag {
            backlog: Arc::clone(&self.backlog),
            workers: self.workers.get(),
        }
    }
}

pub(crate) struct Lag {
    backlog: Arc<AtomicUsize>,
    workers: usize,
}

impl Lag {
    /// Whether more finished functions wait for the calling thread than
    /// the workers finish out of order. The calling thread then decides
    /// the wall time, and a worker does better to take over its work.
    pub(crate) fn behind(&self) -> bool {
        self.backlog.load(Ordering::Relaxed) > self.workers
    }
}

type Map<'a> = Arc<dyn Fn(keel_asm_ir::Program) -> emission::Mapped + Send + Sync + 'a>;

/// Immutable policies and the worker count and budget for a whole module.
#[derive(Clone, Copy, Debug)]
pub struct Options<'a> {
    /// Native target to validate before any job runs.
    pub target: crate::Target,
    /// Shared thread-safe selection and allocation policies.
    pub pipeline: Pipeline<'a>,
    /// Ordinary emission policies, identical to the serial request.
    pub emission: crate::EmissionOptions,
    /// Optional target register subsets, as in the serial request.
    pub pools: Option<&'a crate::Pools<'a>>,
    /// Worker jobs to start, at most one per function.
    pub workers: NonZeroUsize,
    /// Maximum functions compiled ahead of the sink, including those being
    /// compiled. It bounds the memory of finished chunks that wait for a
    /// slow sink. Workers stop at the budget while one large function holds
    /// the sink back, so a budget of a few functions per worker can double
    /// the wall time of a large module. A sink that keeps every chunk in
    /// memory anyway loses nothing with a budget of the function count.
    pub budget: NonZeroUsize,
}

/// Compile one whole module on worker jobs that run beside the calling thread.
///
/// Validation, symbols and Darwin private-call proofs are prepared once. Only
/// function selection, allocation and emission run on workers. No modules are
/// cloned and private calling conventions and linkage are unchanged. The sink
/// runs on the calling thread in module order while the workers compile later
/// functions, so a slow function holds back only the sink, not the workers.
/// At most `budget` functions are compiled ahead of the sink; one very large
/// function can still require unbounded memory. Data, debug metadata,
/// lifecycle records and x86 source validation stay on the calling thread.
/// The first error in source order wins; later results are dropped. Workers
/// may compile past that error, up to the budget. Custom stages must have no
/// externally visible effects whose order matters.
///
/// `spawn` receives `workers` jobs, or one per function if that is fewer. It
/// must start each job without waiting for it, and the caller must join every
/// started job after this returns, before the module is dropped: for example,
/// `spawn` calls [`std::thread::Scope::spawn`] in a scope around this call.
/// Each job compiles functions until none are left or codegen has stopped.
/// Keel creates no threads.
///
/// Active backend-profile capture uses the serial route so TLS observations
/// remain complete, and starts no jobs. Optimizer schedules are unaffected;
/// this API consumes an already optimized, immutable module.
///
/// # Errors
/// Returns the same target, operand and IR validation errors as serial codegen.
/// # Panics
/// Propagates worker panics. Panics if every job is dropped unrun while
/// functions remain.
pub fn program_chunks<'module>(
    module: &'module keel_ir::Module,
    options: Options<'module>,
    spawn: &dyn Fn(Job<'module>),
    sink: &mut dyn FnMut(keel_asm_ir::Program),
) -> Result<(), CodegenError> {
    let execution = (!crate::backend_profile::is_active()).then(|| execution(options, spawn, None));
    emission::chunks(
        module,
        &request(options),
        Sink::Program(sink),
        execution.as_ref(),
    )
}

/// Like [program_chunks], but requests additional workers as functions are
/// emitted. `borrow` grants up to the requested number of extra workers,
/// and the caller keeps those reservations until it joins the jobs.
/// Compiles on the caller while no worker is available.
///
/// # Errors
/// As [program_chunks].
///
/// # Panics
/// As [program_chunks].
pub fn program_chunks_growing<'module>(
    module: &'module keel_ir::Module,
    options: Options<'module>,
    spawn: &dyn Fn(Job<'module>),
    borrow: &dyn Fn(usize) -> usize,
    sink: &mut dyn FnMut(keel_asm_ir::Program),
) -> Result<(), CodegenError> {
    let execution =
        (!crate::backend_profile::is_active()).then(|| execution(options, spawn, Some(borrow)));
    emission::chunks(
        module,
        &request(options),
        Sink::Program(sink),
        execution.as_ref(),
    )
}

/// A chunk from [`program_chunks_mapped`].
#[derive(Debug)]
pub enum Chunk<T> {
    /// A chunk as [`program_chunks`] gives it.
    Program(keel_asm_ir::Program),
    /// What `map` made of one function's program on the worker that
    /// compiled it.
    Mapped(T),
}

/// Like [program_chunks], but a worker can do the caller's per-chunk work,
/// such as [`keel_asm::EncodedProgram::encode`], on the function it compiled.
///
/// While the calling thread keeps up with the workers, `sink` receives each
/// chunk as a program and does that work itself, beside the workers. With
/// many workers the calling thread falls behind, and its work decides the
/// wall time. On AArch64 a worker therefore calls `map` on its function's
/// program whenever more finished functions wait for the calling thread than
/// there are workers, and `sink` receives the result. Module metadata and
/// data, every chunk on x86-64 (see [assemble_x86]) and every chunk while
/// call outlining holds the module's functions arrive as programs.
///
/// This pays only where the calling thread limits the wall time. Finished
/// functions also wait while one large function holds the calling thread
/// back, and a worker that maps then spends time the calling thread had to
/// spare. On two modules of 3,780 and 11,129 functions, with encoding as
/// `map`, code generation took up to 7% longer than [program_chunks] with 2
/// to 11 workers and 6% to 17% less with 17. Use [program_chunks] for a
/// small worker count.
///
/// The chunks are in module order, and their programs joined are the program
/// of [`crate::Request::program`], so `sink` must treat a mapped chunk as it
/// would treat that chunk's program. A mapped function is a chunk of its own:
/// chunk boundaries can differ from [program_chunks] and from run to run. A
/// `borrow` grants extra workers as in [program_chunks_growing]. The jobs
/// borrow `map`, so it must outlive the scope that joins them.
///
/// # Errors
/// As [program_chunks].
///
/// # Panics
/// As [program_chunks], and propagates a panic of `map`.
pub fn program_chunks_mapped<'module, T: Send + 'static>(
    module: &'module keel_ir::Module,
    options: Options<'module>,
    spawn: &dyn Fn(Job<'module>),
    borrow: Option<&dyn Fn(usize) -> usize>,
    map: &'module (dyn Fn(keel_asm_ir::Program) -> T + Sync),
    sink: &mut dyn FnMut(Chunk<T>),
) -> Result<(), CodegenError> {
    let map: Map<'module> = Arc::new(move |program| Box::new(map(program)));
    let execution = (!crate::backend_profile::is_active()).then(|| Execution {
        map: Some(map),
        ..execution(options, spawn, borrow)
    });
    emission::chunks(
        module,
        &request(options),
        Sink::Mapped(&mut |chunk| {
            sink(match chunk {
                Ok(mapped) => Chunk::Mapped(*mapped.downcast().expect("chunk of the mapped type")),
                Err(program) => Chunk::Program(program),
            });
        }),
        execution.as_ref(),
    )
}

/// Assemble x86-64 function bodies on workers and place them in module order.
///
/// When provided, `borrow` grants extra workers under the same contract as
/// [program_chunks_growing]. Binary includes are resolved on the caller.
///
/// # Errors
/// Returns the target and code generation errors of [program_chunks].
/// Assembly errors are retained in the assembler until finalization.
///
/// # Panics
/// As [program_chunks].
pub fn assemble_x86<'module>(
    module: &'module keel_ir::Module,
    options: Options<'module>,
    spawn: &dyn Fn(Job<'module>),
    borrow: Option<&dyn Fn(usize) -> usize>,
    assembler: keel_asm::x86::ProgramAssembler,
    resolver: Box<crate::x86_64::BinaryInputs>,
) -> Result<keel_asm::x86::ProgramAssembler, CodegenError> {
    if options.target != crate::Target::X86_64LinuxGnu {
        return Err(CodegenError {
            func: "<target>".into(),
            message: "x86 assembly requires x86_64-unknown-linux-gnu".into(),
        });
    }
    let execution =
        (!crate::backend_profile::is_active()).then(|| execution(options, spawn, borrow));
    let stream = Box::new(crate::x86_64::Stream::new(assembler, resolver));
    match emission::compile_with_executor(
        module,
        &request(options),
        true,
        Sink::X86Assembler(stream),
        execution.as_ref(),
    )? {
        emission::Output::X86Assembler(assembler) => Ok(*assembler),
        _ => unreachable!("x86 assembly requested"),
    }
}

/// [`program_chunks`] for assembly text: `sink` receives the same pieces as
/// [`crate::Request::text_chunks`], in order, and they join to the same text.
///
/// # Errors
/// As [`program_chunks`]. Pieces already given to `sink` before an error
/// are not taken back.
/// # Panics
/// As [`program_chunks`].
pub fn text_chunks<'module>(
    module: &'module keel_ir::Module,
    options: Options<'module>,
    spawn: &dyn Fn(Job<'module>),
    sink: &mut dyn FnMut(&str),
) -> Result<(), CodegenError> {
    profiling::scope!("codegen", options.target.triple());
    let execution = (!crate::backend_profile::is_active()).then(|| execution(options, spawn, None));
    emission::chunks(
        module,
        &request(options),
        Sink::Text(sink),
        execution.as_ref(),
    )
}

fn request(options: Options<'_>) -> SerialRequest<'_> {
    let mut request =
        SerialRequest::new(options.target, options.pipeline.serial()).emission(options.emission);
    request.pools = options.pools;
    request
}

fn execution<'exec, 'a>(
    options: Options<'a>,
    spawn: &'exec dyn Fn(Job<'a>),
    borrow: Option<&'exec dyn Fn(usize) -> usize>,
) -> Execution<'exec, 'a> {
    Execution {
        pipeline: options.pipeline,
        spawn,
        borrow,
        workers: options.workers,
        budget: options.budget,
        map: None,
        backlog: Arc::default(),
    }
}

/// Compiles functions `0..count` with `compile` on the workers and hands
/// each result to `consume` on the calling thread, in order. Stops at the
/// first error `consume` returns.
pub(crate) fn ordered<'job, T: Send + 'job>(
    execution: &Execution<'_, 'job>,
    count: usize,
    compile: impl Fn(usize, CodegenPipeline<'_>) -> T + Sync + Send + 'job,
    mut consume: impl FnMut(usize, T) -> Result<(), CodegenError>,
) -> Result<(), CodegenError> {
    let workers = execution.workers.get().min(count);
    let budget = execution.budget.get();
    let window = Arc::new(Window {
        state: Mutex::new(WindowState {
            next: 0,
            base: 0,
            results: VecDeque::new(),
            workers: if execution.borrow.is_some() {
                0
            } else {
                workers
            },
            stop: false,
        }),
        ready: Condvar::new(),
        room: Condvar::new(),
        backlog: Arc::clone(&execution.backlog),
    });
    // Stops the workers however the consumer leaves, including by a panic.
    let _stop = Stop(&window);
    let compile = Arc::new(compile);
    let pipeline = execution.pipeline;
    let spawn = || {
        let window = Arc::clone(&window);
        let compile = Arc::clone(&compile);
        // Dropped with the job, run or not, so the consumer never waits
        // for a worker that will not start.
        let alive = Alive(Arc::clone(&window));
        if execution.borrow.is_some() {
            window.lock().workers += 1;
        }
        (execution.spawn)(Job::new(move || {
            let _alive = alive;
            while let Some(index) = window.claim(count, budget) {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    compile(index, pipeline.serial())
                }));
                window.finish(index, result);
            }
        }));
    };
    let mut started = 0;
    if execution.borrow.is_none() {
        for _ in 0..workers {
            spawn();
        }
        started = workers;
    }
    for index in 0..count {
        if let Some(borrow) = execution.borrow {
            let additional = workers.min(count - index).saturating_sub(started);
            // Poll once per group of functions to keep scheduling out of
            // the sink's hottest loop. The initial poll also covers index 0.
            if additional > 0 && index.is_multiple_of(16) {
                let granted = borrow(additional).min(additional);
                for _ in 0..granted {
                    spawn();
                }
                started += granted;
            }
            if started == 0 {
                let claimed = window.claim(count, budget).expect("work remains");
                window.finish(claimed, Ok(compile(claimed, pipeline.serial())));
            }
        }
        let result = match window.take() {
            Ok(result) => result,
            Err(panic) => std::panic::resume_unwind(panic),
        };
        consume(index, result)?;
    }
    Ok(())
}

/// The functions claimed but not yet consumed.
struct Window<T> {
    state: Mutex<WindowState<T>>,
    /// The consumer waits here for the next result.
    ready: Condvar,
    /// Workers wait here for room in the budget.
    room: Condvar,
    /// Results in the window that are finished.
    backlog: Arc<AtomicUsize>,
}

struct WindowState<T> {
    /// The next function to claim.
    next: usize,
    /// The next function to consume; `results[0]` is its result.
    base: usize,
    results: VecDeque<Option<std::thread::Result<T>>>,
    /// Worker jobs not yet dropped.
    workers: usize,
    stop: bool,
}

impl<T> Window<T> {
    fn lock(&self) -> MutexGuard<'_, WindowState<T>> {
        // Workers catch compile panics, so nothing panics holding the lock.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The next function to compile, once it is within `budget` of the
    /// consumer, or `None` when none are left.
    fn claim(&self, count: usize, budget: usize) -> Option<usize> {
        let mut state = self.lock();
        loop {
            if state.stop || state.next >= count {
                return None;
            }
            if state.next - state.base < budget {
                break;
            }
            state = self.room.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        let index = state.next;
        state.next += 1;
        state.results.push_back(None);
        Some(index)
    }

    fn finish(&self, index: usize, result: std::thread::Result<T>) {
        let mut state = self.lock();
        let slot = index - state.base;
        state.results[slot] = Some(result);
        self.backlog.fetch_add(1, Ordering::Relaxed);
        if slot == 0 {
            self.ready.notify_one();
        }
    }

    /// The next result in order, once it is ready.
    fn take(&self) -> std::thread::Result<T> {
        let mut state = self.lock();
        loop {
            match state.results.front() {
                Some(Some(_)) => break,
                // A claimed function is always finished.
                Some(None) => {}
                None => assert!(state.workers > 0, "every codegen job must run"),
            }
            state = self.ready.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        let result = state
            .results
            .pop_front()
            .flatten()
            .expect("result is ready");
        state.base += 1;
        self.backlog.fetch_sub(1, Ordering::Relaxed);
        self.room.notify_one();
        result
    }
}

struct Alive<T>(Arc<Window<T>>);
impl<T> Drop for Alive<T> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.workers -= 1;
        self.0.ready.notify_one();
    }
}

struct Stop<'w, T>(&'w Window<T>);
impl<T> Drop for Stop<'_, T> {
    fn drop(&mut self) {
        self.0.lock().stop = true;
        self.0.room.notify_all();
    }
}
