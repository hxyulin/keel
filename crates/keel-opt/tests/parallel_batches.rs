//! Large-module batching preserves function order and diagnostic behavior.

use keel_ir::{Function, Module};
use keel_opt::{
    OptimizationContext, OptimizationReport, OptimizeOptions, Pass, Pipeline, VectorTarget,
};
use std::cell::Cell;
use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::sync::{Condvar, Mutex};
use std::thread::{self, ThreadId};
use std::time::Duration;

const FUNCTIONS: usize = 1025;
const DEFAULT_BATCHING: bool = !cfg!(any(
    debug_assertions,
    feature = "profile-with-tracy",
    feature = "verify-each"
));
const FOUR: NonZeroUsize = NonZeroUsize::new(4).unwrap();

fn large_module() -> Module {
    let mut source = String::new();
    for index in 0..FUNCTIONS {
        use std::fmt::Write;
        writeln!(
            source,
            "func @f{index}(i64) -> i64 {{\nblock0(v0: i64):\n v1 = iconst.i64 0\n v2 = iadd v0, v1\n return v2\n}}"
        )
        .unwrap();
    }
    keel_ir::parse(&source).unwrap()
}

#[test]
fn preserves_function_results_across_module_pass_barriers() {
    let mut serial = large_module();
    let module = serial.clone();
    let passes = [
        "const-fold",
        "instcombine",
        "dce",
        "instcombine",
        "compact-unused-functions",
        "canonicalize",
        "gvn",
        "dce",
    ];
    let options = OptimizeOptions {
        disabled: vec!["const-fold".into()],
        ..Default::default()
    };
    Pipeline::named(&passes)
        .unwrap()
        .options(options.clone())
        .run(&mut serial)
        .unwrap();
    let serial = serial.to_string();
    // Two workers split the queue, five do not divide it evenly, and 64
    // exceed the limit and leave shards of a few functions.
    for workers in [2, 4, 5, 64] {
        let mut parallel = module.clone();
        Pipeline::named(&passes)
            .unwrap()
            .options(options.clone())
            .workers(NonZeroUsize::new(workers).unwrap())
            .run(&mut parallel)
            .unwrap();
        keel_ir::verify_module(&parallel).unwrap();
        assert_eq!(serial, parallel.to_string(), "{workers} workers");
    }
}

#[test]
fn batched_load_reuse_matches_serial_with_cross_block_facts() {
    use std::fmt::Write;

    let mut source = String::new();
    for index in 0..FUNCTIONS {
        writeln!(
            source,
            "func @read{index}(ptr) -> i64 {{\nblock0(v0: ptr):\n v1 = load.i64 v0\n jump block1\nblock1:\n v2 = load.i64 v0\n return v2\n}}"
        ).unwrap();
    }
    let mut serial = keel_ir::parse(&source).unwrap();
    let mut parallel = serial.clone();
    let passes = ["load-reuse", "dce"];
    Pipeline::named(&passes).unwrap().run(&mut serial).unwrap();
    Pipeline::named(&passes)
        .unwrap()
        .workers(FOUR)
        .run(&mut parallel)
        .unwrap();
    keel_ir::verify_module(&parallel).unwrap();
    let optimized = parallel.to_string();
    assert_eq!(optimized.matches("load.i64").count(), FUNCTIONS);
    assert_eq!(serial.to_string(), optimized);
}

#[derive(Default)]
struct RecordThreads {
    threads: Mutex<HashSet<ThreadId>>,
    wait_for_peer: Option<Condvar>,
}

impl Pass for RecordThreads {
    fn name(&self) -> &'static str {
        "record-threads"
    }

    fn description(&self) -> &'static str {
        "record which threads an invocation uses"
    }

    fn run(&self, _: &mut Function, _: &OptimizationContext) -> bool {
        let mut threads = self.threads.lock().unwrap();
        if threads.insert(thread::current().id())
            && let Some(peer) = &self.wait_for_peer
        {
            // With a shared queue, the first worker can drain every shard
            // before a peer starts. Hold its first task until another runs.
            if threads.len() == 1 {
                let (_threads, timeout) = peer
                    .wait_timeout_while(threads, Duration::from_secs(5), |ids| ids.len() == 1)
                    .unwrap();
                assert!(!timeout.timed_out(), "no second worker picked up a shard");
            } else {
                peer.notify_one();
            }
        }
        false
    }

    fn deterministic(&self) -> bool {
        true
    }

    fn parallel_function_pass(&self) -> bool {
        true
    }
}

/// `functions` functions of about `instructions` instructions each.
fn module_of(functions: usize, instructions: usize) -> Module {
    use std::fmt::Write;
    let mut source = String::new();
    for index in 0..functions {
        writeln!(source, "func @g{index}(i64) -> i64 {{\nblock0(v0: i64):").unwrap();
        for value in 1..instructions {
            writeln!(source, " v{value} = iadd v{}, v0", value - 1).unwrap();
        }
        writeln!(source, " return v{}\n}}", instructions - 1).unwrap();
    }
    keel_ir::parse(&source).unwrap()
}

#[test]
fn few_large_functions_share_workers_by_instruction_count() {
    // Each worker needs 4,096 instructions, and a batch 32 functions.
    for (functions, instructions, workers) in
        [(64, 256, 4), (64, 192, 3), (64, 64, 1), (16, 1024, 1)]
    {
        let mut module = module_of(functions, instructions);
        let pass = RecordThreads::default();
        Pipeline::new(&[&pass])
            .options(OptimizeOptions {
                verification: keel_opt::VerificationPolicy::Disabled,
                ..Default::default()
            })
            .workers(FOUR)
            .run(&mut module)
            .unwrap();
        let serial = cfg!(any(debug_assertions, feature = "profile-with-tracy"));
        assert_eq!(
            pass.threads.into_inner().unwrap().len(),
            if serial { 1 } else { workers },
            "{functions} functions of {instructions} instructions"
        );
    }
}

#[test]
fn respects_worker_budget_and_keeps_diagnostics_serial() {
    let mut module = large_module();
    for (verification, report, trace, limit) in [
        (false, false, false, None),
        (true, false, false, None),
        (false, true, false, None),
        (false, false, true, None),
        (false, false, false, Some(2)),
    ] {
        let pass = RecordThreads::default();
        let options = OptimizeOptions {
            verification: if verification {
                keel_opt::VerificationPolicy::Enabled
            } else {
                keel_opt::VerificationPolicy::Disabled
            },
            bisect_limit: limit,
            bisect_verbose: trace,
            ..Default::default()
        };
        let mut observations = OptimizationReport::default();
        let mut trace_bytes = Vec::new();
        let mut pipeline = Pipeline::new(&[&pass]).workers(FOUR).options(options);
        if report {
            pipeline = pipeline.report(&mut observations);
        }
        if trace {
            pipeline = pipeline.trace(&mut trace_bytes);
        }
        pipeline.run(&mut module).unwrap();
        let threads = pass.threads.into_inner().unwrap();
        let expect_parallel = !cfg!(any(debug_assertions, feature = "profile-with-tracy"))
            && !verification
            && !report
            && !trace
            && limit.is_none();
        assert_eq!(threads.len(), if expect_parallel { FOUR.get() } else { 1 });
        assert!(threads.contains(&thread::current().id()));
        if report {
            assert_eq!(observations.invocations.len(), FUNCTIONS);
        }
        if trace {
            let trace = String::from_utf8(trace_bytes).unwrap();
            assert_eq!(trace.lines().count(), FUNCTIONS);
            assert_eq!(trace.lines().next(), Some("bisect: 1 record-threads @f0"));
        }
    }
}

#[test]
fn batches_conditional_cleanup_with_the_parent_scope() {
    use keel_opt::ModuleContext;
    use keel_util::workers::WorkerSlots;
    use std::sync::OnceLock;

    struct Parent;
    impl Pass for Parent {
        fn name(&self) -> &'static str {
            "select-cleanup"
        }
        fn description(&self) -> &'static str {
            "clean up functions whose names end in zero"
        }
        fn run(&self, _: &mut Function, _: &OptimizationContext) -> bool {
            false
        }
        fn run_module(&self, _: &mut Module, _: &mut ModuleContext<'_>) -> Option<bool> {
            Some(true)
        }
        fn enabled_for(&self, function: &Function) -> bool {
            function.name.ends_with('0')
        }
        fn cleanup_passes(&self) -> &'static [&'static dyn Pass] {
            static PASSES: OnceLock<[&dyn Pass; 2]> = OnceLock::new();
            PASSES.get_or_init(|| {
                [
                    keel_opt::find_pass("instcombine").unwrap(),
                    keel_opt::find_pass("dce").unwrap(),
                ]
            })
        }
    }

    let mut serial = large_module();
    let mut parallel = serial.clone();
    let borrows = Cell::new(0);
    let borrow = |requested| {
        borrows.set(borrows.get() + 1);
        WorkerSlots::new(requested, || {})
    };
    let passes: &[&dyn Pass] = &[&Parent];
    Pipeline::new(passes).run(&mut serial).unwrap();
    Pipeline::new(passes)
        .workers(FOUR)
        .run_with_schedule(&mut parallel, &borrow)
        .unwrap();

    assert_eq!(borrows.get(), usize::from(DEFAULT_BATCHING));
    for function in &parallel.functions {
        assert_eq!(
            function.to_string().contains("iadd"),
            !function.name.ends_with('0')
        );
    }
    assert_eq!(parallel.to_string(), serial.to_string());
}

#[test]
fn borrows_fresh_workers_after_a_module_pass() {
    use keel_util::workers::WorkerSlots;

    let mut module = large_module();
    let first = RecordThreads::default();
    let second = RecordThreads {
        wait_for_peer: DEFAULT_BATCHING.then(Condvar::new),
        ..RecordThreads::default()
    };
    let barrier = keel_opt::find_pass("compact-unused-functions").unwrap();
    let granted = Cell::new(0);
    let active = Cell::new(false);
    let borrow = |max| {
        assert!(!active.replace(true));
        let count = granted.replace(max);
        WorkerSlots::new(count, || active.set(false))
    };
    Pipeline::new(&[&first, barrier, &second])
        .workers(FOUR)
        .run_with_schedule(&mut module, &borrow)
        .unwrap();
    assert!(!active.get());
    assert_eq!(first.threads.into_inner().unwrap().len(), 1);
    if DEFAULT_BATCHING {
        assert_eq!(granted.get(), 3);
        assert!(second.threads.into_inner().unwrap().len() > 1);
    } else {
        assert_eq!(granted.get(), 0);
        assert_eq!(second.threads.into_inner().unwrap().len(), 1);
    }
}

#[test]
fn batches_x86_modules_with_uniform_target_policy() {
    let mut module = large_module();
    let context = VectorTarget::X86Sse2.into();
    for no_sse in [false, true] {
        module.functions[0].attrs.x86_no_sse = no_sse;
        let pass = RecordThreads::default();
        Pipeline::new(&[&pass])
            .context(context)
            .workers(FOUR)
            .run(&mut module)
            .unwrap();
        let expect_parallel = DEFAULT_BATCHING && !no_sse;
        let threads = pass.threads.into_inner().unwrap();
        assert_eq!(threads.len(), if expect_parallel { FOUR.get() } else { 1 });
    }
}
