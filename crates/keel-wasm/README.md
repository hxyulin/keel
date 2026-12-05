# keel-wasm

`keel-wasm` turns a `keel_ir::Module` into a complete core WebAssembly binary:
WebAssembly 1.0 plus two WebAssembly 2.0 features, non-trapping float-to-int
conversions and bulk memory. A module uses them only for float-to-integer
conversions and memory intrinsics, so other output stays valid 1.0. It is the backend behind `keel cc/compile --target wasm32-unknown-unknown
--emit-wasm` (see [docs/targets/wasm/README.md](../../docs/targets/wasm/README.md)), and can also be used
directly as a library.

It does not run an optimizer, does not use the native backend, and produces no
start function or runtime helpers. Undefined functions become imports, and
function pointers index one table; see [host interface](#host-interface). Inputs must be raw IR built for
the wasm32 storage layout; a module carries no target tag, so the caller owns that
provenance. Native-layout IR must never be relabeled as wasm32.

## API

Three emitters cover increasing feature sets. Each borrows the module without
mutating it and returns either complete, independently validated bytes or a
`Diagnostic` (which implements `Display` and `Error`); no partial output is produced.

| Function | Adds |
| --- | --- |
| `emit_module(&Module, &Options)` | Scalar integer and float code, no memory |
| `emit_wasm32_memory_module(&Module, &Wasm32MemoryOptions)` | One fixed, exported linear memory; loads, stores, pointers, function pointers and memory intrinsics ([memory semantics](#memory-semantics)) |
| `emit_wasm32_runtime_module(&Module, &Wasm32RuntimeOptions)` | Static data, pointer fixups and a checked software stack for address-taken locals |

`validate_wasm32_runtime_module(&Module, &Wasm32RuntimeOptions)` runs the same
admission checks as the runtime emitter without encoding anything. The CLI uses it
to check the original module before optimization.

```rust,ignore
use keel_wasm::{
    emit_wasm32_runtime_module, Export, Options,
    Wasm32MemoryOptions, Wasm32RuntimeOptions,
};
let bytes = emit_wasm32_runtime_module(&module, &Wasm32RuntimeOptions {
    memory: Wasm32MemoryOptions {
        scalar: Options {
            exports: vec![Export { name: "entry".into(), function: "entry".into() }],
        },
        pages: 1,
        export_name: "memory".into(),
    },
    data_floor: 1024,
    stack_bottom: 32768,
    stack_top: 65536,
})?;
```

Exports are explicit: each `Export` maps an exact UTF-8 export name to a defined IR
function. There are no implicit exports and no underscore decoration.

## Supported subset

- **Types and signatures:** i8, i16, i32, i64, f32 and f64 values, and pointers
  in the memory and runtime profiles. Signatures use the `cc(c)` spelling, at
  most one result, no operand ABI descriptors and no variadics. i16 values and
  pointers need memory. Aggregate (`byval`/`sret`), i128, f80 and vector
  signatures are rejected, including on internal functions and unused
  declarations. Multiple `Return` blocks are fine.
- **Integer operations:** i32/i64 arithmetic, bitwise operations, shifts and
  rotates, all ten comparisons, `select`, complement (`bnot`), wrapping negation (`ineg`, computed as
  `0 - x`; negating INT_MIN returns INT_MIN). Division and remainder trap on zero;
  signed division traps on MIN/-1, while signed remainder MIN/-1 is zero.
- **Float operations:** f32/f64 `fconst`, `fadd`, `fsub`, `fmul`, `fdiv`,
  `fmin`, `fmax`, `fcopysign`, `fneg`, `fabs`, `fsqrt`, `fceil`, `ffloor`,
  `ftrunc`, `fnearest`, all eight `fcmp` conditions, `fpext`, `fptrunc`,
  `sitofp`, `uitofp` (from any integer width), `fptosi` and `fptoui` (to i32 or
  i64), and same-width `bitcast`. Wasm `min`/`max` match the IR: NaN
  propagates and -0 orders below +0. `fptosi`/`fptoui` use the saturating
  `trunc_sat` instructions, so NaN gives 0 and out-of-range values clamp, as
  the IR defines. `fma` is rejected.
- **Control flow:** `jump`, `brif`, `switch`, block parameters with per-edge
  arguments, direct calls, calls through function pointers (`call_indirect`),
  recursion. Arbitrary (including irreducible) CFGs are supported.
- **Memory (memory and runtime profiles):** exact-width loads/stores of
  i8/i16/i32/i64/f32/f64 and 4-byte pointers, narrow-integer conversions,
  `inttoptr`, `ptrtoint`, `ptradd`, unsigned pointer comparisons, function
  addresses (`symbol_addr` of a function), and the `memcpy`, `memmove` and
  `memset` intrinsics.
- **Runtime profile:** static data (`Module.data`) with data and function
  pointer fixups, static stack slots and `StackAddr`.

Lifetime markers are accepted and emit nothing.

Everything else is rejected, including SIMD, i128, f80, `fma`, atomics, other
intrinsics, inline assembly, tail calls, dynamic stack allocation, exception
handling, TLS, undefined data, weak/ODR linkage, RTTI, explicit sections and
retain metadata. Rejection is whole-module: unexported functions, unused
declarations and unreachable blocks are checked before any encoding begins.

## Host interface

Each IR type crosses a function boundary as one Wasm value, following the
standard wasm32 C ABI (Clang's BasicCABI):

| IR type | Wasm type |
| --- | --- |
| i8, i16, i32, pointer | i32 |
| i64 | i64 |
| f32, f64 | f32, f64 |

A narrow argument marked `sext` is sign-extended by the caller; one marked
`uext` or unmarked is zero-extended. A callee masks every narrow parameter to its
width on entry and every narrow call result after the call, so a host may pass
any upper bits. Narrow results follow the same `ext` rule when returned, so a
host sees a `signed char` result of -1 as -1.

**Imports.** A function that the module calls or takes the address of, but does
not define, is imported from module `env` under its own name with its IR
signature. Imports take the lowest function indices, in first-use order. A
declaration that nothing uses imports nothing. Two uses with different
signatures are rejected. Exports must name defined functions.

**Function pointers.** Every function whose address appears in code or in a
static data initializer gets a slot in one funcref table, numbered from 1 in
first-use order; slot 0 stays null. An active element segment fills the table,
whose minimum and maximum size are equal. A function pointer value is its slot,
including in static data. A call through a pointer uses `call_indirect` with the
signature's Wasm type, so the engine traps on a null pointer, an out-of-range
slot, or a function whose Wasm type differs. Two C types that map to the same
Wasm type are not distinguished. A function pointer fixup must have a zero
addend.

## Memory semantics

The memory and runtime profiles define exactly one owned, unshared memory,
exported under `export_name`, which must be nonempty and differ from every
function export. Initial and maximum size both equal `pages` (64 KiB units,
0..=65536). Memory starts zeroed, and there is no allocator, growth, import or
second memory. Address zero is ordinary memory, and the engine traps only when
a byte of an access lies outside memory.

A host passes an address as an i32 pointer parameter, or as an i64 that IR
converts with `inttoptr.ptr`. Pointers live in i32 locals and occupy four bytes
in memory:

- `inttoptr.ptr(i64)` keeps the low 32 bits, and `ptrtoint.i64(ptr)`
  zero-extends, so `ptrtoint(inttoptr(x))` loses high bits.
- `ptradd(ptr, i64)` adds the low 32 bits of the offset with i32 wrap-around.
  Every access uses memarg offset zero, so the wrap happens before the
  engine's non-wrapping address calculation.
- Pointer `eq`, `ne`, `ult`, `ule`, `ugt` and `uge` compare address bits;
  signed pointer comparisons are rejected. A function address is a table slot,
  not a memory address.

i8, i16, i32 and i64 accesses touch exactly 1, 2, 4 and 8 bytes, f32 and f64
4 and 8, and pointers 4, little endian. Unaligned accesses work; the alignment hint never widens an
access or adds a trap. `notrap` does not suppress bounds checks, and no load is
removed or hoisted because of it. Volatile and ordinary accesses keep IR order.
i8 and i16 values are zero-extended bit patterns in i32 locals: loads
zero-extend, `sext` and `uext` convert, `trunc` renormalizes and narrow stores
write only the low bytes. Narrow `iadd`, `isub`, `imul`, `ineg` and `bnot` wrap
at their own width, and narrow bitwise operations and comparisons work. Other
narrow arithmetic, shifts and switches are rejected.

`memcpy` and `memmove` become `memory.copy`, which handles overlap, and
`memset` becomes `memory.fill`. The length operand is i64: a length above
`0xffffffff` traps. Like every access, an out-of-bounds range traps before any
byte is written. A zero-length operation at the end of memory is allowed.

## Runtime profile

### Placement

`data_floor`, `stack_bottom` and `stack_top` are u32 byte offsets. `data_floor` must
be nonzero and at most `stack_bottom`; both stack bounds must be multiples of 16,
with `stack_bottom <= stack_top` and the top inside memory. A 65536-page memory can
be encoded, but the highest representable stack top is `0xfffffff0`.

The region below `data_floor` is reserved only for placement purposes: ordinary
accesses can still reach address zero, and there is no protected null page.

Data objects are placed in `Module.data` order starting at `data_floor`, each
aligned to its `DataInit.align` (a power of two up to 4096). Every object, including
zero-initialized ones, must end at or below `stack_bottom`. Items are packed with no
implicit padding using `DataLayout::WASM32`: integers use exactly 1/2/4/8
little-endian bytes and pointers exactly 4. Pointer items require object alignment
of at least 4 and a 4-byte-aligned cursor, and must target defined data in the
same module with an addend no larger than the target's size (one-past is allowed).
The resulting address must fit in memory.

Active data segments initialize bytes, integers and resolved pointers before any
exported call. Memory starts zeroed, so zero items and BSS emit no payload.
`DataInit.constant` is a producer promise; linear memory is not read-only.

### Static frames

Each function's static slots are packed in slot-table order at their alignment (a
power of two up to 16), and the frame is rounded up to 16 bytes. A private mutable
i32 global holds the stack pointer, initially `stack_top`.

On entry a function saves the incoming SP in a local, checks `SP >= frame_size` and
`SP - frame_size >= stack_bottom`, and traps before changing SP or running the body
if either fails. `StackAddr` is the new SP plus the slot offset. Every normal
`Return` restores the incoming SP. Recursive calls get independent frames.
Frames are not cleared, and nothing protects individual objects or stops a pointer
from outliving its frame.

**Any trap invalidates the instance; the host must discard it.** SP is not restored
on traps and earlier stores are not rolled back. There is no unwinding, recovery or
reentrancy ABI.

### Admission

Runtime emission verifies the real module with
`keel_ir::verify_module_with_layout(module, DataLayout::WASM32)`, then checks memory
options, placement, declarations, exports, every function and instruction, and
every frame. `validate_wasm32_runtime_module` performs exactly these checks without
cloning the module, encoding sections or expanding BSS; only the emitter validates
generated bytes.

## Code generation

A value that other blocks read gets its own typed Wasm local. Values that stay in
one block share locals. A function that still needs more than 50,000 locals is
rejected, because engines do not accept it.

Blocks keep their layout order. A forward edge is a branch out of a `block` that
ends before its target, or falls through. If a function has a backward edge, one
`loop` surrounds its blocks, and a `br_table` at its head enters the block that an
i32 program-counter local names. Edge arguments are copied through the operand
stack so that swaps and cycles behave as parallel copies. Two patterns are shorter:

- Adjacent `local.set L; local.get L` pairs become `local.tee L`
  (adjacent tee).
- Pure i32/pointer conversion chains that round-trip the low 32 bits are skipped
  (low-bit casts).

None of these change instruction order, access widths, pointer normalization or
stack checks. Every memory access uses a zero memarg offset so that wrapping
`ptradd` happens before the engine's non-wrapping address calculation.

## Testing

Tests require `node` on `PATH`. Every generated binary is validated with
`wasmparser` (WebAssembly 1.0, plus the one 2.0 feature a test needs) and then
validated, instantiated and executed by Node against independent BigInt, float
and byte-level memory oracles.

```sh
cargo test -p keel-wasm
cargo test -p keel-wasm --release
```

| Test | Covers |
| --- | --- |
| `scalar` | Integer and float semantics, CFG shapes, calls, exports, unsupported families |
| `memory` | Access widths, bounds and OOB traps, pointer normalization, narrow conversions, narrow and pointer signatures, memory intrinsics |
| `runtime` | Data placement and fixups, BSS, frames, recursion, stack exhaustion, function pointers, imports |
| `negation` | `ineg` in all three profiles |
| `preflight` | Admission parity with emission, nonmutation, large sparse BSS |
| `direct_return`, `terminal_if` | Straight-line and forward-only functions, and the dispatching loop |
| `adjacent_tee`, `low_bit_casts` (plus `*_review`) | The emission patterns above |

Near-4-GiB memory and BSS cases are encoded and validated only; they are never
instantiated.
