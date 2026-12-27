# Targets

Assembly, decoding, compiler IR, C intrinsics and runtime qualification are
separate layers. An imported instruction record does not imply support in all
of them.

## Target references

| Target | Entry point |
| --- | --- |
| x86-64 Linux | [Assembly, compiler and system APIs](x86_64/README.md) |
| AArch64 | [Native toolchain and Linux support](aarch64/README.md), [assembler](aarch64/assembler.md) |
| ARMv7E-M Thumb | [Freestanding C, assembly, ELF32 linking and execution](thumb/README.md) |
| WebAssembly | [Freestanding wasm32 commands and limits](wasm/README.md) |

## Supported families

| Area | Supported scope |
| --- | --- |
| x86-64 baseline | Integer, SSE/SSE2, x87/F80 and ordinary SysV ABI code generation |
| x86-64 v2/v3 families | Feature-gated SSE3 through SSE4.2, AVX/AVX2, FMA, F16C, BMI, LZCNT and MOVBE operations |
| Optional x86 extensions | Selected AES, carryless multiply, query, state-management and system operations; AMX tile assembly/decoding |
| EVEX | Imported AVX-512F, VL, DQ, BW and CD forms and mask operations in assembler/decoder; compiler selection and C intrinsics cover the documented subsets |
| AArch64 | Scalar native code generation and baseline NEON vectors, memory operations and ABI transport |
| Privileged x86 | Generated instruction forms plus explicit typed system APIs and owned return adapters where documented |

The [generated coverage ledger](x86_64/coverage/README.md) records structural
assembly/decoder coverage. [Intrinsic selection](x86_64/intrinsics.md) describes
the compiler-facing subsets. Detailed privileged APIs retain their own
preconditions; ordinary userspace code does not configure privilege or CPU state.

## Feature selection

The x86 default is strict v1. Select v1, v2 or v3 with `--cpu-level` and use
`--target-features` for explicit additions. Named profiles and prerequisite
rules are documented in the [CPU profile reference](../../tools/x86-isa/cpu-profiles.md).
Tuning and optimization settings do not grant instruction availability.

CPU feature permission does not establish OS state availability. AVX needs the
appropriate OSXSAVE/XCR0 state; privileged instructions need their documented
privilege, model and machine-state contracts. Full vendor intrinsic-header
compatibility and post-baseline ARM extensions are not implied.

## Runtime dependencies

Fused operations may require `fmaf`, `fma` or `fmal`; i128 division may require
compiler runtime helpers. Memory operations can call libc routines. The caller
must link libraries compatible with the deployment target. Selecting a CPU
profile does not rebuild or audit those libraries.
