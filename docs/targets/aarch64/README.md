# AArch64

Start here to build and run AArch64 Linux programs. The
[code generation guide](codegen.md) covers the
[Linux ABI](codegen.md#linux-abi-and-code-generation) and
[NEON intrinsics](codegen.md#neon-intrinsics). For assembly, see the
[assembler](assembler.md) and [C inline assembly](c-inline-asm.md) guides.

Keel supports **64-bit, little-endian AArch64 Linux** as
`--target aarch64-unknown-linux-gnu` (alias `aarch64-linux-gnu`). On an ARM Linux
host, `cc`, `compile`, `opt`, `asm`, `archive` and `link` select it by default.

| Capability | Status |
|---|---|
| C and IR compilation, assembly, object emission | In process, no external tools |
| Freestanding static executables | Native Keel linker |
| Automatic libc/CRT startup | `link --system` (invokes Clang) |
| ABI | Base AAPCS64, including variadics and initial-exec TLS |
| Debug info | CFI and DWARF line/type/variable info in assembly and objects |
| Exception handling, `long double` arithmetic, SVE operations | Diagnosed as unsupported |

## ARM development container

From the repository root:

```sh
docker build --platform linux/arm64 -t keel-arm-linux -f tools/arm-linux/Dockerfile .
docker run --rm -it --platform linux/arm64 -v "$PWD:/workspace" keel-arm-linux
```

The Ubuntu 24.04 image installs native Clang, compiler-rt, LLVM tools, GNU
binutils, LLD, build tools and stable Rust. `CARGO_TARGET_DIR=/tmp/keel-target`
separates Linux artifacts from the mounted host's `target/`. Inside:

```sh
cargo build -p keel
KEEL=/tmp/keel-target/debug/keel
cat > /tmp/hello.c <<'C'
#include <stdio.h>
int main(void) { printf("hello ARM %d\n", 42); return 0; }
C
"$KEEL" cc -O --emit-object /tmp/hello.c -o /tmp/hello.o
"$KEEL" link --system /tmp/hello.o -o /tmp/hello
/tmp/hello
```

For assembly output, omit `--emit-object`, write `hello.s`, and assemble it with
`keel asm` or native Clang. `keel compile` also accepts textual IR and emits
assembly or ELF objects. Outside Linux ARM, pass the target explicitly; C
sources that include system headers need a matching `--sysroot`. Native Linux
preprocessing searches `/usr/include/aarch64-linux-gnu` and `/usr/include`.

## Using only Keel

Once the Rust CLI has been built, freestanding programs can use Keel for every
C/IR compilation, assembly, archive and link step. No GCC, GNU ld, Clang or LLVM
executable is required by this pipeline. For example, with `KEEL` set to the
absolute path of the built CLI:

```sh
cat > /tmp/answer.c <<'C'
int answer(void) { return 42; }
C
cat > /tmp/start.s <<'ASM'
.text
.global _start
.type _start, %function
_start:
    bl answer
    mov x8, #93
    svc #0
.size _start, .-_start
ASM
# Empty PATH verifies these steps cannot discover an external toolchain.
PATH= "$KEEL" cc --target aarch64-linux-gnu -O /tmp/answer.c -o /tmp/answer.s
PATH= "$KEEL" asm --target aarch64-linux-gnu /tmp/answer.s -o /tmp/answer.o
PATH= "$KEEL" asm --target aarch64-linux-gnu /tmp/start.s -o /tmp/start.o
PATH= "$KEEL" archive --target aarch64-linux-gnu /tmp/answer.o -o /tmp/libanswer.a
PATH= "$KEEL" link --target aarch64-linux-gnu /tmp/start.o -L /tmp -lanswer -o /tmp/answer
/tmp/answer; echo $? # 42 on ARM Linux
```

`cc --emit-object` skips the textual assembly round trip. `compile` provides
the same routes for textual IR. The executable above uses Linux's exit syscall
and supplies its own entry point. Hosted C programs still need libc, CRT startup
and system linking; operations that emit runtime helper calls (for example wide
integer division or memory routines) also need implementations of those helpers.
Building Keel itself uses Rust and its configured host linker.

The `standalone_c_ir_assembly_archive_and_link` CLI test covers C preprocessing,
C and IR compilation, both object routes, archives and native linking with an
empty `PATH`. It executes on ARM Linux. On other Linux architectures, set
`KEEL_AARCH64_RUNNER` to an absolute `qemu-aarch64` or `qemu-aarch64-static` path
to execute the resulting static ARM binaries too:

```sh
KEEL_AARCH64_RUNNER=/absolute/path/to/qemu-aarch64-static \
  cargo test -p keel --test aarch64_linux_compiler aarch64_elf::
```

QEMU is only the execution environment; it does not compile, assemble or link.

## Assembly, archives and native linking

The [assembler guide](assembler.md) covers source syntax and relocations.
The [ELF linker guide](../../linking/elf.md#aarch64-linux) covers native
executables and the Linux loader. For automatic libc and CRT startup,
use `link --system`.

A freestanding assembly/archive example inside the container:

```sh
KEEL=/tmp/keel-target/debug/keel
FIXTURE=crates/keel-link/tests/fixtures/aarch64
"$KEEL" asm "$FIXTURE/start.s" -o /tmp/start.o
"$KEEL" asm "$FIXTURE/helper.s" -o /tmp/helper.o
"$KEEL" archive /tmp/helper.o -o /tmp/libhelper.a
"$KEEL" link /tmp/start.o -L /tmp -lhelper -o /tmp/answer
/tmp/answer; echo $? # 42
```

## Validation

Run these inside the container:

```sh
cargo test -p keel-c --test environment --test run
cargo test -p keel-codegen --test run programs -- --exact
cargo test -p keel --test aarch64_linux_compiler
cargo test -p keel-asm --lib --test structured
cargo test -p keel-asm --test assembler aarch64_elf::
cargo test -p keel-link --test elf aarch64_elf::
```

Native execution cases run only on Linux AArch64. Coverage includes:

- All C fixtures (ordinary and optimized) and the portable IR fixtures across
  allocator, optimization and selection configurations.
- Clang interoperability in both directions.
- An ABI matrix over both allocators, optimization on/off and three object
  routes (direct objects, Clang assembly, Keel assembly): structs, HFAs, i128,
  register exhaustion, over-alignment, narrow stack arguments, variadics,
  `va_copy`, passed `va_list`, libc formatting and TLS across pthreads. LLVM
  verifies each callee's DWARF.
- A forced-spill TLS test, a freestanding link/execute check for
  compiler-produced objects, and header, relocation, archive and diagnostic
  checks.

The Clang overflow reference fixture (`__muloti4`) needs the compiler-rt package
and selects `--rtlib=compiler-rt`. The full linker test suite also contains
x86-only execution cases, so use the focused ARM commands above.
