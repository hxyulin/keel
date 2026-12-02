# WebAssembly

The `keel` driver can emit a complete core WebAssembly 1.0 (MVP) module from one
freestanding C translation unit, or from raw Keel IR that was produced for the
wasm32 storage layout. There is no linker step: the output is a finished `.wasm`
file with one owned memory and the functions you export explicitly.

The [C profile](#freestanding-c-frontend) and the
[`keel-wasm` crate](../../../crates/keel-wasm/README.md) define the accepted
subset, memory semantics and code generation.

## Quick start

Build the driver, then compile:

```sh
cargo build --release -p keel

# C source (or already-preprocessed .i)
target/release/keel cc --target wasm32-unknown-unknown --emit-wasm \
  --export checksum --export local_array input.c -o output.wasm

# Raw wasm32 Keel IR
target/release/keel compile --target wasm32-unknown-unknown --emit-wasm \
  --export entry input.keel -o output.wasm

# Opt-in fixed optimization profile
target/release/keel cc --target wasm32-unknown-unknown --emit-wasm --wasm-opt basic \
  --export checksum input.c -o output.wasm
```

Both `--target wasm32-unknown-unknown` and `--emit-wasm` are required. The output
suffix does not select the format. Wasm flags without the Wasm target or without
`--emit-wasm` are errors, and selecting the Wasm target without `--emit-wasm` is
rejected before any native processing.

## Options

| Option | Meaning |
| --- | --- |
| `--target wasm32-unknown-unknown` | Select the Wasm target (exact triple only) |
| `--emit-wasm` | Emit a complete core `.wasm` module |
| `-o path` | Output file. Required; cannot be `-` (stdout) |
| `--export name` | Export the function `name` under exactly that name. Repeatable |
| `--wasm-opt basic` | Run the fixed basic optimization profile (see below) |
| `--wasm-memory-pages N` | Fixed memory size in 64 KiB pages (default 1, max 65536) |
| `--wasm-data-floor N` | First byte eligible for static data (default 1024, nonzero) |
| `--wasm-stack-bottom N` | Lowest stack byte; static data must end at or below it (default 32768) |
| `--wasm-stack-top N` | Initial stack pointer, within memory (default 65536) |

For C input, `-I dir`, `-isystem dir`, `-D name[=value]` and `-U name` keep their
usual ordered semantics.

Option syntax is strict: `-o`, `--export`, `--wasm-opt` and the numeric flags take
a separate argument (`-opath` and `--flag=value` are rejected). Numeric values are
unsigned decimal u32 only: signs, whitespace, hexadecimal, fractions and overflow
are rejected. Repeating `-o` or a memory flag uses the last value. Repeating
`--wasm-opt basic` is harmless. Extra inputs and a standalone `--` are rejected.

### Exports

`--export name` exports that exact function name, with no renaming or underscore
decoration. There are no implicit function exports, and an empty export list is
accepted. Linear memory is always exported as `memory`. Missing, duplicate or empty
export names, and names that collide with `memory`, are errors. C `export_name`,
`import_module` and `import_name` attributes are rejected rather than silently
ignored.

### Rejected native options

Native optimization, pass and report flags are rejected on the Wasm route:
`-O` (native `-O` means the native Full tier plus instruction-selection presets, so
it is not reused for Wasm), `-O0`, `-p`, `--opt-tier` (including `none`),
`--verify-each`, `--no-verify-each` and `--opt-report`. CPU tuning and features,
register allocation and instruction-selection controls, `-g`, `--emit-object`,
`--emit-ir`, `-E`/`-dM`, an explicit sysroot and Darwin deployment controls are
also rejected before any input is read. A later option cannot cancel an earlier
forbidden one. Import and link flags are not implemented and are rejected. This
route never invokes a linker, including `link --system`.

Native commands and target-free `opt` are unaffected.

## Inputs

**C.** Raw C uses the [freestanding C profile](#freestanding-c-frontend). Files ending in
`.i` are treated as already preprocessed. There is no implicit host include
path, SDK lookup or libc, and `SDKROOT` and Darwin deployment variables are
ignored.

**Raw IR.** IR has no embedded target. `compile --target wasm32-unknown-unknown
--emit-wasm` asserts that you supplied unoptimized IR with wasm32 storage layout;
the driver cannot detect native-layout IR. Target-tagged `KEEL-IR-UNIT` artifacts
(including native ones) are rejected.

Both routes call `keel_wasm::emit_wasm32_runtime_module`, which verifies the module
with the WASM32 layout, checks the whole module against the supported subset, and
validates the generated MVP bytes before any output file is opened.

## Supported subset

- Supported: integer computation up to 64 bits, ordinary control flow, direct calls
  with plain i32/i64 arguments and results, bounded local frames and recursion,
  and defined static data including data-pointer initializers.
- Not supported: floating point, SIMD, atomics, function pointers, imports,
  unresolved externs, WASI/libc, native objects or assembly, relocatable Wasm
  objects and object linking. Narrow, pointer and aggregate values cannot cross a
  function boundary; there is no general C ABI.
- There is no start function and no implicit call to `main`.

## Freestanding C frontend

The C library API produces unoptimized IR for the WASM32 storage layout.
The [CLI examples](#quick-start) show how to emit a complete module.

Integer constant expressions and literal types use the wasm32 ILP32 model
(`CDataLayout::WASM32`) throughout. With a 32-bit `long`,
`unsigned int + long` is `unsigned long` and `unsigned long + long long` is
signed `long long`, and literal suffix candidates continue through `long long`
and `unsigned long long`. Numeric pointer constants keep their low 32 bits. A
symbolic address cast to an integer is not a constant.

### Compile contract

`Options { target, debug_info }` selects this profile when `target` is
`Target::Wasm32UnknownUnknown`. `compile(preprocessed_c, path, options)` then:

1. Parses with `CDataLayout::WASM32` (ILP32), independent of the host.
2. Checks every retained declaration and every function definition for unsupported
   features **before** the generator prunes unused bodies, so unused code cannot
   hide an unsupported operation.
3. Verifies the generated module with
   `verify_module_with_layout(DataLayout::WASM32)`.

Empty translation units are supported. Native targets keep LP64 and native section
validation.

#### Supported

- Integer computation up to 64 bits and ordinary scalar control flow.
- Direct calls with plain i32/i64 arguments and results, or a void return.
- Integer, pointer, array and record storage within the existing size, alignment
  and bounds limits, and defined static data with pointer initializers.
- Pointer arithmetic using i64 IR offsets with wasm32 normalization (see the
  [memory semantics](../../../crates/keel-wasm/README.md#memory-semantics)).

Every function needs a prototype and a definition in the translation unit. A
forward prototype followed by a definition is fine. Unresolved functions and data
are rejected, including unused `extern` declarations. Local initializers are limited
to 64 bytes, and local byte-string initializers are rejected.

#### Rejected

FP, extended and aggregate values; function pointers; narrow, pointer and aggregate
call boundaries; variadics; unprototyped calls; atomics; vectors; VLAs; inline
assembly; computed goto; debug output; and native linkage, lifecycle and section
attributes. The Wasm `import_module`, `import_name` and `export_name` attributes are
rejected explicitly rather than silently ignored: exports are chosen by the caller
and there is no source-level import contract. The native-only section validator is
skipped for Wasm only after this rejection gate. `profile::compile` rejects Wasm
before lexing.

#### Declaration-only types

- `long double` has declaration-only binary128 storage (size and alignment 16), so
  typedefs, records and `sizeof` work.
- `__builtin_va_list` has opaque size and alignment 4 for declarations and layout
  queries, and cannot be used as a value, parameter or storage. There is no native
  `va_list` fallback and no variadic ABI.

Declaration support never authorizes FP execution or extended values.

#### Using the output

A raw `Module` carries no target. Keep the target/layout pairing yourself, use
`keel_wasm::emit_wasm32_runtime_module` (optionally after the WASM32
basic optimization profile), and never pass the
module to native code generation or other optimizer pipelines. Memory placement,
exports, stack limits and trap behavior follow the
[runtime contract](../../../crates/keel-wasm/README.md).

### Macros and headers

`predefined_macros(Wasm32UnknownUnknown, None)` describes a freestanding C11 ILP32
target: signed plain `char`, little endian, four-byte `long`, pointers, `size_t` and
`ptrdiff_t`, eight-byte `long long` and `intmax_t`, and binary128 `long double`
limits. 64-bit constant macros use `LL`/`ULL`, and pointer-sized integer types keep
their `long`/`unsigned long` identities. GNU `word`/`pointer` modes are 32-bit and
`DI` is 64-bit. No LP64, host OS, x86/ARM, WASI, SIMD, lock-free atomic or optional
Wasm feature macros are defined. `__has_*` capability queries conservatively return
zero, while `__has_include` uses the same lookup as `#include`.

`preprocess(raw_c, path, &PreprocessOptions { target: Wasm32UnknownUnknown, .. })`
searches, in order:

1. the including file's directory (quoted includes),
2. explicit `include_dirs`, then `system_include_dirs`,
3. the embedded headers `stddef.h`, `stdint.h`, `limits.h`, `stdbool.h`, `float.h`,
   `stdalign.h`, `stdarg.h` and `stdnoreturn.h`.

Vendor intrinsic headers (including Keel's private wrappers), `stdatomic.h` and libc
headers are not available. Your own include directories can supply headers and take
precedence; you are responsible for their target compatibility. Absolute include
names are rejected. There is no implicit `/usr/include`, SDK, framework, `CPATH`,
`C_INCLUDE_PATH`, `SDKROOT` or compiler resource-directory lookup, and an explicit
sysroot or any Darwin deployment setting is rejected.

User `-D`/`-U` definitions keep their ordered semantics but cannot change the target
model or enable unsupported operations. `dump_macros` reports the inventory after
overrides. `preprocess_with_stats` (with the `profile` feature) uses the same path.

### C profile tests

- `wasm_profile`: preprocessed-C layout, empty units, declaration-only extended
  types, native LP64 controls, and rejection of unsupported bodies, prototypes,
  externs, debug/profiling and unused attributes.
- `wasm_freestanding`: preprocesses a raw fixture through the embedded headers,
  verifies WASM32 IR, emits a runtime module and runs it under Node (checksum, local
  array, direct helper, static pointers, memory sentinels). Clang independently
  checks the declaration fixture and the shared macro inventory.
- Negative tests cover host, vendor and private headers, include capability
  queries, sysroot/deployment settings, ordered overrides and ambient host paths.

```sh
cargo test -p keel-c --features profile --test wasm_freestanding
```

The full `cargo test -p keel-c --features profile` run includes the native
macro, header, type and ABI controls. Tests need `node` and `clang` on `PATH`.

## Memory layout

The module has one owned, unshared memory whose initial and maximum page counts
are equal (no growth), plus a checked software stack.

- `data floor <= stack bottom <= stack top`, and both stack bounds must be
  multiples of 16. The stack top must lie within the configured memory.
- Changing the page count does not move the other bounds automatically.
- Static data placement and recursive frame sizes must fit their regions.
- These bounds govern placement and stack checks only. They do not protect a null
  page or separate objects within linear memory.

Discard an instance after any trap: the saved stack pointer is restored only on
normal returns.

## Basic optimization profile

Without `--wasm-opt basic`, no optimizer runs at all. With it, the driver runs
exactly one fixed sequence of function passes:

```text
const-fold, simplify-cfg, phi-simplify, dce
```

There are no native tiers, canonical-form restoration, host tuning,
vectorization, module passes, custom pass selection or iteration to a fixed point.
The whole module is verified with `DataLayout::WASM32` after every pass, in both
debug and release builds.

Before optimization, the driver runs the backend's non-emitting admission check on
the original module (including unexported functions, signatures and dead code), so
unsupported input cannot become accepted by constant-branch pruning or DCE. The
final emitter then repeats its legality checks and validates the MVP bytes.

Faulting loads, volatile loads (including `volatile notrap`), divisions and other
pinned effects keep their order and exact access widths. DCE may remove an unused
nonvolatile `notrap` load, relying on the producer's promise that it cannot trap.
The optimizer never adds `notrap`; raw IR producers are responsible for that
promise.

## Output publication

Frontend, verifier, unsupported-feature, export and memory errors leave any existing
destination untouched. Once validated bytes exist, the driver writes them to a
unique temporary file in the destination directory, syncs and closes it,
renames it over the destination, then syncs the directory. On failure the temporary is removed and the old
destination remains. Inputs are unmapped first, so the output path may equal the
input path. A symlink or hard-link destination is replaced as a directory entry;
the file it pointed to is left unchanged.

This is atomic replacement, not a crash-durability guarantee: process termination
or filesystem failure can leave the temporary behind.

## Testing

The `wasm_output` integration test drives the real CLI on C, preprocessed C and raw
IR inputs and runs the results under Node, which must be on `PATH`.

```sh
cargo test -p keel --bin keel \
  --test wasm_output --test system_link_args
cargo test -p keel-opt --test wasm32_basic
```

Add `--release` for release builds. The basic-profile fixtures live in
`crates/keel/tests/fixtures/wasm-basic.c` and `wasm-basic.keel`, exercised by
`cargo test -p keel --test wasm_output`.
