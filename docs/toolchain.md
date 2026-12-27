# Toolchain reference

Commands, flags and library entry points for the Keel toolchain. For a quick
introduction see the [README](../README.md); for internals see the
[design notes](compiler/design.md). WebAssembly output has its own reference:
[Wasm CLI](targets/wasm/README.md).

## Building

```sh
cargo build --locked --release -p keel       # target/release/keel
cargo build --locked --profile dist -p keel  # target/dist/keel
cargo install --locked --profile dist --path crates/keel
```

Use `release` for routine optimized builds. Use `dist` for installed binaries
and distribution builds. It uses ThinLTO and one codegen unit to reduce the
time Keel spends compiling. Match the profile named by a published benchmark
when reproducing its results. The [December 6 checkpoint](benchmarks/checkpoint-20261206.md)
uses `release`.

The `keel` binary uses mimalloc by default, so the build needs a C compiler
for the host. Linux builds select mimalloc v2 to reduce peak memory across
compiler workers. Other hosts use v3. This choice follows the platform
running Keel, regardless of the code generation target. Use
`--no-default-features` to build with the system allocator. The library
crates leave the allocator to their caller.

On Linux, mimalloc can request transparent huge pages. They reduce page
faults but can raise peak memory when workers touch only part of each page.
For memory-constrained builds, use
`cargo build --release --locked -p keel --features mimalloc/no_thp`.
This stops mimalloc from requesting huge pages. Without them, parallel
batches can take longer and small inputs may see no memory savings.

Examples below assume `keel` is on `PATH`; `cargo run -p keel -- <args>` works
too.

## Commands

| Command | Input | Output |
| --- | --- | --- |
| `keel cc` | `.c`, `.i`; several with `-c` or `-flto` | assembly, object (`-c`, `--emit-object`), IR (`--emit-ir`), preprocessed text (`-E`) |
| `keel compile` | `.keel` IR, one or several | assembly or object |
| `keel opt` | `.keel` IR, one or several | optimized IR |
| `keel passes` | | list of optimizer passes |
| `keel asm` | `.s` | object file(s) |
| `keel disasm` | Thumb ELF32, AArch64 or x86-64 Mach-O/ELF | assembly listing |
| `keel emulate` | [Thumb ELF32 executable](targets/thumb/README.md) | breakpoint and register state |
| `keel archive` | `.o` | static archive |
| `keel link` | `.o`, `.a`, `.so` | executable |
| `keel run` | `.c`, `.i`, `.o`, `.a` (arm64 macOS) | runs the program in process |
| `keel asm-metrics` | `.s` | instruction metrics JSON |

Every subcommand that takes `--target` defaults to the host target, like `cc`.
`x86_64-linux-gnu` and `aarch64-linux-gnu` are accepted as aliases. Run `keel`
with no arguments for full usage.

## Compiling C

```sh
keel cc -O hello.c -o hello.s                  # assembly; -g adds debug info
keel cc -O --emit-object hello.c -o hello.o    # object file, no external assembler
keel cc --emit-ir hello.c                      # print Keel IR
keel cc -E -Iinclude -DDEBUG=1 hello.c -o hello.i
keel cc -E -dM hello.c                         # dump the final macro set
keel cc hello.i -o hello.s                     # .i skips preprocessing
keel cc -O -flto --internalize main a.c b.c -o prog.s  # one program
```

Keel has its own preprocessor. It derives predefined macros from the target
ABI, answers feature queries itself and embeds its compiler headers
(`stddef.h`, `stdarg.h`, `stdint.h`, `limits.h`, `float.h`, `stdbool.h`,
`stdalign.h`, `stdnoreturn.h`, `stdatomic.h`). It defines `__KEEL__` along
with GCC/Clang compatibility macros such as `__GNUC__` and `__clang__`.
libc headers (`stdio.h`, `stdlib.h`, ...) come from the target SDK or sysroot.
`-flto` is described under [whole-program compilation](#whole-program-compilation).

| Flag | Meaning |
| --- | --- |
| `-I dir`, `-D name[=value]`, `-U name` | usual meaning; joined or separate |
| `-isystem dir` | add a system header directory |
| `--sysroot dir`, `-isysroot dir` | target SDK or sysroot |
| `-mmacosx-version-min=X` | macOS deployment target; the default is `MACOSX_DEPLOYMENT_TARGET`, then the SDK version, then 11.0 |
| `--target <triple>` | `aarch64-apple-darwin`, `aarch64-unknown-linux-gnu`, `x86_64-unknown-linux-gnu`, `wasm32-unknown-unknown`; default is the host |

Without `--sysroot`, macOS uses `SDKROOT` or the SDK that `xcrun --sdk macosx
--show-sdk-path` prints, as described in [Mach-O linking](linking/macho.md); Linux searches the target multiarch directory and
`/usr/include`. Cross compilation needs a matching sysroot.

## Optimization and code generation

Each stage has its own effort setting:

| Flag | Values | Default | With `-O` |
| --- | --- | --- | --- |
| `--opt-tier` | `none`, `fast`, `basic`, `balanced`, `size`, `full` | `none` | `full` |
| `--isel-tier` | `baseline`, `covers`, `trees`, `full` | `covers` | `full` |
| `--regalloc` | `fast`, `compact`, `bounded`, `full` | `full` | `bounded` |
| `-p` | explicit pass list, e.g. `gvn,dce` | | overrides the IR tier |

- **IR tiers.** `-O0` to `-O3` and `-Os` select None, Fast, Balanced, Full and
  Size; see [optimization levels](compiler/optimization-levels.md). `full` runs
  rounds of inlining, GVN, [small-memory expansion](compiler/optimizer.md#small-memory) and GCM,
  then memory reuse, [stack promotion](compiler/optimizer.md#stack-promote) and bounded loop
  transforms.
- **Instruction selection.** `baseline` runs no optional pass and no
  [cover](compiler/design.md#covers), and is the reference for measuring one;
  `covers` enables the covers; `trees` adds generated tree patterns; `full`
  adds folded operands and register hints. `--isel` takes `all`, `none`, or a
  list of `trees`, `folds`, `hints`, `covers` and cover names on top of
  `baseline`, and `-<term>` turns one off: `--isel all,-x86-mask-test`. The
  last explicit selector wins over `-O`.
- **Register allocation.** Every allocator is a linear scan. `full` keeps
  lifetime holes and register affinities; `fast` uses contiguous intervals.
  `bounded` adds call-free segments that cache repeated spilled reads to `full`,
  and `compact`, the `-Os` default, chooses spill homes for code size.
  A build with the `experimental-regalloc` feature also accepts `local`,
  `split` and `--remat`; see the
  [allocator tiers](compiler/design.md#register-allocation).
- **Frame pointers.** On x86-64 Linux, `-O2` and `-O3` omit frame pointers
  in [eligible fixed frames](targets/x86_64/codegen.md#frames). For C,
  `-fno-omit-frame-pointer` requires the frame pointer. A later
  `-fomit-frame-pointer` restores the selected preset's policy.
- **CPU.** `--tune apple-m5` enables Apple M5 scheduling choices (with tree
  selection) without enabling ISA features. On x86-64, `--cpu-level
  v1|v2|v3` sets the ISA level (default `v1`) and `--target-features`
  enables extras such as AES-NI and PCLMULQDQ.

```sh
keel compile --opt-tier basic --isel-tier trees --regalloc fast input.keel -o out.s
keel cc -O --tune apple-m5 hello.c -o hello.s
keel opt -p instcombine,dce input.keel
```

[Optimizer passes](compiler/optimizer.md#passes) lists the opt-in passes that no tier runs.
`--verify-each` / `--no-verify-each` control IR verification of the C
frontend's output and after every pass. Verification is on by default in debug builds and
with the `verify-each` Cargo feature, and off in release builds. IR text input
is always verified. `--opt-report file.json` writes an
optimization report. `--opt-disable`, `--opt-bisect-limit`,
`--opt-bisect-verbose`, `--print-changed` and `--opt-function` find the pass
invocation behind a regression; see the
[pass manager](compiler/optimizer.md#pass-manager).

`keel compile` and `keel cc` also take `--codegen-report file.json`. It writes
static backend counts for each function, in compilation order: `spill_stores`,
`reloads`, `register_moves`, `rematerialized_constants` and
`rematerialized_stack_addresses`, plus module totals under `counters`. They
count emitted instructions, not executions. On x86-64, an instruction that
reads or writes a spilled value in place as a memory operand is not counted.
The `covers` object counts, per function and for the module, the roots that
each [cover](compiler/design.md#covers) claimed, listing only covers that fired.
Neither report flag overwrites an existing file, and they need different paths.

```sh
keel cc -O --codegen-report spills.json --emit-object input.c -o input.o
```

`keel compile` and `keel cc` generate code for several functions at once.
The default uses one thread per available core, at most one per 250 IR
instructions and at most six. Modules below 8,192 IR instructions use at most
four threads.
`--codegen-threads n` sets the count, and
`--codegen-threads 1` compiles one function at a time. The object or assembly
is the same for every count. `--codegen-report` always uses one thread.
Assembly is written to the output as each function is finished, not held
whole in memory, and the file at `-o` is replaced only once all of it is
written.

`keel cc --frontend-threads n` sets the worker budget for preprocessing and for
native C function validation and lowering. The default is up to four available
workers. With two or more, eligible raw C inputs preprocess on one worker
while the main thread lexes and parses. Set the count to one for a serial
frontend. See the [C frontend guide](frontends/c/README.md#preprocessing) for
the input cutoff and text-only modes.

### Sharing GNU make's worker limit

On Linux and macOS, Keel reads GNU make's jobserver from `MAKEFLAGS`.
The compiler gets one job for its calling thread and tries to take a token
for each extra worker. When fewer tokens are available, the stage starts
with fewer workers. Keel returns tokens when the compiler joins the workers.
`-j`, `--frontend-threads`, `--opt-threads` and `--codegen-threads` still
set upper bounds. Set `KEEL_IGNORE_JOBSERVER=1` to use the standalone
worker counts.

Keel accepts named FIFOs and inherited jobserver pipe descriptors. For
inherited pipes, prefix the make recipe with `+` so make passes the
descriptors. When make supplies invalid or closed descriptors, Keel uses
its standalone worker counts. On macOS, a legacy blocking pipe limits
Keel to one worker. GNU make 4.4's default FIFO supports borrowing tokens
on both systems. When make explicitly reports `-j1`, Keel uses one worker.

### Compiling independent objects

`keel cc -c -j 4 src/a.c src/b.c` writes `a.o` and `b.o` in the current
directory. Arguments apply to every input. With several inputs, Keel rejects
`-o`, duplicate output names and inputs other than `.c` and `.i`. Each object
matches the bytes produced by a separate invocation with the same compilation
flags. Keel prints each input's diagnostics together in command-line order.
It compiles the remaining inputs after a failure, exits with a nonzero
status, and replaces each object only after writing it in full.

`-j N` sets the process-wide worker budget for independent object compilation.
A batch defaults to the number of available CPUs and starts larger sources
first. By default, about two thirds of the budget run inputs and the rest
are available to their stages. An explicit budget can all go to inputs
under 64 KiB, which run their stages serially. An unoptimized batch with
multiple inputs of at least 1 MiB uses about half its budget for input
workers.

Larger inputs request extra workers for preprocessing, validation, body
lowering, each eligible optimizer batch and during native code generation.
These requests use the available slots immediately. Finishing stages return
their slots after joining their workers. Input workers return their slots
after they finish and are joined. The budget includes the driver and every
worker, including threads waiting for a stage or for ordered output.

The stage flags cap each eligible stage. Without overrides, batch code
generation uses up to eight helpers. A batch with at most one input per
four slots and no input of at least 1 MiB limits code generation to four
helpers and optimization to two workers. If only one source in the batch
is at least 1 MiB, it can use up to four frontend helpers. Other inputs
of at least 64 KiB use up to two. `-j 1` runs all stages serially.
Single-input invocations without `-j` use their usual stage defaults.

For raw C inputs, `-MMD` writes one `.d` file per object with its
non-system dependencies. `-save-temps=obj` keeps each input's `.i` and `.s`
beside its object. Keel rejects `-MD`, `-MF` and `-MT`. The explicit
`-Wp,-MMD,FILE` form requires one input. Separate assembly, preprocessing,
IR, Wasm and report outputs are unsupported in a batch. `--reuse-header-lexing`
is available on the whole-program path below.

### Profile-guided layout

`keel cc` and `keel compile` support `-fprofile-generate[=dir]` and
`-fprofile-use=file` for hosted arm64 Darwin and x86-64 Linux programs.
An instrumented program writes uniquely named shards when it exits normally.
Create the output directory before running it. The default is the program's
working directory.

```sh
mkdir -p profiles
keel cc -O3 -fprofile-generate=profiles -c app.c -o app.o
keel link app.o -o app
./app
keel profile merge -o app.profile profiles/keel-*
keel cc -O3 -fprofile-use=app.profile -c app.c -o app.o
keel link app.o -o app
```

Use the same compiler settings and source paths for training and use. Merge
shards from several runs to train on several inputs. Keel uses matching
function profiles to place fallthrough blocks. It warns once if a named
function's recorded control flow differs from the current build and uses
the ordinary layout for that function. See the
[compiler design](compiler/design.md#profile-guided-block-layout).

### Whole-program compilation

`keel cc -flto` takes several C files, compiles each to unoptimized IR, and
merges them into one module before it optimizes, the way a linker combines
objects. `--internalize main` then makes every other global definition local,
so the inliner, the module cleanup passes and
[internal fast calls](compiler/optimizer.md#internal-fast-calls) see the whole
program. The result is one assembly, object or IR file, linked as usual:

```sh
keel cc -O -flto --internalize main --emit-object a.c b.c -o prog.o
clang prog.o -o prog
```

Without `--internalize`, every global definition stays global, so objects
compiled separately can still use them. `-flto` does not preprocess only and
does not emit Wasm. `keel compile` merges several IR inputs the same way, and
`keel opt` merges them and writes the optimized IR:

```sh
keel cc --opt-tier none --emit-ir a.c -o a.keel
keel cc --opt-tier none --emit-ir b.c -o b.keel
keel compile -O --internalize main a.keel b.keel --emit-object -o prog.o
keel opt --internalize main a.keel b.keel -o prog.keel
```

Merging resolves symbols as a static link does:

- A strong definition replaces weak ones, the first of several weak ones wins,
  and two strong definitions are an error.
- A data definition replaces declarations of the same name.
- A local symbol whose name another input also uses is renamed `name.N`, where
  N is the input's position from 0.
- Declarations of names that some input defines are dropped.

`--internalize` keeps the listed names global, as well as names that appear in
module or inline assembly text, constructors, destructors, and `used` or
`retain` functions. Weak definitions it makes local become strong, since
nothing else can replace them.

The merged module gets the sum of the inputs'
[inlining allowances](compiler/optimizer.md#inlining), so merging never leaves
the inliner less room than compiling the inputs separately.

Inputs with debug info are rejected. Renaming a local is also rejected when
assembly text in its own input contains the name.

#### Optimizing the program in units

`-flto-partition=balanced` optimizes the merged program in up to 8 units side
by side, for a shorter build. `-flto-partition=none` is the default and
optimizes it whole. Both names come from GCC. `keel cc` needs `-flto` with it;
`keel compile` and `keel opt` accept it for one or several IR inputs.

```sh
keel cc -O -flto -flto-partition=balanced --internalize main -c a.c b.c -o prog.o
```

The command still writes one file with the same global symbols. Keel deletes
the private functions that every caller inlined or copied, so the size does not
depend on `--gc-sections`, `-dead_strip` or how the object is linked. The code
differs from the whole build:

- Units inline each other's functions up to 96 IR instructions. A private
  function of at most 16 instructions can appear in several units. Such a copy
  is named `name.N`.
- Passes that change the signature of a private function skip those with
  callers in another unit.
- The C frontend emits functions in the order of their definitions.
- `--internalize` and symbol interposition mean the same as without units. A
  public function that another image may replace is not inlined.

The output does not depend on the number of threads, the directory of the
inputs or earlier builds. It can depend on the inputs' file names.

Keel optimizes the program whole when it cannot split it: without optimization
passes, with debug info in the input, or when assembly builds symbol names out
of macro arguments. `--opt-report`, `--opt-bisect-limit`,
`--opt-bisect-verbose` and `--print-changed` describe a single pipeline and are
rejected. The [design](compiler/design.md#units-of-a-merged-program) explains
how units are chosen.

## Targets

**macOS arm64** is the primary target: Mach-O objects, the native linker and
debug info (DWARF, LLDB-tested) are all supported.

**AArch64 Linux** (`--target aarch64-unknown-linux-gnu`) supports AAPCS64,
variadics, atomics, TLS and DWARF, with ELF objects and archives. See
[ARM Linux](targets/aarch64/README.md) for container setup.

**x86-64 Linux** (`--target x86_64-unknown-linux-gnu`) implements the System V
ABI. Pick an explicit `--cpu-level` for deployment. The x86 backend rejects
exception handling. See [userspace ISA status](targets/README.md).

```sh
keel cc --target x86_64-unknown-linux-gnu --cpu-level v2 --emit-object hello.c -o hello.o
clang hello.o -o hello          # or: keel link --system hello.o -o hello
```

**Bare-metal Thumb** (`--target thumbv7em-none-eabi`) accepts freestanding
integer C and unified assembly. Compile each file separately and supply a
Thumb entry point. The [Thumb guide](targets/thumb/README.md) shows how to
link the objects, inspect the ELF and run it with `keel emulate`.

## Assembler

```sh
keel asm --target aarch64-apple-darwin crates/keel-asm/examples/return42.s -o return42.o
keel asm --target aarch64-apple-darwin --cpu apple-m5 one.s two.s --out-dir build/   # batch
keel asm --target x86_64-unknown-linux-gnu input.s -o input.o
keel asm --target x86_64-unknown-linux-gnu --x86-syntax att input.s -o input.o
```

The AArch64 assembler is generated from Arm's machine-readable ISA data and
emits Mach-O or ELF. It covers the integer, floating-point, NEON, LSE atomic
and load/store instructions the compiler uses, plus selected SVE/SME forms
(`--cpu apple-m5` enables M5 extensions). It supports data and TLS sections,
CFI and compact unwind, DWARF line tables, exception tables, `.macro`, `.rept`
and `.if`. Unsupported syntax is an error; this is a subset, not a GNU `as`
replacement. Details: [AArch64 assembler](targets/aarch64/assembler.md),
[x86 assembler](targets/x86_64/assembler.md).

`keel cc` and `keel compile` do not go through assembly text: the backend
builds a typed program that the assembler encodes directly.

## Disassembler

```sh
keel disasm input.o
keel disasm executable -o listing.txt
```

The file selects the architecture. The listing includes addresses, original
bytes and symbol labels. Relocations are not applied or symbolized. AArch64
uses `.inst` for unsupported formatting. x86 stops at an unknown instruction
and prints the rest of that section as bytes.

For little-endian Arm ELF32, the CLI decodes Thumb and Thumb-2 in ranges
marked by `$t` mapping symbols. It displays literal pools (`$d`), A32 code
(`$a`), unmarked ranges and truncated instructions as bytes. Keep mapping
symbols when linking firmware. Stripping them removes the distinction between
code and embedded data.

Thumb listings track conditions across IT blocks. Unsupported complete
encodings appear as `.inst.n` or `.inst.w` with their original width. The
disassembler can therefore resume at the next instruction. See the
[API and limits](../crates/keel-disasm/README.md).

## Linking and archives

```sh
keel link hello.o -o hello                            # macOS arm64, uses the SDK
keel link --target x86_64-unknown-linux-gnu start.o lib.a -o program
keel link --system hello.o -o hello                   # delegate to the system driver
keel archive -o libfoo.a foo.o bar.o
```

- The [macOS linker](linking/macho.md) links arm64 executables against the
  SDK's `.tbd` interfaces and ad-hoc signs the output. Supports
  `--dead-strip`, `-l`, `--sysroot`, `--debug-map` and `--dsym`; other options
  need `--system`.
- The [ELF linker](linking/elf.md) links fixed-address executables, optionally
  against shared libraries. For an object that defines `main`, it adds the
  installed C runtime and C library from `--sysroot`, or from the host on Linux.
- [Archives](linking/archives.md) are deterministic and indexed (GNU format
  for ELF, BSD format for Darwin).

## Running in process

`keel run` compiles C as `keel cc` does for an executable, loads the result
into its own process with the [JIT loader](../crates/keel-jit/README.md) and
calls `main`. Arguments, environment, standard streams and the exit status
belong to the program. arm64 macOS only.

```sh
keel run -O hello.c arg1 arg2                 # one file; the rest are arguments
keel run -O a.c b.c x.o libfoo.a -- arg1      # several inputs, then arguments
```

Without `--`, the first `.c`, `.i`, `.o` or `.a` operand is the only input.
Option values such as the file after `-include` do not count as inputs.
Objects and archives are arm64 Mach-O. The loader can extract `main` from
an archive. Other names resolve to the process's system libraries.
For complex division, `keel run` and the native Darwin linker look up
Clang's compiler runtime with `xcrun` and search its division helpers after
explicit inputs. If the runtime is missing, supply the helpers explicitly.
`-l<name>` and `-framework <name>` open further libraries before the program
loads. keel searches `-L` and `-F` directories first, then the SDK's
`usr/lib` and `System/Library/Frameworks`, as `ld` does. Library options go
before the input, because arguments after it belong to the program. To debug
JIT code in lldb, run `settings set plugin.jit-loader.gdb.enable on` first.

## Library API

Each stage is a crate that can be used directly:

```rust,ignore
let target = keel_codegen::Target::Aarch64AppleDarwin;
let program = keel_codegen::compile_program(&module, target)?;
let object = keel_asm::assemble_program_for(target, &program)?;
```

- `keel_c::preprocess` / `keel_c::compile`: C to IR.
- `keel_opt::Pipeline`: run a tier or an explicit pass list with
  `OptimizeOptions`; `optimize` and `run_passes` are shorthands.
- `CodegenPipeline`: plug in an `InstructionSelector` or `RegisterAllocator`.
- `keel_codegen::Request`: one target, pipeline, emission policy and optional
  register pool; `text`, `text_chunks`, `program` and `program_chunks`
  compile with it.
- `keel_codegen::parallel::program_chunks` and `text_chunks`: the `Request`
  methods of those names, with functions compiled on worker threads that the
  caller starts. `program_chunks_mapped` also lets an AArch64 worker run a
  caller's function on the chunk of the function it compiled, while the
  calling thread is behind the workers. With
  `keel_asm::EncodedProgram::encode` as that function, the sink joins such
  a chunk with `ProgramAssembler::push_encoded` and pushes the others.
- `keel_asm::ObjectAssembler::for_target`: incremental objects for any native
  target; `assemble_program_for` and `assemble_source_for` assemble one input.

## Profiling

- Build with `--features profile-with-tracy` and attach
  [Tracy](https://github.com/wolfpld/tracy) to profile passes, selection,
  allocation and lowering. Instrumentation is compiled out otherwise.
- `keel asm-metrics input.s` and
  [`tools/instruction_metrics.py`](../tools/instruction_metrics.py) report
  exact instruction sizes and layout for `aarch64-apple-darwin` or
  `x86_64-unknown-linux-gnu`. The x86 report needs no LLVM tools. Optional modeled costs remain
  AArch64-only; see [instruction metrics](development/testing.md#instruction-metrics).

## Language support

The C frontend targets C11 with common GNU extensions; see
[C frontend](frontends/c/README.md) and [extensions](frontends/c/extensions.md).
The [LLVM IR importer](frontends/llvm.md) and
[Cranelift bridge](../crates/keel-cranelift/README.md) are diagnostic tools,
not alternative production paths.

## Development

See [testing](development/testing.md) for test selection and the test layout.
Commits follow [Conventional Commits](https://www.conventionalcommits.org/),
scoped by area: `feat(ir): ...`, `fix(codegen): ...`, `docs: ...`.
