# AArch64 code generation

This page states the AArch64 backend's registers, frame, selection rules and
lowering limits, for both `aarch64-apple-darwin` and
`aarch64-unknown-linux-gnu`. The two targets share selection and allocation;
the Linux ABI differences are described below. The
backend is `crates/keel-codegen/src/aarch64.rs` and the modules under
`crates/keel-codegen/src/aarch64/`. Shared selection and allocation rules are
in [IR and backend design](../../compiler/design.md#instruction-selection).

## Registers

| Registers | Use |
|---|---|
| x0–x7 | call arguments and results; eligible Darwin functions may allocate them |
| x8, x16, x17 | scratch for reloading spilled operands, intermediate values and parallel copies; never allocated. x8 also carries an `sret` address |
| x9–x15 | allocatable, caller-saved |
| x18 | reserved by Apple; never touched |
| x19–x28 | allocatable, callee-saved |
| x29, x30 | frame pointer, return address |
| v0–v7 | float arguments and results; never allocated |
| v8–v15 | allocatable, callee-saved (the ABI preserves only the low 64 bits, which is all a scalar uses) |
| v16–v18 | scratch |
| v19–v31 | allocatable, caller-saved |

Base pools reserve x0–x7 for ABI setup and the fixed working registers of
`i128` lowering. Darwin can offer them through the
[argument-register policies](#argument-registers) below.

Each instruction is lowered with its operands in their allocated registers,
or reloaded into x16, x17 or x8 if spilled. It computes straight into its
result's register, or into x16 and a store if the result is spilled. A result
may share a register with an operand that dies at the same instruction, so a
lowering must read every operand before it writes the destination. Values
narrower than 64 bits have unspecified upper bits; comparisons, division,
right shifts and extensions extend their operands first. The exception is a
`uext` argument of a C function that arrives in a register on Darwin, which the
caller already extended to 32 bits. Bits 32 to 63 stay unspecified.

Darwin passes unnamed scalar arguments on the stack. An `i128` argument
occupies 16 bytes at a 16-byte boundary. The caller and `va_arg` both round
the stack cursor up before accessing the low and high halves.

### Argument registers

Private Darwin scalar Fast leaves retain an x0-first allocation order. With
`CallSiteAllocator`, other eligible Darwin functions can use x0–x7 after the
existing x9–x15 caller pool. Wide arithmetic and Linux atomics publish clobber points:
inputs in the argument bank get stack bindings, their result definitions stay
outside that bank, and live GPRs get saves and restores. Terminator restores go
on the appropriate successor edges, combined with block-parameter copies.

ABI setup stages indirect targets and aggregate or sret operands that are read
after scalar argument moves. With `-Os`, a register-only scalar C callback
can keep its target in an argument-bank register outside the call's argument
destinations. Incoming register parameters move before stack parameters load
into their homes. Inline assembly publishes the registers that its operands
and clobbers name as clobber points, and a landing pad publishes x0 and x1,
which hold the exception. Nothing is saved around an invoke, because its
unwind edge has no place for the restores. Variadic, TLS, debug-variable,
returns-twice and custom-pool paths keep the reserved bank, and so does Linux
code with inline assembly. With `-Os` and
Compact call-site allocation, Linux C functions can use the bank when
their ABI and any callbacks need only integer registers and the body uses
only scalar integers and pointers. The eligible body may inline fixed
memory copies and has no atomics or other calls.
A custom allocator must explicitly opt into this policy through
`RegisterAllocator::call_site_base`.

With the extended bank, a value prefers its scalar ABI placements before other
free registers. Each integer result of a multi-result call or return can also
prefer its ABI register. Live ranges, scratch clobbers and interference still
determine whether those registers are available. An operand of an `i128`
instruction has no such preference: that lowering works in x0–x7, and an input
that waits there goes through the stack.

### Copies inside a block

At `-O2`, `-O3` and `-Os`, a pass after allocation moves values that one block
defines and finishes with. Such a value takes the register that a copy would
move it to or from: a call argument or result, the return register, a block
parameter, or the source of a conversion that keeps the bits. The register must
hold nothing else between the definition and the last use. Functions that
cannot use x0–x7 with call-site allocation keep their allocation. A value stays
out of x0–x7 at an instruction that works in those registers.

## Linux ABI and code generation

The Linux implementation follows the base
[Arm AAPCS64](https://github.com/ARM-software/abi-aa/blob/main/aapcs64/aapcs64.rst).
It shares instruction selection and allocation with Darwin ARM64 while selecting
Linux symbols, ELF sections, argument placement and variadic state:

- Integers/pointers use x0–x7 and floats/SIMD use v0–v7. Stack arguments occupy
  at least eight bytes. Naturally 16-byte aligned integer/aggregate arguments
  round the general register cursor to an even register. Aggregate top-level
  over-alignment is distinguished from member alignment.
- Small structs and HFAs use registers; large aggregates use caller copies and
  indirect results. Register exhaustion, stack placement and HFA returns follow
  AAPCS64 rather than Darwin's compact stack rules.
- `va_list` is a 32-byte struct with stack, GP/FP save-area tops and signed GP/FP
  offsets. Variadic functions preserve the argument registers. `va_start`,
  scalar `va_arg` (including i128), `va_copy`, passed `va_list` objects and libc
  variadic interfaces are supported. Variadic aggregate `va_arg` remains outside
  the frontend's supported scope.
- Plain `char` and `wchar_t` are unsigned. Target macros describe Linux LP64 and
  binary128 `long double` storage. As on the existing Linux x86 target, long
  double values/arithmetic are diagnosed as unsupported; storage/type
  declarations remain available. SVE builtin types are declaration-only opaque
  types for libc headers; scalable-vector operations are unsupported.
- Baseline ARMv8.0 atomics use LL/SC loops instead of requiring LSE. The
  load-exclusive is `ldaxr` when the ordering acquires and `ldxr` otherwise;
  the store-exclusive is `stlxr` when it releases and `stxr` otherwise. A
  compare-and-swap uses its merged success and failure orderings, and a weak
  one makes a single attempt. An i128 atomic is an `ldxp`/`stxp` loop that
  always ends with a successful store-exclusive, because the load-exclusive
  pair is single-copy atomic only then: a load stores back what it read, so
  it faults on read-only memory, and a weak i128 compare-and-swap also loops.
  TLS uses the initial-exec model and TPIDR_EL0; independent threads get distinct
  storage. Initial-exec TLS in dynamically loaded modules has the normal static
  TLS allocation restrictions.

Both assembly and direct-object output support CFI, DWARF line/type/variable
information, initialized data, BSS and TLS data. ELF metadata/layout/DWARF code
is shared with the x86 ELF writer. ARM ELF TLS variables currently have an
unavailable DWARF location, avoiding an invalid dynamic relocation in debug
data; stepping and ordinary variable locations remain available. Exception
handling on this target is explicitly diagnosed. Existing frontend restrictions
(such as weak attributes) still apply; this is a new target for Keel's supported
C/IR language, not a claim of complete ISO C or Clang compatibility.

## NEON lowering and calling convention

D and Q values use exact-width 8- and 16-byte memory, copies and spill homes.
Packed operations cover arithmetic, comparisons, lane selection, widening and
narrowing, reductions and common permutations; shared legalization supplies
other portable recipes. Exact static ZIP, UZP, TRN and window permutations
select native forms.

Named vectors share v0–v7 with scalar floating arguments; overflow arguments
keep each value's size and alignment, and results use v0. Apple variadic D/Q
values use exact 8/16-byte stack slots, and vector `va_arg` aligns and advances
them accordingly. Homogeneous vector aggregates of up to four members use one
SIMD register per member when the bank has room, and the stack otherwise.
Other aggregates use the indirect-copy and x8-result ABI. Upper SIMD halves are
not assumed preserved across calls.

## NEON intrinsics

`neon_<operation>.RESULT(args...)` is a typed ARM intrinsic. Every operation has
an explicit accepted result type, operand types and arity in
`NeonIntrinsic::operand_types`; x86 rejects these target-specific operations.
Examples include `neon_sqadd.i8x16(a,b)`,
`neon_smlal.i64x2(accumulator,low_i32_vector_a,low_i32_vector_b)`, and
`neon_fcvtzs.i32x4(float_vector)`. Long operands use their low half; narrow
results zero all unused upper lanes. Architecture-defined rounding, doubling,
intermediate saturation, NaN handling and accumulation are those of the named
baseline ARM instruction. FMLA/FMLS take accumulator first, then multiplicands
in written instruction order. They round once; generic multiply/add remains
unfused. Immediate shift and fixed-point forms take a final literal `i32` SSA
constant whose range is verified. The shift is part of the instruction, so a
constant that only such instructions read takes no register. Dynamic counts use
the separate variable shift intrinsics, which interpret the signed low byte of
each count lane; portable shifts continue to mask counts modulo lane
width.

Explicit intrinsics execute with the current FPCR and update FPSR, including
sticky QC and exception flags, according to the named ARM instruction. They are
pinned barriers, conservatively may trap, and retain status effects when their
value result is unused. `neon_read_fpsr.i64()` and `neon_read_fpcr.i64()` read
state. `neon_swap_fpsr.i64(value)` and `neon_swap_fpcr.i64(value)` return the
previous register value and then write the supplied value, following ARM rules
for reserved register bits.

**Portable floating operations retain their pre-existing numerical contract;
their interaction with FPSR is unspecified.** In particular, mixing `vfadd`,
scalar floating arithmetic, or other portable FP operations with an explicit
FPSR read/swap does not make their intermediate exception flags observable IR
semantics. Their scalar or packed implementation and optimization can change
those incidental flags. Clients requiring architectural FPCR/FPSR behavior must
use explicit architectural intrinsics for the operations they observe. Portable
integer saturation remains independently specified to preserve QC.

Baseline half-storage conversions use `i16x8` to carry IEEE binary16 bit patterns;
this does not add optional FP16 arithmetic types or instructions. Numeric/crypto
extensions, SVE and SME remain outside the baseline inventory.

### D transport and structured memory

The six D shapes have 8-byte size and alignment. ARM ordinary memory,
spills, stack arguments, and homogeneous vector aggregate members transfer
exactly eight bytes. Named arguments and results use the low SIMD register
bits. Packed architectural D forms use explicit Q=0 encodings; single-lane
64-bit architectural forms use the corresponding scalar encoding.

For `i8x8`, `i16x4` and `i32x2`, integer splats and comparisons use the
packed D forms. A single-use scalar load can feed `ld1r` directly. A bitcast
between a D vector and an `i64` uses `fmov`, so code can read a byte equality
mask without storing it to the stack.

For a shuffle of two `i64x2` vectors with indices `[0, 2]`, ZIP1 reads
only the low word of each input. If an input comes from a single-use splat
of an adjacent, single-use nonvolatile load, the backend loads eight bytes
directly into a D register. The two loads keep their own addresses and order.

Structured memory operations use the existing `neon_` instruction syntax,
with a vector shape suffix. `neon_ld2`, `neon_ld3`, and `neon_ld4` return
2–4 vectors in structure order; `neon_ld1` returns one. `neon_ld1x2`,
`neon_ld1x3`, and `neon_ld1x4` read contiguous vector lists. Stores take the
address followed by the vectors and have no results. `neon_ldNr` reads one
lane per structure and replicates it. `neon_ldN_lane` takes an address,
N original vectors, and a literal i32 lane index, returning N updated vectors;
`neon_stN_lane` takes the same inputs and returns nothing. N ranges from 1
through 4. All six D and six Q shapes are supported; lane indices are checked
against the shape. Address writeback is an explicit `ptradd` in SSA.

For example:

```text
v2, v3 = neon_ld2.i16x4(v0)
neon_st2.i16x4(v1, v2, v3)
```

These instructions remain pinned memory barriers. They make no alignment or
fault-freedom promise and are not atomic. Full transfers access exactly N
vector widths; lane and replicate transfers access exactly N element widths.
The backend selects native list, interleaved, lane and replicate structure
instructions where their arrangements are legal, retaining exact scalar
legalization for arrangements without a native structure encoding. Post-index recipes
perform the pinned memory access before computing the next SSA pointer with
`ptradd`.

### Scalar architectural forms

Explicit NEON saturation accepts scalar i8/i16/i32/i64 where the scalar
instruction defines that size. Plain variable/immediate shifts accept i64;
saturating scalar shifts accept all four widths. Doubling multiply-high
accepts i16/i32, doubling long multiply/accumulate i32/i64 results, and
saturating narrowing i8/i16/i32 results with twice-width inputs. Raw scalar
FP operations and conversions use f32/f64 and i32/i64 as appropriate. Scalar
pairwise FP results consume f32x2 or f64x2. One-lane D64 forms use these scalar
encodings rather than reserved Q=0,size=64 vector encodings.

Integer SSA values are transferred into and out of low SIMD lanes without
arithmetic conversion. All explicit operations retain pinned FPCR/FPSR
semantics, including when the numeric result is dead. Scalar `neon_fmla` and
`neon_fmls` use architectural fused instructions with accumulator first and
written multiplicand order. Indexed recipes extract a lane then invoke these
pinned operations. Portable FMA does not supply this architectural-status
contract. `neon_frecpx` accepts f32/f64 and one-lane f64 vectors.

`neon_faddv.f32` sums adjacent pairs in an f32x4, then adds the two sums.
NEON uses two FADDP instructions for this reduction.

`neon_sdot` and `neon_udot` take an i32x4 accumulator and two i8x16
operands. The `_lane` forms take a final constant i32 in 0..=3 that selects
a four-byte group from the last vector. Enable DotProd when assembling.
For I8MM, `neon_smmla`, `neon_ummla` and `neon_usmmla` use the same
three vectors as two rows and two columns of eight bytes. USMMLA treats
the rows as unsigned and the columns as signed.

With BF16 enabled, `neon_bfdot` and `neon_bfmmla` take an f32x4
accumulator and two bf16x8 vectors. `neon_bfcvtn`
rounds four f32 lanes into bf16x4. `neon_bfcvtn2` preserves a supplied low half and
rounds four more lanes into the high half.

The Linux AArch64 target rejects these DotProd, I8MM and BF16 operations,
BF16 narrowing and FP16 arithmetic because it assumes baseline Armv8-A.
Both reduced types support baseline loads, stores, bitcasts and selects.

`neon_cls` and `neon_rbit` expose the baseline sign-count and per-byte bit
reversal operations. `neon_mla`, `neon_mls`, `neon_saba`, and `neon_uaba` take
the accumulator first; `neon_sadalp` and `neon_uadalp` consume a same-size
vector of half-width source lanes after the accumulator. Accepted D/Q lane
widths are checked per operation. These architectural intrinsics preserve
FPSR for the integer operations whose instruction definitions leave it alone.

Optional FP16 arithmetic, crypto, SVE and SME are separate from baseline NEON.

## SHA-256 intrinsics

The SHA-256 instructions are pure `intrinsic` calls rather than NEON
operations. They have no memory or FPSR effects, so the optimizer may combine
or delete them.

| IR intrinsic | Instruction | Operands → result |
| --- | --- | --- |
| `aarch64_sha256h` | `sha256h` | `abcd, efgh, wk → abcd` |
| `aarch64_sha256h2` | `sha256h2` | `efgh, abcd, wk → efgh` |
| `aarch64_sha256su0` | `sha256su0` | `w0_3, w4_7 → w` |
| `aarch64_sha256su1` | `sha256su1` | `w, w8_11, w12_15 → w` |

Every operand and result is `i32x4`. The order matches ACLE's `vsha256hq_u32`
family. `abcd` is the state from before the matching `sha256h`. Lane 0 holds
the first word, as `ld1 {v.4s}` loads it.

They require FEAT_SHA256. Every Apple arm64 CPU has it, so Apple targets accept
them, and the integrated assembler permits these instructions in Apple
objects. AArch64 Linux targets do not assume the feature and reject the
intrinsics. x86-64 rejects them. The interpreter does not implement them.

## Calls and copies

On Darwin, Size mode can share identical instruction suffixes before direct
calls from framed functions. The helper keeps constant materialization,
copies, and eligible memory operations in order, then branches to the callee
with the caller's return address. The sequence must save at least eight text
bytes and enter with both linker scratch registers dead. It cannot read NZCV
because a linker veneer can clobber it. Entries for the same callee share a
linker atom and a compact unwind record. Each atom must save at least 12 text
bytes. Interior entry calls carry a relocation to the atom with a byte
offset, so the linker keeps the atom when an entry is live. Functions with
a large dense switch keep their inline call setup.

Size mode can also share repeated straight-line sequences of two or more
instructions in framed functions. A group must save four text bytes, and the
translation unit must save 32 in total. A sequence in a block inside a loop
stays inline, because its call and return would run on every iteration. A
sequence that ends at a direct call can still move into that call's shared
setup, which adds one branch. A new call enters
only when x16 and x17 are dead and the original code needs no incoming NZCV
flags. A linker veneer can clobber those registers and flags. Each helper
keeps SP, FP, and LR intact and has a compact unwind record. Labels, control
transfers, position-dependent instructions, and memory writeback end a
candidate sequence.
When a translation unit records at most 2,048 candidate instructions, call
setup suffixes must contain at least two instructions and straight-line
sequences must contain at least six. The higher minimums avoid adding
branches to short paths in units with a small instruction footprint.
When a function has at least 128 otherwise profitable sequence sites, it
keeps sequences shorter than six instructions inline.

In Darwin Size mode, functions with a large dense switch and an x19-based
frame can share repeated reloads and spill stores that lead to the same
block. A local branch enters the retained sequence in the same function.
The sequence keeps its register assignments, memory access order, and
unwind state.

With `-Os`, constant 16-, 32- and 48-byte copy and move intrinsics can use
the SIMD scratch registers and paired memory operations. All reads precede
the stores, preserving either overlap direction for a move. The lowering
keeps the libc path when the function asks to preserve memory faults.

A struct that travels in registers can stay in them when no instruction needs
its address. Each register then holds one scalar: a member of a homogeneous
float aggregate, an 8-byte struct, or a word of a two-word integer struct.
Other structs keep their stack homes.

- The caller passes the values stored to a private argument home in the call's
  block. Two 4-byte stores can fill one integer register.
- The callee reads immutable byval arguments from their incoming registers.
  This needs pressure scheduling and no large dispatch.
- A result comes back as separate values when every exit stores all of it, and
  the caller reads them when only the call's block loads the result.

Darwin and Linux each check the original argument registers, stack offsets
and copy areas before changing a local signature. Escaping or volatile homes
and arguments passed on the stack keep their ordinary copies.

Base allocation puts call-live values in callee-saved registers, proven
preserved caller registers or spill homes. `CallSiteAllocator` can instead save
GPRs at clobber sites and keep them in caller registers between those sites.
The prologue saves the callee-saved registers the function uses with
`stp`/`ldp` pairs at fixed offsets below x29, and the epilogue restores them
from the same offsets; see [Frame](#frame).

Ordinary returns share epilogues when restoration needs at least
three instructions including `ret`. Each return first moves its results into
the ABI registers. The first return keeps its epilogue; later returns branch
to it. Allocation and tail-call epilogues are unchanged. Debug files, inline
assembly, exception handlers, special entry conventions and `optnone` keep
separate epilogues. Sharing applies at both size and speed goals.

Parallel copies break a cycle by saving one destination in x16; `fmov` moves
a float's bits into x16 and back, so one temporary serves both classes. A
slot-to-slot move goes through x17. Moves are always 64-bit, since narrow
values have unspecified upper bits. A return with several results moves them
as one parallel copy, because a function that makes no calls may allocate
x0–x7. Guaranteed tail calls move their
arguments into registers, run the epilogue and jump with `b` or `br`.
Arguments that would go on the stack, struct arguments and callers that
return a struct are rejected. A function whose only instruction is a direct
`return_call` forwarding its entry parameters in order, with arguments already
placed for the callee, is a single `b` with no frame, under the same rule as
[x86-64](../x86_64/codegen.md#frames). Debug files keep the normal path.

Private Darwin scalar leaves may also use register-only direct Fast tail calls
without a frame. Unused stack declarations and removed vector values do not
exclude the argument register bank; surviving stack addresses, calls, unsupported
instructions, spills, callee saves, debug data and stack arguments still do.
Full allocation places proven terminal trap regions and cold/no-return tail
calls behind ordinary successors before assigning instruction positions.

## Frame

Fast leaves omit the frame record when allocation needs no stack storage or
callee saves and no parameters arrive on the stack. C leaves do the same
with tree selection or at the size goal; the Covers tier keeps their frames.
A struct that stays in the caller's memory, as a result or as a by-value
argument, is only a pointer and needs no frame. One that arrives or returns in
registers has a home in the frame.
Direct register-only Fast tail calls also qualify. Debug files, TLS
getters, frame intrinsics, assembly, exception handling, `optnone`, special
entries and returns-twice keep their frames. The incoming x29 and x30 remain untouched.
This follows [Apple's leaf and tail-call frame exception](https://developer.apple.com/documentation/xcode/writing-arm64-code-for-apple-platforms).
At `-O2` and `-O3`, a function can also return before creating the frame when
an entry tag check guards a single signed 64-bit integer to double conversion
and store. The fallback retains its normal frame. DWARF unwind records
describe both paths.

From `sp` up:

```text
sp + 0              outgoing stack arguments (for the call that needs most)
...                 copies of big structs passed by value
...                 a slot keeping a call's sret address across it
...                 incoming structs that arrived in registers, and a struct
                    result returned in registers
...                 spill slots, 8 bytes each (only as many as needed)
...                 IR stack slots, each at its alignment
...                 padding to 16 bytes
...                 callee-saved FP registers used (d8–d15), in pairs
x29 - 16 * pairs    callee-saved general registers used, in pairs
x29                 saved x29, x30
```

Outgoing arguments must be at `sp` when a call is made. Spill slots come right
after them so `ldr x, [sp, #imm]` reaches them (at most 4095 × 8 bytes).

The usual prologue pushes the frame record with `stp x29, x30, [sp, #-16]!` and sets
x29. It then lowers `sp` once for the save area and the rest of the frame, and
stores pair `k` at `x29 - 16 * (k + 1)`. Without a local frame, the pre-indexed
store of the lowest pair makes that adjustment:

```text
stp x29, x30, [sp, #-16]!       stp x29, x30, [sp, #-16]!
mov x29, sp                     mov x29, sp
sub sp, sp, #(16*pairs+frame)   stp x22, x21, [sp, #-32]!
stp x20, x19, [x29, #-16]       stp x20, x19, [x29, #-16]
stp x22, x21, [x29, #-32]
```

That is the Darwin form. Compact unwind names x19/x20 to x27/x28 and d8/d9 to
d14/d15 as pairs, general pairs first, each with its lower-numbered register at
the higher address. A Darwin frame therefore saves the partner of every saved
register, which gives the frame a compact encoding and no `__eh_frame` entry.
An odd register of the last pair already had 16 bytes, so most frames keep
their size. Half a pair elsewhere would cost 16 bytes and a store and a load,
so the registers are packed before the frame is laid out. The allocator hands
them out in order, and later steps empty some again: a removed argument copy,
a constant (including a null pointer) built at each of its copies, a stack
address or constant folded into every instruction that reads it, whose
definition then emits nothing. An
emptied register is not saved. A register that lowering still writes stays
saved, read or not: an `i128` constant is built even when every reader folds
it. The others are renamed, by a permutation of the allocator's registers
applied to every location, into the fewest pairs. A register the allocator
does not own keeps its place: one that inline assembly clobbers, x19 as the
base register, x28 beside a far spill area. Its pair is saved anyway, so a
renamed register takes the free half of that pair first.
The `.cfi_offset` rules of a pair run from the higher address down, the order
from which the system assembler derives the same encoding.
Linux unwinds from `.eh_frame` alone: it pairs the used registers in ascending
order (`stp x19, x20`), and an odd one out is stored alone in its 16 bytes.

The corresponding epilogue loads each pair from the same place, moves `sp` up to the frame
record and runs `ldp x29, x30, [sp], #16`. No save or restore waits on
another's `sp` writeback, and the restores read memory above `sp`. There are
two forms of the same length:

```text
from x29                        from sp
ldp x22, x21, [x29, #-32]       ldp x22, x21, [sp, #frame]
ldp x20, x19, [x29, #-16]       ldp x20, x19, [sp, #(frame+16)]
mov sp, x29                     add sp, sp, #(32+frame)
ldp x29, x30, [sp], #16         ldp x29, x30, [sp], #16
```

Every callee has just loaded x29 from its own frame record. In the first form
the restores and the new `sp` wait for that load, and so do the prologue and
the frame record of the next call. A loop that makes calls becomes one chain
of stores and loads, and a whole saved pair lengthens it: the store of a pair
forwards to a load only when both registers are ready. In the second form `sp`
depends on no load. Darwin functions compiled for speed use it when `sp` stays
where the prologue left it: no `stack_alloc`, no realigned frame, no inline
assembly. The save area and the frame together must be under 4096 bytes, the
range of one `add`. A pair more than 504 bytes above `sp` is out of reach of
`ldp` and is loaded from x29.

When the fixed Darwin frame has both local storage and saved pairs, and
the frame record fits within 504 bytes of the final `sp`, speed builds
allocate the whole frame with one subtraction. All stores use offsets from
that `sp`, so none needs the new x29. The epilogue loads the record before
releasing the whole frame with one addition. For 16 bytes of locals and one
saved pair the layout is unchanged.

```text
sub sp, sp, #48
stp x20, x19, [sp, #16]
stp x29, x30, [sp, #32]
add x29, sp, #32
...
ldp x20, x19, [sp, #16]
ldp x29, x30, [sp, #32]
add sp, sp, #48
```

The first form does not depend on the size of the frame or on dynamic
allocation. Functions compiled for size keep it, because equal epilogues are
what the outliner shares. Linux functions keep it as well: the second form has
been measured on Apple cores only. On Linux, x29 stays the CFA register until the frame record's
pop, and each restore is followed by its `.cfi_restore`. A function that uses
`stack_alloc` addresses its fixed frame from x19, which dynamic allocation
does not move. A function reads its own stack parameters at `x29 + 16`.

When a used IR stack slot is aligned above 16, the prologue rounds `sp` down
to that alignment after lowering it by the frame size (`mov x16, sp` then
`and sp, x16, #-align`), so every slot offset gives an aligned address. The
frame then has no fixed offset from x29, so debug information addresses its
slots from `sp`, or from x19 with `stack_alloc`.

Both native backends share one IR slot layout. Slots without lifetime markers
come first, in declaration order. Slots with markers follow, largest first,
each at the lowest aligned offset that no slot live at the same time already
uses. Liveness comes from the markers along every CFG edge, including an
invoke's unwind edge. Each slot keeps its own bytes when the module has debug
information, when the function has a returns-twice call, when the slot is an
`AggregateVaArg` home or has a debug variable, or when more than
16 × (marked slots) + 4,096 pairs of slots are live together.
`EmissionOptions::separate_slots` turns sharing off. Lowering never moves an
access across a marker: the loads that fuse into a consumer must sit next to it.

Argument areas may be larger than 4,080 bytes for incoming parameters and for
direct or indirect calls. Loads and stores use scaled immediate offsets when
they fit and form a scratch address otherwise; aggregate copies follow the
same rule for their final narrow pieces. A by-value struct of more than 128
bytes (48 with the Size goal) is copied in a loop of 32-byte steps. Outgoing argument areas still count
toward the allocator's 32,760-byte spill-area bound and the function's
frame-size bound.

## Selection

Tree selection (`crates/keel-codegen/patterns.txt`) covers 32- and 64-bit
multiply-add and multiply-subtract and shifted arithmetic and logic.
Floating multiply-add is never fused implicitly.

Size mode uses `cmn` for signed and unsigned 32- or 64-bit comparisons
against a negative constant whose magnitude fits the immediate encoding.
Subtracting that constant and adding its magnitude set the same flags.

When a branch tests an integer sign or a single mask bit, Size mode and tree
selection use `tbz` or `tbnz` without materializing a predicate. Functions
containing inline assembly keep explicit flag definitions. A target outside the
signed 14-bit instruction range uses an inverted bit test over a long
branch.

Size mode can encode a dense switch as byte indices followed by one
32-bit relative offset per distinct destination. Edges with different
register copies keep separate destinations. The saved bytes must cover
the index load, address adjustment and padding.

Loads and stores name a base register and a constant: a multiple of the access
size up to 4,095 units, or any offset from -256 to 255 (`ldur` and `stur`). A
`ptradd` of a constant that only loads and stores read takes no register. They
address from its base, in any block. In a chain of such steps, each access adds
up the constants from the nearest base that stays in a register. An address
that is also a value, such as a call argument, stays in a register, and so does
one that the steps after it need to come within reach. A step whose source line
differs from that of a reader stays as well. Functions marked `optnone` fold
only a single-use step in the block of its access. A function with a jump table
of 64 cases or more folds a step only when nothing but accesses in its own
block reads it, which leaves the interpreter's loop values in the registers
they had.

When the base of a folded offset is the address of a stack slot, the access
names the field from the frame base, as `[sp, #48]`, if it can encode the
slot's offset plus the field's. A slot whose every use is such an access, or
an access of the slot itself, has no address computed. Where accesses pair, a
field also pairs with a neighbouring slot, since both are named from the
frame base.

Scalar loads and stores can consume a single-use, same-block `ptradd` with an
i64 register offset. A single-use i64 shift is absorbed when its masked count
is zero or log2 of the access size, giving a register-offset address in the
memory instruction. Accesses keep their position and width, including
volatile accesses; atomics and 128-bit and vector accesses keep their own
lowering. Both address leaves are published before allocation, with separate
scratch registers for spilled bases, indices and store values. Shared shifts
stay materialized; shared or cross-block addresses and distinct debug source
lines prevent the fold. A single-use, same-block `sext` or `uext` of an i32
index, under any absorbed shift, becomes an `sxtw` or `uxtw` register offset
that reads the W register. Narrower index extensions are not folded. Stack
offsets depend on the spill frame, so stack address folding is finalized after
allocation.

Size mode and pressure scheduling, which `-O2` and `-O3` select, pair
consecutive scalar loads or stores with the same base and adjacent offsets. Size
mode also pairs vectors. At the other levels they stay single: vector copies
often read data that was just stored, which takes longer when either access is a
pair, and pairs do not copy faster otherwise. A copy between two places that
cannot overlap reads nothing it stored, so its vectors pair at every level
that pairs scalars. The fault flags must permit pairing, and the values must
already have registers. Paired load results occupy distinct registers. Folded
address calculations may separate accesses in IR. A 16-byte by-value argument
passed in two integer registers uses a paired load. Two-word ABI transfers to
and from fixed stack slots are paired, and a 16-byte by-value argument is
copied with one paired load and one paired store. A
register-returned 16-byte struct uses a paired store directly to its fixed
destination when the offset fits. Parallel copies can pair successive integer
reloads from adjacent spill slots. None of these rules applies in a function
with a large dense switch. A paired load takes about four cycles longer to
read a value that was just stored, and interpreters do that in each case.
For the same reason, integer loads outside Size mode do not pair when one of
their words is written anywhere in the function by a store without its
neighbour, as a vector's length is by each push.

Under the same two settings, a run of word copies loads before it stores when
the two places cannot overlap, so that each side can be one pair. A word copy
is an `i64` load whose only use is the store that follows it, and a run copies
consecutive words. Four words move as two vectors. Two words move as a pair of
general registers, which is as small as one vector. On Apple M5, a copy of
words that were just stored, and that are read back as words, takes about one
cycle longer through one 16-byte access than through a pair.

Two places are apart when they are different stack slots, when one is a stack
slot or a by-value argument and the other a pointer the caller passed, or when
they are disjoint ranges from one base. Accesses outside the slot or the
argument do not count, and neither does a range whose end is past the largest
offset. Between two other pointers the first store may change what the second
load reads, so the words keep their order. An odd last word stays a word.

### Covers

Every cover is off at Baseline selection and on at Covers (the `-O0`
default), Trees and Full; selection-stage covers also need tree selection. See
[covers](../../compiler/design.md#covers) for the registry and
`--isel` toggles. `--isel all,-<name>` drops one, and `--codegen-report`
counts the roots each one claimed.

| Cover | Stage | Pattern |
|---|---|---|
| `offset-address`, `indexed-address` | selection | Constant or register offsets in loads and stores |
| `zero-test` | selection | Zero test of an extended compare reuses the compare |
| `aarch64-ubfx` | selection | Shifted low-bit mask as UBFX |
| `aarch64-bfi` | selection | Keep the low bits of one word and insert a second word above them with BFI |
| `aarch64-multiply-shift` | selection | Multiply by a tuned constant as shift and add (see [M5 tuning](#apple-m5-tuning)) |
| `compare-branch` | backend | Single-use compare re-emitted at its branch, at any distance in its block when it reads one register; a zero or sign test that only branches read becomes `cbz`, `cbnz`, `tbz` or `tbnz` at each, in any block; a compare-and-swap flag or i128 compare used only by the next `brif` becomes a branch on the flags the `cas` compare, the LL/SC loop or the i128 compare leaves |
| `aarch64-mask-test` | backend | Test a masked value against zero or use a constant shift as a select condition with one TST on the original bits |
| `aarch64-compare-chain` | backend | Two to four single-use comparisons joined by AND and OR as one CMP and conditional compares |
| `aarch64-select-compare` | backend | Delay a comparison to the one to three selects that read its flags. An i32 or i64 CMP can encode a single-use shift of its right operand |
| `aarch64-abs`, `packed-abs` | backend | Scalar CMP and CSNEG; packed absolute value |
| `aarch64-abs-diff` | backend | Widened absolute difference accumulated as SABAL |
| `aarch64-packed-minmax` | backend | Packed compare and select as min or max |
| `aarch64-extended-add` | backend | Pointer plus or minus a shifted index, also one extended from i32, as one ADD or SUB |
| `aarch64-packed-low-load` | backend | Load used only by a low-half widening or ZIP1, as one 8-byte load |
| `aarch64-extended-load` | backend | Adjacent single-use i8, i16 or i32 load and extension as one LDRSB, LDRSH, LDRSW, LDRB, LDRH or LDR |
| `aarch64-replicate-load` | backend | Load splatted to every lane, as LD1R |
| `aarch64-vector-immediate` | backend | Zero splats and shifts by a splatted constant as immediates |
| `aarch64-widening-add` | backend | Low-half widening added to an accumulator, as SADDW or UADDW |
| `aarch64-add-carry` | backend | Add a zero-extended unsigned overflow bit to an i64 with ADDS and ADC |
| `aarch64-vector-mla` | backend | Adjacent integer vector multiply and add with a single-use product, as MLA on 8-, 16- or 32-bit lanes |

### Apple M5 tuning

`--tune generic` is the default. `--tune apple-m5` selects measured choices
for Apple arm64 without changing the target, ABI, ISA features or IR tier.
With tree selection, i32 and i64 multiplication by 3, 5 or 9 uses
`add r, r, r, lsl #k`; existing multiply-add covers and shared constants are
kept. `crates/keel-codegen/src/tuning/apple_m5.rs` holds the measured ratios: a
rule applies only when the dependency-chain ratio's upper 95% bootstrap bound is
below 1.0 and the parallel-stream median ratio is at most 1.0. The x86 target
rejects M5 tuning.

```sh
keel cc -O --isel-tier full --tune apple-m5 input.i -o output.s
```

`tools/instruction_metrics.py` reports encoding sizes and optional `llvm-mca`
estimates for comparing lowerings; see
[instruction metrics](../../development/testing.md#instruction-metrics). Those
estimates do not drive selection.

## Branches

A `switch` with at least four dense cases, spanning less than three times
their count, becomes a jump table; the rest is a chain of compares.

At `-O2` and `-O3`, an unconditional jump to a block containing only
a dense switch can issue the dispatch after its argument copies. Up to 128
sites per function share the original table and case landing pads.

In a small word-comparison loop, a copy-free conditional backedge branches
directly to the header when neither successor falls through.

At `-Os`, and wherever [block placement](../../compiler/design.md#block-layout-without-a-profile)
is on, up to four register copies of an edge run before the branch when they let
it reach the block of that edge: the back edge of a loop, or an edge that the
other one would jump over.
The other edge must not pass on a register that the copies write, and its block
must not hold a value in one. The copies go in front of a compare that does not
read those registers, because a core can fuse it with the branch. Otherwise they
follow it and leave NZCV alone. When both edges keep their copies, the one whose
block comes next is emitted last and falls through.

An `invoke` copies the arguments of its normal edge after the call and the
move of its results. An unwind edge with arguments gets a label after the
function's last block, `<function>_inst<n>_unwind`, followed by its copies and
a branch to the landing pad. The call-site table names that label. The unwinder
enters there with the exception in x0 and the selector in x1, and with every
callee-saved register as the call left it. Every argument of either edge is
live across the call, so it is in such a register or in the frame. In the
line table the copies have the line of their invoke.

Conditional branches reach ±1 MiB. A function whose code may be bigger
(interpreter loops get there: QuickJS's is about 4 MB from keel) has each one
rewritten as the opposite branch over a `b`, which reaches ±128 MiB. Only
those functions pay the extra instruction. The size is bounded by counting
instructions, so no branch is measured by default.

`KEEL_AARCH64_PRECISE_BRANCHES=1` selects experimental per-branch relaxation
on both structured and text routes. It computes label distances and repeatedly
expands only branches outside the signed imm19 range until no further branch
needs expansion. Data widths count in bytes. Alignment uses maximum padding;
unknown inline assembly boundaries or directives force crossing branches long.
Inline assembly stays opaque: its branches and compound statements are never
rewritten by this pass.
This can conservatively expand a reachable branch. Unconditional branches still
require the assembler/linker to diagnose distances outside their range.

For an ordinary i32, i64 or pointer `brif` truth test that compare fusion does not
cover, the backend emits CBZ to the false destination instead of
`cmp reg, #0` and B.cond. On i32, CBZ on the W register tests the same 32 bits;
on i64 it tests all 64. Far branch relaxation may invert CBZ to CBNZ over B.
A loaded or compared i8 or i16 uses CBZ too, because its definition clears the
upper bits. Other narrow values keep a masked TST, and i128
keeps ORR of both halves and CMP. A function containing opaque inline assembly keeps
CMP and B.cond for every `brif`, because a template can read NZCV without
declaring it. The proof that no other generated sequence reads the removed
flags is documented on `BrifTest` in `crates/keel-codegen/src/aarch64.rs`.

## Integer, float and atomic lowering

Adjacent scalar f32/f64 loads with `notrap` or `trap_ub` proofs can lower to
one `ldp` after allocation. They must read adjacent elements from the same
base with an encodable offset, have distinct register results, and carry no
source locations or volatile flag. Spills and constrained selection keep the
original loads. This combines the two original footprints without an extra read.

With pressure scheduling enabled or in Size mode, a constant that takes at
least two instructions is computed before a loop when every iteration needs it
and the loop makes no calls. For speed, pressure scheduling also moves a
group of two to eight long integer constants out of a guarded block when
that block contains more than half the loop's instructions and the loop has
a dedicated preheader. The block needs at least eight IR instructions per
constant to limit setup cost when the guard skips it. Equal constants then
share a register. Across a
call the constant would take a callee-saved register or a spill slot. In the
same two cases a step such as `p + 8` moves below the last use of `p` in its
block when `p` ends there. The step then reuses the register of `p`, and the
back edge needs no copy.

After allocation, the same two cases place the remaining integer constants and
the addresses of globals of a loop: `aarch64/loop_registers.rs` builds each on
the edge into the loop, in a register that holds nothing anywhere in the loop.
The values that only some iterations read cost at most four instructions at each
entry to a loop. The pass evicts nothing and adds no register to the prologue.
A value stays in the loop when no register is free, when an instruction takes it
as an immediate, when an edge passes it to a block parameter, and when the
address is thread-local. A loop stays as it is when it has a call, an atomic or
an intrinsic, or more than one entry edge. In a loop with 128-bit arithmetic,
which works in `x0`-`x7`, the pass does not use those registers.

A loop that loads or stores a vector also stays as it is. On the Apple M5 the
time of `a[i] += a[i - 16]` over 16-byte elements depends on the length of the
loop and not on where the address is computed. It takes about 1.1 cycles per
iteration in 9 or 10 instructions and 1.4 to 1.7 in 8, also when the two
accesses are to different arrays. Moving two instructions out of the 10 makes
the loop slower. Scalar loops of 7 to 15 instructions showed no such step.

In the same two cases a one-instruction integer constant gets no register when
every use copies it to a call argument, a return value or a block parameter,
and building it at each destination takes no more instructions than the copies
did. The value then needs no register that survives a call.

An integer `select` with an arm of 0, 1 or -1 reads that arm from the zero
register as `csel`, `csinc` or `csinv`, and `cset` when the arms are 1 and 0.

- A single-use i32/i64 add/sub overflow flag feeding a branch, directly or
  through `xor flag, 1`, stays in NZCV and branches with `hs`, `lo` or `vs`.
  Intervening work, extra flag users, debug boundaries, inline assembly and
  custom operand/constraint claims retain materialization. Selected arithmetic
  writes its allocated destination directly. Narrow overflow and multiplication
  retain their separate materialized flag paths.
- An i64 `uadd_overflow` whose sum is dead can supply the carry for an
  adjacent `uext.i64` and `iadd`. ADDS discards the sum into XZR and ADC
  adds the carry to the other word. The flag and extension must each
  have one use. Source locations, operand overrides and opaque inline
  assembly prevent this combination.
- Other overflow flags come from the condition flags (`adds` and `cset hs/vs`),
  from the high half of the product for 64-bit multiplication, and from a
  range check for i8 and i16, computed in 32 bits where it cannot overflow.
- `fcopysign` has no scalar instruction, so it splices the sign bit in
  general registers with `bfxil`.
- On Apple arm64, read-modify-writes and `cas` use the LSE instructions
  (`ldadd`, `ldclr`, `swp`, `cas`…, suffixed `a`/`l`/`al` for the ordering),
  which every Apple arm64 CPU has. `sub` adds the negation and `and` clears
  the complement, since LSE has neither. A constant operand is built negated
  or inverted in a scratch register, and the instruction writes its result
  register directly. A `cas` takes the suffix of the
  merged success and failure orderings, and never fails spuriously, so a
  weak one is the same. Its flag compares the old value with the expected
  one, extended for i8 and i16. An i128 load or store is `ldp` or `stp`,
  which FEAT_LSE2 makes single-copy atomic when aligned: acquire adds
  `dmb ishld` after the load, release `dmb ish` before the store, and
  seq_cst also `dmb ish` after the store. A seq_cst i128 load is
  `ldar; ldp; dmb ishld`: Clang's `ldp; dmb ish` lets the load pass an
  earlier 64-bit seq_cst `stlr`, which a store-buffering litmus test under
  herd7's AArch64 model shows. An i128 compare-and-swap is `casp`, and a
  read-modify-write a `casp` loop. Ordered loads and stores are
  `ldar`/`stlr`; fences are `dmb ishld` (acquire) or `dmb ish`. AArch64 Linux
  targets baseline ARMv8.0 and uses load-exclusive/store-exclusive loops
  instead, ordered as the [target README](README.md) describes.
- An empty template or a single plain block comment with one generic
  register output tied to its only input can move the value directly
  between allocated locations. It preserves the compiler barrier and
  cannot observe NZCV. Fixed registers, register clobbers and executable
  templates keep the usual staging.
- Other inline assembly operands go in reserved registers that no value is
  allocated to. Inputs move in before the template and outputs out after it.
  Clobbering an allocatable caller-saved register makes the asm a call for
  the allocator; clobbered callee-saved registers are saved by the prologue.

## Adding an operation

After the IR steps in
[adding an operation](../../compiler/design.md#adding-an-operation):

1. Add the lowering to the family module: `aarch64/lower_scalar.rs`,
   `lower_memory.rs`, `lower_control.rs` or `lower_vector.rs`, or
   `aarch64/intrinsic.rs` for a target-independent intrinsic. The family
   matches end in a wildcard that panics, so the compiler does not point to
   a missing arm.
2. Reject shapes the lowering does not handle in the preflight checks of
   `aarch64/plan.rs`, with a `CodegenError`, rather than panicking later.
3. Add a fused form only as a [cover](#covers) or a `patterns.txt` rule, so
   Baseline keeps the plain lowering as its reference.
4. Add a program under `crates/keel-codegen/tests/programs/` and run
   `cargo test -p keel-codegen --test run` (eight selection and allocator
   configurations) and `--test asm_snapshots` (`BLESS=1` rewrites the
   snapshots). Add a focused `arm_*` target test when the lowering has
   boundaries such as immediate ranges.

## Tests

```sh
python3 tools/test.py codegen --quick
cargo test -p keel-codegen --test arm_zero_branches
cargo test -p keel-codegen --test arm_indexed_memory
cargo test -p keel-codegen --test arm_constant_division
cargo test -p keel-codegen --test vector_aarch64
cargo test -p keel --test optimization_levels call_sites
```

## Direct emission

`EmissionOptions::backend_mode = BackendMode::CompileSpeed` and CLI `--mode
speed` try a direct scalar emitter before normal selection, liveness and
allocation. Each SSA value has an eight-byte stack home; x9–x11 are value
scratches, and x12 forms large stack addresses. Constants use four fixed
MOVZ/MOVK words. There is no register cache or optional instruction combining.
The structured output carries encoded bytes, and assembly text renders those
bytes with `.byte`.

Arguments and results may be i8, i16, i32, i64 or pointers. The emitter accepts
normal-purpose arguments and scalar results. The first
eight scalar arguments use x0–x7; later arguments use the shared ABI placement
rules, including Darwin packed scalar slots and AAPCS64 eight-byte slots.
Narrow homes keep zero-extended bit patterns; signed operations extend them
explicitly. Single narrow Darwin C results retain their declared `sext` or `uext` ABI
contract. Multiple results use the shared ABI classifier: Fast permits up to
eight integer/pointer results in x0–x7; C permits the existing struct shapes
whose scalar fields occupy separate eight-byte units within 16 bytes. Multiple
results carry no extension attributes. Each returned operand reloads from its
home into its assigned register, including repeated operands. Unsupported ABI
shapes use ordinary code generation.

The supported operations are integer constants, add/subtract/multiply,
AND/OR/XOR, negation, complement, shifts, pointer addition, comparisons,
select, integer extension/truncation, pointer/integer conversions, scalar
loads/stores, fixed stack addresses, branches, block arguments, switches,
explicit traps and returns. Explicit traps emit `brk #1`, matching ordinary
lowering. Variable shift counts may have any supported integer width and are
masked to the operand width. Loads and stores keep their original byte widths,
including unaligned accesses. Lifetime markers do not share or move fixed
slots.

Symbol addresses use the ordinary backend's binding policy: non-coalescable
module definitions use direct page relocations, while imports and exported
weak-ODR definitions use the GOT. Thread-local addresses use ordinary code
generation. A switch emits a linear comparison chain and stages edge arguments
only on the selected edge; case values retain their operand-width bit patterns.

Integer division and remainder use hardware division with explicit `brk #1`
checks. Every zero divisor traps, and signed `MIN / -1` traps at the original
integer width. Signed `MIN % -1` produces zero. Narrow signed operands extend
before the operation, and results return to canonical stack homes.

Normal scalar calls use the same signature boundary: normal-purpose
integer/pointer arguments and results, with no variadic or returns-twice
contract. Call results normalize into separate stack homes before subsequent
instructions. Arguments reload from stack homes into x0–x7 and a reserved
outgoing stack area below those homes; narrow `sext`/`uext` contracts remain
intact. Stack stores write only the declared width, including Darwin packed
narrow slots. Darwin external C calls and indirect C signatures must specify
these attributes for i8/i16 arguments, as in ordinary code generation. Direct
and fallback callees, external calls and recursion share the ordinary calling
convention. Direct calls publish symbolic BL relocations. Indirect calls keep
their target in x9 while staging arguments through x0–x7, x10 and x12, then use
BLR. Calls with explicit operand ABI, aggregate, float or vector shapes use
ordinary code generation.

The `memcpy`, `memmove` and `memset` intrinsics use their ordinary libc
helpers. They load the three arguments from stack homes into x0–x2 and retain
normal LR and unwind handling, including functions whose only calls are memory
intrinsics. The i8 memset value is zero-extended for the helper's int argument;
only its low byte determines the fill. The IR intrinsics have no result, so the
helper's pointer return is ignored. No copy or fill expansion runs here.

Functions with calls save x30 in an aligned frame slot and restore it on every
return. Unwind rules track both the saved and restored LR and every
intermediate SP adjustment, including blocks laid out after an earlier return.
Previously supported leaf functions keep their instruction bytes.

The frame, including value homes, edge-copy temporaries and explicit fixed
stack slots, is at most 16,777,200 bytes, the ordinary backend limit. Larger
addresses split into immediate additions without truncating their high bits;
incoming stack offsets include the entire frame size. Explicit slots may be
aligned to at most 16 bytes. Edge copies stage every source before writing any
destination, including narrow cyclic copies. Branch displacements are patched
within the completed function; out-of-range encodings use ordinary code
generation.

Other unsupported operations, variadic functions, returns-twice functions,
personalities, larger or more aligned frames and modules with debug source
files use the ordinary backend. Eligibility is per function and does not
publish partial bytes. Private-call register-bank proofs are disabled in this
mode so direct and fallback functions share the ordinary calling convention. No
debug or unwind option is silently dropped. Encoded functions retain normal
symbol binding, visibility, alignment, section placement and optional unwind
information, including CFA transitions at each return. `direct_functions` in
the backend report records the number of functions that used direct emission.
