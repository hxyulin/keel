# Performance checkpoint, December 6, 2026

Keel revision `937fc14a` was built in release mode. The
[chart data](checkpoint-20261206.json) records the samples, correctness
checksums, artifact hashes and tool versions. The macOS runs used revision
`9c350fe2`, which changes only documentation.

## Application runtime

Keel `-O` and Clang `-O2` built the same pinned C suites with their own
preprocessors. Both configurations passed the suite checks. Each workload
ran once as a warmup and then in seven rotated rounds. Each round included
an identical copy of the Clang image as a control. Timings cover the whole
process, including startup. Ratios are medians of paired wall times.
Linux ran on one pinned CPU of an Intel Core i7-1360P with Ubuntu Clang 18.1.3.
macOS ran on an Apple M5 Max with Apple Clang 21.0.0.

| Application | Apple M5 Max | Intel Core i7-1360P Linux |
| --- | ---: | ---: |
| Lua | 1.15× | 1.11× |
| SQLite | 1.18× | 1.18× |
| LZ4 | 1.06× | 1.08× |
| yyjson | 1.07× | 1.11× |
| QuickJS | 1.10× | 1.17× |
| Zstd | 1.00× | 1.07× |
| Overall | **1.09×** | **1.12×** |

Each application is the geometric mean of its workloads. The overall result
weights each application equally. QuickJS string is the widest individual
gap at 1.20× and 1.22×. Zstd decompression took 0.93× and 0.96× of Clang's
wall time. The largest identical-control deviations were 1.4% on the M5 Max
and 2.1% on the i7-1360P.

## Compilation and generated kernel code

The C-to-object benchmark uses one translation unit from the bridge's
[kernel fixture](../../crates/keel-cranelift/kernels/kernels.c). It includes
compiler startup, preprocessing, optimization, code generation, assembly and
object writing. The IR-to-object benchmark feeds identical optimized Keel IR
to both backends and sums their in-process stage timers. The backend
measurement excludes IR parsing, IR optimization and file I/O. Keel emits unwind
metadata, and Cranelift runs with unwind generation disabled.

| Stage and configuration | Apple M5 Max | Intel Core i7-1360P Linux |
| --- | ---: | ---: |
| C to object, Keel | 4.75 ms | 4.99 ms |
| C to object, Keel `-O` | 6.56 ms | 7.78 ms |
| C to object, Clang `-O0` | 16.54 ms | 19.47 ms |
| C to object, Clang `-O2` | 41.35 ms | 83.50 ms |
| Optimized Keel IR to object, Keel baseline | 0.571 ms | 1.560 ms |
| Optimized Keel IR to object, Keel full | 0.599 ms | 1.632 ms |
| Optimized Keel IR to object, Cranelift `none` | 1.024 ms | 1.889 ms |
| Optimized Keel IR to object, Cranelift `speed` | 1.404 ms | 2.540 ms |

Both hosts used Cranelift 0.136.3, with seven measured rounds following two
warmups. For runtime, the driver interleaves configurations for each of 21
kernels, checks their checksums, and measures time within the driver. On the
same optimized Keel IR, Keel took **0.93×** Cranelift `speed` time on both
hosts by equally weighted geometric mean. The ratios ranged from 0.28× for
dispatch to 1.44× for matmul on Linux, and from 0.31× to 1.22× for the same
kernels on macOS. The C-to-object Clang builds also ran the kernels as a
same-source LLVM comparison. Against Clang `-O2` the kernel geomeans were
1.00× on macOS and 1.09× on Linux. The [LLVM IR exporter](../../crates/keel-llvm/README.md#explicit-limitations)
cannot translate the full kernel set. The [Cranelift bridge](../../crates/keel-cranelift/README.md)
compares the generated kernels.

## Assembly and linking

The Mach-O sample assembles two identical pieces of Clang-generated text
and separately links the same pair of objects into an ad-hoc signed
executable. The ELF sample links two Clang PIC objects with the same glibc
startup objects, DSO and interpreter into a dynamically linked non-PIE
executable. The Linux sample runs on one pinned CPU. Each linker output
passed 48 independent checks across 12 kernels and four input lengths.

| Sample | Keel | Comparators |
| --- | ---: | --- |
| Mach-O assembly | 6.38 ms | Clang integrated assembler 17.83 ms, Clang driver 23.74 ms |
| Mach-O link and signing | 4.55 ms | Apple ld 15.06 ms, Clang driver 22.82 ms |
| ELF link | 2.95 ms | GNU ld.bfd 2.42 at 6.06 ms |

These are medians of seven Mach-O and eleven ELF rounds, following two
warmups. The timed commands include process startup and output file writes.
ELF timings cover a small hosted fixture and each tool's default layout and
feature set. LLD was not installed on the Linux host. The separate
[Linux kernel benchmark](linux-kernel.md) still describes the earlier pinned
KVM campaign.

## Earlier measurements

The November 21 checkpoint reported 1.11× Clang wall time on the M5 Max and
1.13× on an AMD Zen 5 Linux host. The x86-64 numbers above come from a
different CPU and an older Clang, so they do not measure the change since then.
Git revision `197661d5` contains the November 21 report and its samples.

## Reproduce

```sh
cargo build --release --locked -p keel -p keel-suite
cargo build --release --locked --manifest-path crates/keel-cranelift/Cargo.toml --bin keel-cranelift-bench
cargo suite test -c clang-O2,keel-O
cargo suite run -c clang-O2,keel-O -n 7
python3 suite/integration/compiler-bench/compiler.py --runtime \
  --keel target/release/keel \
  --bench crates/keel-cranelift/target/release/keel-cranelift-bench \
  --out target/compiler-checkpoint
python3 -B suite/linker/run.py --keel target/release/keel --out target/linker-checkpoint
```

On Linux, prefix each timing command with `taskset -c N` using an idle CPU
and use `-j 1` for the pinned suite run. The ELF runner discovers `ld.bfd`,
`ld.lld` and `mold` when installed. For runtime, divide each Keel round by
the corresponding Clang round and take the median. See the
[performance guide](../development/performance.md) for the separate
cycle-based protocol used to accept compiler changes.
