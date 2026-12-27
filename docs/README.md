# Documentation

Start with the [toolchain reference](toolchain.md), the
[crates and data flow](compiler/design.md#crates-and-data-flow) and the
[testing guide](development/testing.md).

## Supported components

- C preprocessing and native compilation, with selected GNU extensions and
  checked inline assembly.
- Typed IR, optimization levels, per-function policies, native instruction
  selection and register allocation.
- x86-64 and AArch64 assembly/disassembly, with generated ISA metadata.
- [Thumb](targets/thumb/README.md) assembly, ELF32 linking and bounded execution.
- Native object emission, archives, ELF and Mach-O linking, and bounded GNU
  linker-script support.
- WebAssembly output within its documented freestanding subset.
- LLVM IR import within its documented semantic and ABI subset.
- The pinned minimal Linux kernel's captured 64-bit compile/link/boot path.

These are component summaries, not full language, ISA or platform conformance
claims. The references below define supported subsets and limits. Keep status
here at this level; use crate tests for feature regressions rather than adding
completion ledgers or per-feature progress pages.

## Maintained references

| Area | Reference |
| --- | --- |
| Commands, architecture and tests | [Toolchain](toolchain.md), [IR and backend design](compiler/design.md), [testing](development/testing.md), [performance changes](development/performance.md) |
| Embedding | [C API](../crates/keel-ffi/README.md), [ABI header](../crates/keel-ffi/include/keel.h) |
| C | [Frontend](frontends/c/README.md), [extensions](frontends/c/extensions.md), [attributes](compiler/function-attributes.md) |
| Optimization | [Levels](compiler/optimization-levels.md), [optimizer contracts](compiler/optimizer.md), [SIMD IR](compiler/simd-ir.md) |
| LLVM import | [Semantics](frontends/llvm.md), [frontend runner](../suite/README.md) |
| Native linking | [ELF](linking/elf.md), [GNU scripts](linking/gnu-scripts.md), [macOS](linking/macho.md), [semantic object units](../crates/keel-object/README.md), [archives](linking/archives.md), [unwind](linking/unwind.md), [JIT loader](../crates/keel-jit/README.md) |
| x86-64 | [Entry point](targets/x86_64/README.md), [code generation](targets/x86_64/codegen.md), [assembler](targets/x86_64/assembler.md), [GNU syntax](targets/x86_64/gnu-assembly-language.md), [intrinsics](targets/x86_64/intrinsics.md), [inline assembly](targets/x86_64/c-inline-asm.md), [system](targets/x86_64/system/README.md), [F80](targets/x86_64/f80/README.md), [structural coverage](targets/x86_64/coverage/README.md) |
| AArch64 | [Entry point](targets/aarch64/README.md), [code generation](targets/aarch64/codegen.md), [assembler and DWARF line tables](targets/aarch64/assembler.md), [inline assembly](targets/aarch64/c-inline-asm.md) |
| Other targets | [All targets](targets/README.md), [WebAssembly](targets/wasm/README.md), [WebAssembly C profile](targets/wasm/README.md#freestanding-c-frontend) |
| Linux kernel | [Integration and fixture](../suite/integration/linux-kernel/README.md), [benchmarks](benchmarks/linux-kernel.md) |
| Benchmarks and workload validation | [Suite](../suite/README.md), [current performance checkpoint](benchmarks/checkpoint-20261206.md), [controlled timing](benchmarks/linux-timing.md) |

Detailed safety contracts linked from implementation code remain separate where
they define a specific API's preconditions. Generated coverage inventories remain
owned by their generators. Historical progress logs are not maintained references.

## Where to put a change

- `compiler/`: shared IR, optimization and function policies. Follow
  [adding a pass](compiler/optimizer.md#adding-a-pass) and
  [adding an operation](compiler/design.md#adding-an-operation).
- `frontends/`: C and LLVM input semantics.
- `linking/`: objects, archives, linking and runtime/debug metadata.
- `targets/`: target-specific assembly, lowering and machine-state contracts.
- `integrations/`: complete workloads such as the pinned Linux kernel.
- `development/`: contributor workflows and testing.
- `benchmarks/`: reviewed methodology and public measurement summaries.

Keep target-specific details under their target entry point. Update the owning
reference and navigation when moving or adding a topic; do not add a parallel
flat document or a progress log. Link every new page from this index;
`python3 tools/check_docs.py` reports pages it cannot reach, and broken links,
anchors and paths.

## What belongs in Git

Keep documentation that explains current commands, APIs, architecture, semantic
contracts, limitations or reproducible test procedures. Update an existing guide
when behavior changes rather than adding a checkpoint report.

Keep test fixtures, source pins, policies, schemas and generated inventories used
by tests or generators. Keep the reviewed benchmark summaries and chart inputs
that support claims in the project README. A generated file is not necessarily
a disposable result.

Do not commit per-run audit snapshots, logs, raw measurements, object dumps,
progress reports or superseded implementation plans. Put results in ignored
`suite/reports/` or `target/`. Keep large downloaded inputs and build artifacts
there too. Historical reports removed during cleanup remain in Git history;
retaining a historical result in a guide does not qualify the current revision.

Before adding a document, check whether its contract belongs in rustdoc, a crate
README, a test fixture README or one of the references above. Link a new topic
from the guide that owns it.
