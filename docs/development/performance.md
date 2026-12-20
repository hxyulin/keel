# Performance changes

This guide says which measurement decides a change, what result accepts it,
and what the commit records. The commands are documented in the
[suite guide](../../suite/README.md).

## Gate order

Apply the first gate that fits the change. A later gate does not replace an
earlier one.

1. **No intended change to generated code.** Refactors, cleanups and
   compile-time work must leave the suite's generated code unchanged. Build
   the base and changed compilers and run
   `cargo suite codegen-diff --baseline <base keel> --candidate <keel> --expect-identical`.
   It compiles every suite translation unit for AArch64 and x86-64 in the
   `keel` and `keel-O` configurations and compares assembly bytes.
   For changes that touch native object emission, compile the same inputs with
   `--emit-object` and compare the object bytes separately. Identical output
   needs no runtime measurement. Add a crate test when the corpus does not
   reach the code.
2. **Compile time.** Measure retired compiler instructions and peak resident
   memory on the same corpus, with output still identical.
   `codegen-diff --icount` sums retired instructions per target and
   configuration. It does not record memory: measure peak RSS for the largest
   translation units with `/usr/bin/time -l` on macOS or `/usr/bin/time -v` on
   Linux. Retired instructions vary little between runs, but repeat the run
   before reading a difference under one percent. Wall time on a shared machine
   does not decide a compile-time change.
   A change that adds parallelism is the exception: it trades instructions for
   elapsed time, so wall time decides it. Take medians of interleaved runs on a
   quiet machine and state the added instructions and memory in the commit.
   Time built compiler binaries directly. Shell wrappers and `env` startup
   contribute their own retired instructions. Wrappers can select prototype
   options for output and application-runtime comparisons, but those counts
   do not measure the production compiler's work.
3. **Runtime.** Changes to generated code are decided by
   [`cargo suite ab`](../../suite/README.md#timing-two-compilers) on the
   application benchmarks, under the acceptance rule below.
   `suite/asm/sequence_bench` only screens candidates: it ranks x86
   instruction sequences in a loop and cannot accept or reject a compiler
   change. A sequence that wins there can still lose in an application,
   through code size, alignment or register pressure.

Before timing, check that the change reaches the workloads.
[`cargo suite codegen-diff`](../../suite/README.md#comparing-generated-code)
lists the functions whose code changed, and
[`cargo suite stats`](../../suite/README.md#pass-and-backend-statistics) shows
which optimizer passes change which functions, and the backend's spill,
reload and move counts. A change that touches no hot
function will measure as neutral. To measure one
[cover](../compiler/design.md#covers), use the same binary on both sides:
`--candidate-isel all,-<cover>` on `codegen-diff` and `ab` drops that cover
from the candidate, and the `ab` trailer records it. Batch changes that are each expected to
stay inside the control spread and measure them together.

## Acceptance rule

The acceptance hosts are an AMD Zen 5 x86-64 Linux desktop and an Apple M5 Max.
The metric is cycles. On Linux `cargo suite ab` counts user-mode cycles
(`cycles:u`) with `perf stat`. On macOS `/usr/bin/time -l` counts the whole
process, user and kernel. The trailer's protocol line names the metric used.

Run `cargo suite ab` on each acceptance host whose target's generated code
changes. Use at least the default four placements. On Linux, pin the benchmark
and the controller to separate idle CPUs with `--cpu` and `--controller-cpu`.
Each run gives one of three verdicts:

- **Neutral:** the cycles geomean over workloads is inside the
  identical-control spread. The control is a copy of the baseline image, timed
  in the same blocks. A speedup smaller than 0.5% is also neutral, even when
  it is outside the spread. A larger speedup must exceed the spread to count
  as accepted.
- **Reject:** one workload is more than 1.5% slower at every placement, and its
  smallest slowdown is larger than its control's largest deviation. A geomean
  slowdown outside the control spread is also a reject.
- **Accept:** the geomean is -0.5% or better and no workload is rejected.

A runtime change lands when at least one host accepts it and no host rejects
it. When every host is neutral, accept a change that reduces the instruction
count. State how many instructions it saves and whether the count measures
generated code or instructions executed. Neutral changes may also land for
smaller output or simpler code. Record the measured benefit in the commit
and describe runtime as neutral.

### Size preset

`-Os` prioritizes smaller generated code, with Clang `-Os` as the comparison
target. Measure native text bytes across the application corpus and run the
same correctness checks and placement-based runtime protocol. A measured code
size reduction may land despite a runtime rejection under the rule above;
there is no fixed slowdown veto for this preset.

Report the code size change, cycles geomean and worst workload with its
placement range. Preserve the tool's original runtime verdict and trailers;
state in the commit body that the change is retained for Size and describe
its runtime cost. Do not present a size-policy decision as a runtime speedup.
Other presets, including `-O2`, retain the runtime acceptance rule above.
Compiler-time gains still require instruction-count and RSS measurements.

`cargo suite ab-report <report.json>` re-evaluates a saved report with the
current rule and prints its original verdict and a current verdict/trailer.
It does not retime workloads or change the input file. Keep the original
measurements and identify a policy re-evaluation in the commit body.

`cargo suite ab` prints the verdict and saves the plan, raw runs and report
under `target/keel-suite/ab/runs/`. Those files stay out of Git; the commit
trailer is the record.

## Commit trailer

The body of a runtime `perf` commit ends with the trailer block that
`cargo suite ab` prints, one block for each host that ran, before any
`Co-Authored-By` lines. For example, the rerun of an x86 integer-idiom change:

```text
AB-Baseline: f4b924a1ef
AB-Candidate: 8a50764d2b
AB-Host: AMD Ryzen 9 9950X3D 16-Core Processor, Linux 7.3.0-5-cachyos
AB-Protocol: keel-O, 15 workloads, 4 placements x 3 rounds, ABBA with an identical-image control, cycles:u
AB-Result: geomean +0.07%, control spread ±0.31%, worst quickjs/fib +0.51% (placements +0.01% to +0.96%)
AB-Verdict: neutral
```

| Key | Content |
| --- | --- |
| `AB-Baseline`, `AB-Candidate` | The revision or binary on each side |
| `AB-Host` | CPU model and operating system |
| `AB-Protocol` | Configuration, workload count, placements and rounds, the controls for layout (padded and page-shifted placements, stack shift), metric |
| `AB-Result` | Cycles geomean, control spread and the slowest workload with its placement range |
| `AB-Verdict` | `accept`, `neutral` or `reject` |

A rejected experiment records its result the same way. The tip commit of the
experiment branch carries the trailer with `AB-Verdict: reject` and a sentence
on what was tried.

A compile-time `perf` commit has no trailer. Its body states the codegen-diff
result (identical assembly) and the change in retired instructions and peak
RSS.

## Profile a Rust function

[The function profiler](../../tools/function_profile/run.py) builds an isolated
release binary in `target/function-profile/`. For example, run the
[mixed JSON fixture](../../tools/function_profile/mixed.rs) from the Keel root
with the dependency already in Cargo's local cache.

```sh
python3 tools/function_profile/run.py serde_json::to_string \
  tools/function_profile/mixed.rs --dep 'serde_json="=1.0.154"' --trace
```

Add `--flux /path/to/flux` to build the same harness with Flux. Both builds
work offline and use aborting panics. Flux uses Cargo to generate the lockfile.
With no tracing options the tool runs native timing alone. Use `--json` to keep all nine samples,
instruction addresses and the five sites with the most misses per event.

Give the runner a Rust path callable as `fn(&Input) -> Output`. The fixture
defines those two types, `fn fixture() -> Input` and `fn check(value: &Output)`.
It can define the function itself or wrap a different signature. Supply each
dependency as a separate `--dep` line. Use trusted fixtures and keep stdout
free for timing samples. The harness builds one input, checks two calls, then
times nine batches of `--iterations` calls each. Timing includes the wrapper,
black boxes and dropping each result. The printed binary takes the batch
size as its sole argument.

### Interpret the trace

On Apple Silicon macOS, `--trace` runs the same binary again under PyQBDI via
`uv`. It observes the two checked calls, including callees in the executable.
Fixture setup, checks, result drops, dynamic libraries and other threads are
outside the model. Use small single-threaded fixtures first.

`--focus` implies tracing and selects a symbol within the benchmark. Pass a
mangled name from `nm` or install `rustfilt` for demangled names and unique
suffixes such as `--focus serialize`. The profiler attributes instructions
from that symbol through the instruction before the next text symbol.
Inlined code belongs to its caller. Other instructions still update the model.
Native timing always covers the entire call.

The cold call starts with empty caches and weakly not-taken branch counters.
The repeat call keeps that state and resets the counts. The model uses
virtual addresses and counts each touched line or page separately.

* L1 data uses set-associative LRU with write allocation. Set
  `--cache-bytes`, `--line` and `--ways` to change the geometry.
  `--fill-window N` keeps a requested line pending for the next N recorded
  memory accesses (0 to 512). Zero keeps the original immediate-fill model.
  The clock advances once per memory record, including accesses outside
  `--focus`. A split access checks all its lines at the same step.
* The fully associative LRU data TLB takes `--page` bytes per page and
  `--tlb-entries` translations.
* Conditional branches index `--counters` two-bit saturating counters by
  instruction address. The next PC determines whether control fell through.
  Set `--history-bits` from 0 (default) to 64 to XOR folded global branch
  history into the index.

The model reserves a way when the request starts. Accesses to the same
pending line count as misses and update recency without extending the wait.
The report separates new line requests (`fills`) from those additional
misses (`merged`). Eviction discards the reservation. The check between
calls drains outstanding requests and retains the cached lines.

The trace records access order. It has no cycle timestamps, wrong-path
accesses or hardware prefetches. A fitted window describes one workload
and code layout. It cannot establish the processor's cache latency.
The performance gates above still decide whether to accept a change.

### Calibrate and replay

```sh
python3 tools/function_profile/run.py serde_json::to_string \
  tools/function_profile/mixed.rs --dep 'serde_json="=1.0.154"' \
  --calibrate --save-trace target/mixed.zip
python3 tools/function_profile/run.py --replay target/mixed.zip \
  --counters 65536 --history-bits 32 --cache-bytes 65536 --fill-window 64
```

`--save-trace` also works without calibration. Choose a new file each time.
The archive contains both calls' virtual addresses, access sizes, branch
outcomes, symbols, disassembly, settings and measurements. Keep it local.
The Python driver runs the [Rust replay engine](../../tools/function_profile/src/main.rs)
through Cargo. The first run builds it using its own lockfile and may fetch
dependencies. Replay needs neither the original executable nor Xcode.
It keeps recorded settings unless overridden. Use `--focus` to inspect a
different symbol or `--full-call` to clear a saved filter.

`--calibrate` needs full Xcode with the Instruments CPU Counters template.
It runs three additional native processes, sizing each for about half a
second from the pilot median. It sums main-thread user-mode counters across
cores and divides by the number of calls, including both checked calls.
Each event must cover at least 90% of the timed batches' elapsed time.
`--json` includes the underlying counts, core durations and CPU name.

The error is the repeat prediction minus the hardware count per call.
Hardware includes startup, the harness, result drops and library calls.
It counts speculative L1D load and store misses, speculative data TLB fills
and retired conditional branch mispredictions. Whole-process errors are available only
for the full call. Replaying a calibrated trace reuses the original counters.

The L1D fit uses distances from each line's first request to test zero and
powers of two from 2 through 512 in one pass. The sweep includes the
requested window. With no repeat line requests, there is no L1D fit.
The branch fit tries 4,096 and 65,536 counters with 0, 8, 16, 24 and 32
history bits plus the requested configuration. The report identifies the
smallest absolute error on this input and leaves the selected model unchanged.
Check the suggested settings on a different fixture before relying on them.

## Build the compiler with PGO

Use `llvm-profdata` from the LLVM release reported by `rustc -vV`. Use the same
Rust toolchain, Keel revision, Cargo profile and features for instrumentation,
training and the final build.

This example runs on macOS AArch64. Set `linux_sysroot` to an x86-64 Linux
header root. On x86-64 Linux, supply a macOS SDK via `--aarch64-sysroot`.

```sh
linux_sysroot=/path/to/linux-root
host=$(rustc -vV | sed -n 's/^host: //p')
mkdir -p target
pgo=$(mktemp -d "$PWD/target/keel-pgo.XXXXXX")
mkdir "$pgo/raw"

CARGO_ENCODED_RUSTFLAGS="-Cprofile-generate=$pgo/raw" \
    cargo build --locked --profile dist --target "$host" -p keel
keel="$PWD/target/$host/dist/keel"
LLVM_PROFILE_FILE="$pgo/raw/keel-%8m.profraw" \
    cargo suite codegen-diff -j 4 --baseline "$keel" --candidate "$keel" \
    --x86-64-sysroot "$linux_sysroot" --expect-identical --out "$pgo/train"

llvm-profdata merge -o "$pgo/keel.profdata" "$pgo/raw/"*.profraw
CARGO_ENCODED_RUSTFLAGS="-Cprofile-use=$pgo/keel.profdata" \
    cargo build --locked --profile dist --target "$host" -p keel
```

The suite compiles each translation unit at `-O0` and `-O` for both targets.
It runs the instrumented binary on both sides to collect the profile. To
hold out SQLite, repeat with a fresh profile directory and append
`lua lz4 quickjs yyjson zstd` to the training command. Compare the final binary
with a plain release build using the generated-code gate above. Keep the
profile data under `target/`.
