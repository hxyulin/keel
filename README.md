# Keel

Keel is a C toolchain written in Rust: preprocessor, C frontend, SSA optimizer,
AArch64 and x86-64 backends, assembler, disassembler, archiver, and Mach-O and
ELF linkers. Compiling C to an object file runs no Clang, LLVM or system
assembler. The suite builds Lua, SQLite, QuickJS, Zstd, LZ4, yyjson and scalar
library kernels from pinned upstream sources. Keel also builds the core of
a minimal x86-64 Linux 6.12 kernel that boots.

## Results

<!-- results:begin -->
| | Apple M5 Max, macOS | Intel Core i7-1360P, Linux |
| --- | ---: | ---: |
| Application run time, Keel `-O` / Clang `-O2` | **1.09×** | **1.12×** |
| Kernel run time, Keel / Cranelift `speed` on the same IR | **0.93×** | **0.93×** |
| C to object, Keel `-O` vs Clang `-O2` | **6.56 ms** vs 41.3 ms | **7.78 ms** vs 83.5 ms |
| IR to object, Keel vs Cranelift `speed` | **0.60 ms** vs 1.40 ms | **1.63 ms** vs 2.54 ms |
| Assembly, `keel asm` vs Clang | **6.38 ms** vs 17.8 ms | — |
| Link, `keel link` vs Apple ld or GNU ld | **4.55 ms** vs 15.1 ms | **2.95 ms** vs 6.06 ms |
<!-- results:end -->

Ratios divide Keel's time by the other tool's time, so values below 1 favor
Keel. Other cells are median times. C-to-object, assembly and link times cover
the whole command, including process startup. The IR-to-object row sums the
backends' stage timers inside one process. The
[December 6 checkpoint](docs/benchmarks/checkpoint-20261206.md) describes the
inputs, hosts and method, and its [data](docs/benchmarks/checkpoint-20261206.json)
holds every sample.

<p align="center"><img src="docs/assets/readme-runtime.svg" alt="Keel -O run time relative to Clang -O2 for each application on both hosts" width="720"></p>

## Install

```sh
cargo install --path crates/keel
```

Keel needs a Rust toolchain with edition 2024 support and a C compiler for
the bundled allocator. Hosted programs also need the target platform's C
library and headers.

For the distribution build, add `--profile dist` to the install command.
See the [toolchain reference](docs/toolchain.md#building).

## Use

```sh
keel cc -O --emit-object hello.c -o hello.o
keel link hello.o -o hello
keel cc -O2 -c -j 4 a.c b.c    # write a.o and b.o in the current directory
```

Each stage is a separate command, so a build can start or stop anywhere:

| Command | Input | Output |
| --- | --- | --- |
| `keel cc` | C | Keel IR, assembly, object or WebAssembly |
| `keel opt` | Keel IR | Keel IR; `-p gvn,dce` runs chosen passes |
| `keel compile` | Keel IR | Assembly or object |
| `keel asm` | AArch64, Thumb or x86-64 assembly | Object |
| `keel disasm` | Object or Thumb executable | Assembly |
| [`keel emulate`](docs/targets/thumb/README.md) | Thumb ELF32 executable | Breakpoint and register state |
| `keel archive` | Objects | Static archive |
| `keel link` | Objects and archives | Executable |

`-O1` runs a short cleanup pipeline for fast builds, `-O2` bounds optimization
effort, and `-O3` (or `-O`) runs the full pipeline. `-Os` limits code growth.
`--target x86_64-unknown-linux-gnu` cross-compiles; give the target's headers
and libraries with `--sysroot`. The [toolchain reference](docs/toolchain.md)
lists every command and flag, and [optimization levels](docs/compiler/optimization-levels.md)
describes each preset. The [C API](crates/keel-ffi/README.md) embeds IR
construction, optimization and object emission in other languages.

## Platforms

| | macOS arm64 | Linux AArch64 | Linux x86-64 | wasm32 |
| --- | :---: | :---: | :---: | :---: |
| C compiler | ✓ | ✓ | ✓ | freestanding subset² |
| Output | Mach-O | ELF | ELF | `.wasm` module |
| Assembler and disassembler | ✓ | ✓ | ✓ (Intel and AT&T) | — |
| Linker | ✓ | ✓¹ | ✓¹ | — |

¹ Hosted ELF links find the C runtime and C library in `--sysroot`, or on the
host when it runs Linux, and write position-independent executables.
² No libc, `long double`, atomics or records passed by value; see
[WebAssembly](docs/targets/wasm/README.md).

The C frontend accepts C11 with common GNU extensions: vector types, VLAs,
attributes, complex numbers, and AArch64 and x86-64 inline assembly. The
[C reference](docs/frontends/c/README.md) and [target status](docs/targets/README.md)
list the limits. The [Linux kernel fixture](suite/integration/linux-kernel/README.md)
boots and passes filesystem, memory, fork and pipe tests.

## Documentation

The [documentation index](docs/README.md) links every maintained reference. Start with:

- [Design](docs/compiler/design.md): IR, optimizer and backend
- [Optimizer](docs/compiler/optimizer.md): pass contracts and adding a pass
- [Linkers](docs/linking/macho.md): Mach-O, [ELF](docs/linking/elf.md) and [archives](docs/linking/archives.md)
- [Benchmark suite](suite/README.md): applications, timing and code comparison

## Development

```sh
cargo build
python3 tools/test.py codegen --quick
```

`tools/test.py` runs the tests of the components you name; reserve the full
workspace run for merges. End-to-end tests need `clang`. The
[testing guide](docs/development/testing.md) covers selections and the test
layout, and the [performance guide](docs/development/performance.md) covers
how compiler changes are measured. Commits follow
[Conventional Commits](https://www.conventionalcommits.org/).

## License

Keel is licensed under either the [MIT License](LICENSE-MIT) or the
[Apache License, Version 2.0](LICENSE-APACHE), at your option.
Third-party material retains its own license notices and terms.
