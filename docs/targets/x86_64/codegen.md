# x86 code generation

This page states the x86-64 backend's registers, frame, selection rules and
their limits. Each rule is an x86 backend choice: it changes no frontend,
optimizer, ABI or FP semantics, and memory accesses keep their original
widths, positions and alignment unless a section says otherwise. The backend
is `crates/keel-codegen/src/x86_64.rs` and the modules under
`crates/keel-codegen/src/x86_64/`. Shared selection and allocation rules are in
[IR and backend design](../../compiler/design.md#instruction-selection).

## Registers and frame

The module docs of `crates/keel-codegen/src/x86_64.rs` give the register
roles and the frame layout. The rules that differ from AArch64:

- With 16 general registers, never allocating argument registers would leave
  five. So rsi, rdi, r8 and r9 are allocatable, and a call's arguments move
  into place as one parallel copy (`f(b, a)` with `a` in rdi and `b` in rsi is
  a swap, broken with r11). Several results move the same way, into their
  return registers before `ret` and out of them after a call.
  Bounded allocation and `CallSiteAllocator` with a Compact base prefer ABI
  registers for scalar integer and pointer parameters, arguments and results.
  The scan considers only pool registers that are free and valid over the
  live range. The default pool reserves rax, rcx and rdx. Eligible Bounded
  speed functions can allocate them where their instruction sequences leave
  them free.
- Instructions are two-address (`add d, b` overwrites `d`), and many use fixed
  registers (`div` in rdx:rax, shift counts in cl). Lowering sequences with
  the default register effect use rax, rcx and rdx as scratch. r10 holds
  indirect call targets. Size can allocate r10 in functions where lowering
  leaves it free.
- Bounded speed allocation orders the caller-saved pool as r8, r9, rsi, rdi,
  rdx, rcx and rax. Audited scalar sequences use r10 and r11 for scratch.
  RSP frames also make RBP available as a callee-saved register. When the
  allocator uses it, the prologue saves it and the unwind rows record its slot.
  Scalar calls and returns with ordinary register arguments, copies and edges,
  scalar integer arithmetic and compares, ordinary loads and stores, and
  constants can use the widened pool. Switch dispatch keeps its offset and
  table base in the reserved scratch registers, including replicated dispatch.
  Scalar selects use those registers for reloads when their condition also
  has an audited lowering. Trailing-zero counts use them for the zero-input
  fallback. Variable shifts that use CL reserve
  rcx, and hardware scalar division and high multiply reserve the registers
  they write. Indexed loads and mask tests can reload the base and index
  into r10 and r11. Standalone indexed byte and 16-bit loads keep the
  default register effect. Indexed stores, arithmetic and register comparisons
  keep r10 available for data and reserve rdx for the index. A fused
  comparison reserves it at the branch or select that reads memory.
  Aggregate calls, i128 lowering, atomics, inline assembly, x87 and
  system intrinsics retain the default effect.
- In large dense dispatch functions, Bounded speed allocation retries
  spilled pointers and 32- or 64-bit integers after the linear scan. A
  later eviction can free a register for an earlier value's entire lifetime.
  The retry respects call clobbers and never adds a callee save.
  When many handlers test the same switch block parameter, the allocator
  uses that test count to cap the live-range length penalty. This keeps
  shared state competitive with temporaries used by a single handler.
  The emitter can compare a spilled scalar condition directly to zero
  at the condition's width. It can also
  recreate a local or ABI object's address with `lea` when that address
  has its own spill slot and no other instruction writes the slot.
  When a replicated switch uses a byte as its only key and passes the
  same byte to the handlers as an i32, `movzx` can define both in the
  handler register. The fetch reads the byte before advancing the cursor
  in place. Other uses of the key keep the usual edge copies.
  For a masked i32 opcode widened to i64, the allocator tries to keep
  the mask result and the switch key in the same register. A 32-bit
  `and` already clears the upper bits.
- Outside dense dispatch, Bounded speed allocation can give spilled block
  arguments and parameters a shared stack slot. It considers edges in
  deeper loops first. Every pair of lifetimes in the group must be
  disjoint, and the slot stays reserved until the last member dies.
- An RBP frame keeps fixed slots reachable when a dynamic allocation moves
  RSP. Outgoing arguments start at RSP. Eligible speed-preset functions
  use RSP for the whole frame.
- Under the default `pic` [code model](#code-models), code is position
  independent. Defined symbols are `rip`-relative, and others go through the
  GOT (`@GOTPCREL`) and the PLT for calls. The `small` and `kernel` models use
  absolute addresses instead. Thread-locals use local-exec (`fs:` + `@tpoff`)
  when defined in the module, and initial-exec (`@gottpoff`) otherwise. Code for
  a shared library (`EmissionOptions::shared_library`) uses initial-exec for all.
- The default CPU level is v1; `--cpu-level` and `--target-features` select
  more. Traps are `ud2`.
- Not supported: exceptions, i128↔float conversions, i128 overflow multiply
  and `mulhi`, and `switch` on i128.

Native compiler commands also accept `-march=x86-64`, `-march=x86-64-v2`
and `-march=x86-64-v3` as the corresponding CPU-level baselines. Repeated
`-march` requests use the last baseline; feature edits remain independent.
Do not combine `-march` with `--cpu-level`. Other architecture names, including
`native` and `x86-64-v4`, are rejected. These options require the x86-64 target.

Default register allocation reserves r10 and r11. Eligible scalar leaves in
the Size preset can also allocate r11 and rdx.

At `-O2` and `-O3`, the backend moves 64-bit integer constants that need
a full-width `movabs` out of call-free loops of one or two blocks when
every iteration needs them. Equal constants share a value in the block
before the loop. Larger loops keep the shorter register lifetimes.

Bounded speed allocation can keep one value live across calls when several
blocks convert the same load. A pointer-to-i64 cast in the load's block
can replace later copies of that cast. For byte and word loads, a local
zero extension to i64 with multiple uses can also supply the low 32 bits
in other blocks.

Word-comparison loops align their headers. Interior compare blocks retain
their natural placement so the loop does not execute alignment padding between
its bounds check and the loads. A copy-free conditional backedge branches
directly to the loop header when neither successor falls through.

An unsigned field extraction followed by a power-of-two scale can also
serve a zero test of the original field. The optimizer shares the scaled
value only when the entire field still fits in 32 bits after scaling.

At `-O2` and `-O3`, a jump into a block containing only a dense switch
can run the switch at the jump site after establishing the original block
arguments. Up to 256 sites per function share the switch's jump table and case
landing pads. The original switch still handles incoming conditional edges.

For a chain of switch comparisons, the last match can fall through to the
next block. The final branch then goes to the default on a mismatch. This
requires every edge to be free of argument copies.

Speed-oriented jump tables with at least 32 cases can add default entries
to cover a proven index range and omit the bounds check. Padding adds at
most 64 entries, at most doubles the table, and keeps the table dense.
For these large bounded switches, ordinary ELF functions use eight-byte
code addresses in `.data.rel.ro` and jump through the indexed memory
operand. PIEs apply relative dynamic relocations to the entries before
protecting the section. The kernel code model and COMDAT functions use
four-byte relative offsets.

A switch uses one `lea` to subtract a nonzero minimum into a separate index
register. A 32-bit index wraps modulo 2³² and is zero-extended for the table
load. The unsigned bounds
check still precedes dispatch, and the original input remains available to
the case blocks.

## AVX selection

AVX is opt-in through `x86::Features { avx: true, ..Default::default() }`, the
feature-aware assembler APIs, `FeatureSelector` and `--target-features avx`.
The compiler selects VEX forms for scalar fadd, fsub, fmul, fdiv and fsqrt, and
for packed f32x4 and f64x2 vfadd, vfsub, vfmul and vfdiv. Binary instructions
write the allocated destination directly, including when it aliases the second
source, which removes two-address copies. Packed arithmetic keeps the written
source order; only AND, OR and XOR sources may swap to reach a shorter VEX2
encoding. There is no FMA contraction or reassociation, and min/max, NaN
handling, rounding and saturating conversions keep their
SSE paths. Scalar upper XMM lanes are not IR values.

Scalar f32/f64 absolute values use ANDPS/ANDPD with an aligned, RIP-relative
sign-clear mask. Negation uses XORPS/XORPD with a sign-only mask. Copysign
masks the donor sign before writing the result, then combines it with the
magnitude bits. AVX uses three-operand VANDPS/VANDPD, VXORPS/VXORPD and
VORPS/VORPD. Each function emits at most one 16-byte mask per precision and
mask kind, after its code and
unwind range in the same section, so function-section and COMDAT retention
keep code and masks together. The operations preserve NaN payload bits and do
not alter MXCSR status flags, including with DAZ and FTZ enabled. The Size goal
keeps the integer-register sign-bit sequence instead of adding mask data.

Functions that use 256-bit vectors emit VZEROUPPER before each call and each
return, except when a 256-bit value is passed as an argument or returned in
YMM. Functions limited to 128-bit VEX instructions do not dirty upper YMM state
and get no VZEROUPPER. Functions with 256-bit values use the VEX form of every
SSE instruction that has one, because some cores charge for each switch between
legacy SSE and VEX code while the upper halves are dirty.

When AVX is enabled without AVX2, 256-bit transport (moves, loads and stores)
stays legal, while integer widening to a 256-bit result goes through the shared
lane legalizer so that every result lane is initialized.

## Wide vector registers

VEX packed shifts, 256-bit bitwise operations and AVX2 integer adds and
subtracts write directly to the allocated result. Either input may share
the destination when its lifetime allows. Wide functions reserve SIMD
registers 12–15. Spilled inputs reload into separate registers before the
result is written. Strict v1 and v2 reject wide SSA transport.

Packed shift intrinsics use the full unsigned scalar count. Constant
counts above 255 encode as 255 because both counts saturate every lane.
Variable counts retain all 64 bits.

## 512-bit value transport

With `avx512f`, `i8x64`, `i16x32`, `i32x16`, `i64x8`, `f32x16` and
`f64x8` are 64-byte
SSA values. XMM, YMM and ZMM views share physical registers. Loads, stores,
spills and reloads preserve all 64 bytes, including unaligned addresses.
Frames containing 64-byte aligned slots use a stable, realigned frame base.
Per-function target features determine legality during optimization and codegen.
Accepting a 512-bit value does not enable every AVX-512 arithmetic operation;
portable operations without a native recipe use lane legalization.

AVX512F lowers `i32x16` and `i64x8` add, subtract, bitwise AND/OR/XOR,
scalar splats and 512-bit vector bitcasts directly to ZMM instructions.
Dword multiplication, dword/qword signed and unsigned min/max, and variable
shifts also use native AVX512F instructions. Shift counts are masked per lane
to retain the IR modulo-width semantics. Qword multiplication uses native
`vpmullq` with AVX512DQ and lane lowering with AVX512F alone. These recipes
require no AVX2 permission. Three-operand arithmetic accepts overlapping
inputs and destinations; forced spills use separate reload scratch registers.

For `i8x64` and `i16x32`, bitwise AND/OR/XOR need only AVX512F. AVX512BW
adds native addition, subtraction, signed and unsigned min/max, scalar
splats and word multiplication. Byte multiplication still uses lane lowering,
as do shifts on byte and word lanes.

`f32x16` and `f64x8` add, subtract, multiply, divide and square root use
unmasked packed ZMM instructions under AVX512F. Source order matches the
scalar operations, including subtraction and division. Negation, absolute
value and copy-sign operate on sign bits, preserving NaN payloads. Ceiling,
floor, truncation and ties-to-even rounding use fixed rounding controls.

Portable 512-bit floating minimum and maximum propagate NaNs. Minimum
selects negative zero on a zero tie; maximum selects positive zero. Comparisons
produce canonical all-ones or zero integer lanes. Floating selects treat any
nonzero integer mask lane as true and preserve the selected value's bits.
These recipes use AVX512F without AVX512DQ or AVX2 permission.

Explicit 512-bit `fma` uses AVX512F and rounds once. It does not require the
independent FMA permission used by scalar, 128-bit and 256-bit instructions.
Packed FMA intrinsics with a constant all-ones mask need no mask register.
When the merge value is the first encoded operand, the masked instruction
already preserves inactive lanes. Other merge values require a masked copy.
Ordinary multiply and add remain separate. Other floating operations use
portable lane lowering. C accepts `float` and `double` vectors with
`vector_size(64)`; `immintrin.h` defines `__m512` and `__m512d`.

Signed and unsigned dword widening from `i32x8` or `i32x16` to `i64x8`
selects the low or high eight source lanes. Qword narrowing from `i64x8` to
`i32x8` or `i32x16` truncates each lane; unused `i32x16` lanes become zero.
These conversions require AVX512F without AVX2 or AVX512VL.

Integer `i32x16` and `i64x8` reductions use full-width shuffle trees for
wrapping addition, bitwise AND/OR/XOR, and signed/unsigned minimum/maximum.
Every lane contributes; these recipes require AVX512F without AVX2.

## Shuffles

AVX512F selects arbitrary two-source dword and qword shuffles across all 512
bits, including floating vectors. Indices address the concatenation of both
inputs. Native quarter extraction and insertion preserve scalar lane bits,
including NaN payloads, without requiring SSE4.1 or AVX2. Scalar insertion stages
one 128-bit quarter before replacing it in the original ZMM value.

The 128-bit shuffle selector uses SSE2 encodings for:

- every one-source dword permutation;
- two-source dword shuffles that take the two low lanes from one source and
  the two high lanes from the other, in either order;
- alternating-source dword shuffles, using two `pshufd` and a `punpckldq`;
- all qword permutations, keeping the two-source `shufpd` window;
- byte and word permutations that keep aligned groups of four bytes.

Vector legalization and final emission share this classification. Destructive
two-source shuffles stage both inputs in reserved scratch. The recipes move
bits only, so NaN payloads, signed zeros and MXCSR are unchanged. Other
cross-source dword masks and byte or word masks that split dword groups use the
lane legalizer, and 64-bit vectors keep their existing path.

With AVX2, equal-operand `i32x8` and `f32x8` shuffles whose 128-bit halves use
the same four-dword control select `vpshufd ymm, ymm, imm8`; for example
`[3,2,1,0,7,6,5,4]` selects immediate 27. Other 256-bit masks select one
`vpblendd`, unpack, `vshufps`, `vshufpd`, `vpalignr`, `vperm2i128` or `vpermq`
when it gives the same bytes, and the general `vpshufb` path otherwise. AVX
without AVX2 uses the lane fallback. The path's masks and the other 256-bit
constants follow the function that uses them.

## Vector lowering and calling convention

128-bit values use packed SSE/SSE2 operations or exact scalar lane expansion.
With AVX, 256-bit values use packed operations, conversions, integer
reductions and lane recipes, with scalar legalization where needed. XMM and
YMM views share physical registers. Spill homes and copies keep exact widths.
Functions that need 32-byte local alignment realign the frame and use a
reserved stable base; incoming arguments and unwind state keep the original
frame reference. SysV has no callee-saved SIMD registers, so values live
across calls are preserved by the caller.

Named 128-, 256- and 512-bit arguments share SIMD0–7 with scalar floating
arguments. Overflow slots align to the vector width, and results use SIMD0.
Unnamed 128-bit variadic values use the SIMD save area when available, then
16-byte aligned overflow storage. Unnamed 256- and 512-bit values always use
32- and 64-byte aligned overflow storage. 64-bit vectors are rejected in
`va_arg`.

A single-vector aggregate wrapper uses one XMM, YMM or ZMM register when
registers remain available. MEMORY aggregates use byval/sret. A copy of more
than 128 bytes (48 with the Size goal) is a loop of 32-byte steps, except in
functions without SSE. Wide wrappers
with empty members require explicit `x86_vector_abi(gnu)` or
`x86_vector_abi(clang)` when the producers disagree: GCC uses the vector
register, while Clang uses MEMORY. Untagged ambiguous wrappers are rejected.
The same classification governs direct, indirect and tail calls and returns.
Tagged 512-bit aggregate `va_arg` requires a matching variadic signature and
an uninterrupted local `va_start` provenance proof.

Gather and sign-masked memory operations keep inactive-lane fault
suppression. The byte-mask non-temporal store needs a fully writable 16-byte
destination and emits `SFENCE`. Architectural intrinsics require their
declared features; see [x86 intrinsics](intrinsics.md).

A select with a canonical comparison mask and an exact all-zero splat on
either arm emits AND or ANDNOT, reading operands before defining an aliased or
spilled result. Loaded arbitrary masks keep lane-truth normalization, and
floating negative zero keeps the general bit-preserving select.

## SIMD arithmetic and comparisons

The unsigned `i8x16` compare builds its sign-bit bias with
`pcmpeqd; psllw 7; packsswb`, which yields `0x80` in all sixteen lanes in three
instructions.

`vimul` on `i32x4` selects `PMULLD` when the effective feature set includes
SSE4.1 (v2, v3, or v1 with `+sse41`). Otherwise it uses two `PMULUDQ`
operations, dword shuffles for the even and odd products, and `PUNPCKLDQ`. The
low 32 bits of each product give the IR's modular result for both signed and
unsigned operands.

With SSE4.1, `swiden_low.i64x2` from `i32x4` selects one register
`pmovsxdq`. The source is read before the destination is defined, and spilled
inputs and results use their full 16-byte homes. This selector never folds a
load; the load covers below keep priority.

`vreduce_add` on i64x2 and i32x4 uses SSE2 only. i64x2 swaps qwords with
`pshufd 0x4e` and adds with `paddq`. i32x4 adds opposite halves with the same
shuffle, then adjacent dwords with `pshufd 0xb1`, and extracts lane zero.
Wrapping addition makes this tree equal to a sequential sum for either
signedness. The input is staged in reserved xmm14 and permutations use xmm15,
so allocated inputs are never modified; allocations that overlap SIMD
registers 13 to 15 are rejected. Other reductions, i8 and i16 lanes, 64-bit and
256-bit vectors and FP reductions keep their existing lowering.

## BMI selection

With BMI2, nonconstant SHL, USHR and SSHR use SHLX, SHRX and SARX, so the count
stays in its allocated GPR instead of moving to RCX. The hardware masks 32- and
64-bit counts. For i8 and i16, the count is copied to reserved RCX and masked
modulo 8 or 16, and right-shift inputs are zero- or sign-extended in reserved
RAX. The destination may alias either source. Constant 32- and 64-bit ROTL and
ROTR use RORX; a left rotation negates the masked count. Constant shifts and
variable or narrow rotates keep the baseline lowering.

With BMI1, CTZ uses TZCNT. For i32 and i64 the hardware returns the width for
zero. For i8 and i16 a sentinel bit above the value makes zero return the
narrow width. i128 keeps its existing path. These selections never replace a
compare or consume arithmetic flags.

ANDN and BLSI/BLSMSK/BLSR fusion are not selected. Allocation follows the
unfused IR use graph, so reading through a producer could read a register that
was already reused. The compiler does not select MULX, PEXT or PDEP.

## Scalar compare and select

A single-use scalar comparison can feed a scalar integer or pointer select
directly, without materializing its Boolean result. The pair must be adjacent,
or the comparison may cross one i32/i64 negation or up to four small integer
definitions. Its inputs then stay live until the select. It does not cross
memory accesses, source-location or allocation constraints, or any definition
in a function with inline assembly. Memory-operand comparisons keep their
Boolean result. Up to three selects share one comparison when nothing else
reads it and only ordinary loads and stores stand between them. The result
register holds one arm and CMOV replaces it with the other; reading either arm
preserves the flags.

A float select takes a comparison of its own type the same way. `a < b ? a : b`
and `a > b ? a : b` are MINSD and MAXSD, with their results for NaNs and signed
zeros. Other comparisons build a mask with CMPSD and blend the arms. Without
such a comparison a float select branches around a move.

At `-O2` and `-O3`, an i32 or i64 comparison used only by its branch can
cross one stack-address definition. A register comparison can also cross
one scalar integer constant on the same source line. The backend keeps the
operands live and emits the comparison after the constant, so zeroing an
edge argument with XOR cannot overwrite the flags used by the branch.
In size mode, a register-only i64 comparison can feed a branch across up to
four stack lifetime markers without crossing a source line. The same applies
to i32 comparisons when the function requires a frame pointer. Selected memory
comparisons still read within the original lifetime.

## Memory operand folding

Tree and Full selection fold some loads into their consumer. Every fold except the
tested byte keeps the load's byte width, and all keep its position in the IR effect order. None assumes
alignment, `notrap` or dereferenceability, and none crosses another
instruction with effects. Integer volatile and atomic accesses, shared results,
cross-block pairs and functions with source locations or debug variables keep
the separate load. Selection without trees and AArch64 are unchanged. Each fold is
a named [cover](../../compiler/design.md) that `--isel all,-<name>` turns off:
`x86-compare-memory`, `x86-binary-memory`, `indexed-address`,
`offset-address`, `x86-packed-wide-load`, `x86-mask-test`,
`x86-extended-load` and `x86-packed-low-load`, in the order listed below.

The `x86-memory-increment` cover combines a load, an immediate arithmetic
or logic operation and a store to the same address into one unlocked memory
instruction. Both accesses must permit combining. Bounded speed code can
also cross independent integer additions or subtractions, such as a loop
counter update. In both Speed and Size, a following branch can test the
updated value with the zero flag or test the original value with the
borrow flag after subtracting one.

- **Integer compare RHS.** An adjacent single-use i8, i16, i32 or i64 load that
  is the right operand of an integer comparison becomes
  `cmp register, [address]`. Operand order, and so every signed and unsigned
  condition, is kept. Compare/branch fusion moves the address leaves to the
  branch.
- **Arithmetic RHS.** `iadd`, `isub`, `and`, `or` and `xor` at i8 to i64, and
  `imul` at i16 to i64, may take an adjacent load as the right operand.
  Subtraction keeps `lhs - loaded_rhs`. Narrow results are zero-extended
  explicitly. When the result and lhs coalesce, that register is the
  accumulator; otherwise the accumulator is reserved RAX and the result is
  copied only after the memory read, so a destination that overlaps an address
  leaf cannot destroy the address first. A load shared by two consumers stays
  one materialized read.
- **Scalar float operand.** `fadd`, `fsub`, `fmul` and `fdiv` at f32 and f64
  read a single-use load of their right operand from memory. `fadd` and `fmul`
  also take the left one. Up to three instructions can lie between the load
  and the operation: constants, other loads and arithmetic that cannot trap. A
  volatile load folds only when nothing but constants lies between.
- **Tested byte.** A mask test of a wider load whose bits lie in one byte reads
  only that byte.
- **Indexed addresses.** A single-use same-block `ptradd` with an i64 offset
  becomes `[base + index * scale + displacement]` at a scalar load or store of
  1, 2, 4 or 8 bytes. A preceding single-use `ptradd` in the same block can
  supply a signed 32-bit field offset when `offset-address` is enabled.
  A single-use i64 shift supplies scales 1, 2, 4 or 8 after masking its
  count modulo 64. With full allocation, two indexed accesses in the same
  block can also share a shift. Both use the unshifted index directly when
  no other operand needs the shifted value. An indexed access to a stack slot
  uses the frame register as its base. A memory update folds before its
  address, so it can take an indexed one. Address reloads use reserved RCX
  and RDX. Atomic, 128-bit and vector accesses are excluded.
- **Debug stack fields.** Optimized functions with debug variables can use a
  frame-relative address for a scalar field whose entire access fits in the
  stack slot. The stack address, constant offset and `ptradd` must have no
  source location. A shared address must satisfy these checks at every use.
  Each load and store keeps its source position so a debugger can change
  the field between accesses.
- **Constant vector offsets.** With tree selection and full allocation, vector
  loads and stores can use a signed 32-bit displacement directly. A shared
  `ptradd` folds only when all its uses can take the address. This keeps
  each access at its original width and position. Variable vector indices
  and split `i128` accesses stay separate. The AVX2
  `load.i32x4; swiden_low.i64x4` cover can also use a single m128 operand
  on `vpmovsxdq`.
- **Mask tests.** An i32 or i64 `and` with a literal mask becomes TEST when its
  only use, in the same block, is a branch, a select, or an Eq or Ne compare
  against zero. TEST has the narrowest width that preserves the zero result. Only
  Size uses 16 bits, because an imm16 stalls the instruction decoder.
  A single-use ordinary load may feed a branch's TEST memory operand when it
  is adjacent apart from constants and the immediate fits the load's width.
  The memory operand reads the full original width.
  Only constants may sit between AND and its sole user. Selection runs before
  compare/branch/select fusion. A branch can also use a register-register
  TEST when a 64-bit mask does not fit an immediate and comes from another
  block. Shared AND results keep the AND.
- **Unrolled byte range checks.** For speed, Keel can replace successive
  pointer increments with fixed offsets when the checks share one failure
  block. Each byte load stays after the preceding branch. The success path
  advances the pointer once for the whole run. On failure, the branches
  enter a sequence of increments at different points so the pointer names
  the first failing byte. Keel skips this change if another branch can
  enter a step or share the final increment.
- **Byte matches.** For `x = word ^ load.i64(ptr)`, a branch on
  `(x - 0x0101010101010101) & ~x & 0x8080808080808080` can use SSE2
  `pcmpeqb` and `pmovmskb`. The load still reads eight bytes. Both `movq`
  instructions zero the upper eight lanes, so the branch tests only the
  low eight mask bits. Subtraction can propagate a borrow into a neighboring
  byte. The two methods agree on whether any byte matches, but individual
  mask bits can differ. Other uses of the intermediate results keep the
  scalar sequence. Small call-free loops with this comparison follow the
  same 32-byte header alignment policy as word-comparison loops.
  In integer leaf functions, a short scan can keep the search word in
  XMM13 across iterations. After allocation Keel checks that the loop
  has a single backedge, no other branch into the loop body and no
  update to the search register. It moves the word into XMM13 before
  the aligned header and uses XMM0 for the loaded bytes. The shorter
  encodings save two REX prefixes in the common case.
  When the pointer advances by eight bytes and an unsigned 64-bit count
  drops by eight, Keel can check the length once per 64-byte group.
  It loads each word at a fixed offset and branches on a match before
  loading the next word. A match restores the pointer and count for that
  word. Short inputs and remaining words use the original loop.
- **Signed loads.** An ordinary i8, i16 or i32 load followed by a sign extension
  to i32 or i64, with one use of the loaded value and identical source locations,
  becomes one `movsx` or `movsxd` with a memory operand. The address is read
  before the destination is written, so they may alias.
- **Signed dword widening loads.** With SSE4.1, the adjacent chain
  `load.i64; vsplat.i64x2; bitcast.i32x4; swiden_low.i64x2` with single-use
  intermediates becomes `pmovsxdq xmm, m64`.

Outside Size, the other nonzero scalar float constants are also read from
memory. A function's literals follow its code, like its sign masks. Size builds
them in a general register.

## Covers

Every cover is off at Baseline selection and on at Covers (the `-O0`
default), Trees and Full; selection-stage covers also need tree selection. See
[covers](../../compiler/design.md#covers) for the registry and `--isel`
toggles. `--isel all,-<name>` drops one, and `--codegen-report` counts the
roots each one claimed. x86 runs the shared covers `offset-address`,
`indexed-address`, `zero-test`, `compare-branch` and `packed-abs`, and these.
On x86, `compare-branch` also turns a compare-and-swap flag used only by the
next `brif` into a `jne` on the ZF that `lock cmpxchg` leaves.
In Size, a supported inline memory `btq`, `subl`, or `subq` followed by a
sole-use branch can branch on CF for the bit test or ZF for subtraction.
One intervening Eq or Ne comparison against zero is also supported when it
is used only by that branch.

| Cover | Stage | Pattern |
|---|---|---|
| `x86-division-remainder` | selection | `x - (x / y) * y` reads the division's remainder |
| `x86-lea-mul3` | selection | `x * 3 + c` as one LEA (see below) |
| `x86-scaled-shift-count` | selection | Double a masked shift or rotate count with one LEA |
| `x86-binary-memory`, `x86-compare-memory` | selection | Adjacent load, or a nearby float load, as a memory operand (see [memory operand folding](#memory-operand-folding)) |
| `x86-memory-increment` | backend | In-place immediate update, optionally followed by a branch on its flags |
| `x86-mask-test` | backend | single-use literal `and` in a zero comparison, branch or select |
| `x86-select-compare` | backend | Single-use scalar compare re-emitted at its select (see [scalar compare and select](#scalar-compare-and-select)) |
| `x86-packed-positive`, `x86-packed-sign` | backend | i64x2 positive filters, clamps and sign selects |
| `x86-packed-and-not` | backend | single-use packed complement consumed by an AND, as `pandn` |
| `x86-float-literal` | backend | Single-use float constant as the memory operand of `fadd`, `fsub`, `fmul` or `fdiv` |
| `x86-wide-extend` | backend | `i128` add, subtract, multiply or logic that reads a `uext` operand before its extension. A 64 by 64-bit product is one `mul`, or one `imul` for `sext` |
| `x86-wide-extract` | backend | `trunc` of an `i128` right shift by a literal |
| `x86-packed-low-load`, `x86-packed-wide-load`, `x86-extended-load` | backend | Widening loads |

### Doubled shift and rotate counts

When the next shift or rotate is the only user of `(x & mask) << 1`,
`x86-scaled-shift-count` can emit `lea` for `x + x`. The hardware reads the
low five count bits for i32 data and six for i64 data. Doubling supplies a
zero bit, so the mask must preserve the low four or five bits of `x`,
respectively. The shifted value determines this width even when the count
has a different type. The masked value must also have a single use in the
same block. Functions with debug locations, debug variables or opaque flag
access keep the original sequence.

### LEA for multiply by three plus a constant

`x86-lea-mul3` selects `iadd(imul(x, 3), C)`, with either operand order at
both nodes, for modular i32 and i64 only. The product must have exactly one
resolved use, belong to the root block and have no distinct explicit source
line, and the root result must not be an alias. i32 factor and displacement
constants are reduced modulo 2^32; an i64 displacement must fit signed disp32.
Factors five and nine are not selected.

The emitter loads the input once and emits `LEA r32/r64, [r64 + r64*2 +
disp32]`. The 32-bit destination truncates the effective address and zeroes
its upper half, as other i32 results do. LEA neither accesses memory nor
touches flags. `tests/fixtures/bridge_madd.ir`, extracted from the optimized
x86-64 output for `recurrences.c`, checks that tree modes select LEA and
Baseline keeps IMUL and ADD. On x86-64 Linux a test also links the direct
functions against a Clang `-O0` oracle and runs them. No runtime gain is
claimed for this cover.

```sh
cargo test -p keel-codegen --test x86_scalar_selection -- x86_lea::
```

## Code models

`--code-model MODEL`, `--code-model=MODEL` and `-mcmodel=MODEL` select how
symbol addresses are materialized on `x86_64-unknown-linux-gnu`. They do not
change C layout, the ABI, CPU features, optimization or unwind emission.

| Model | Symbol address materialization | Contract |
|---|---|---|
| `pic` (default) | RIP-relative definitions; GOT-bound external addresses | Position-independent userspace. Relative references must fit their encoded reach. |
| `small` | Zero-extended 32-bit absolute addresses (`R_X86_64_32`) | Static low-address image; addresses fit unsigned 32 bits and direct calls stay reachable. |
| `kernel` | Sign-extended 32-bit absolute addresses (`R_X86_64_32S`) | Static image in the top 2 GiB; direct calls stay reachable. |

`small` and `kernel` reject `--link-intent shared`, and `kernel` rejects
userspace TLS. `medium` and `large` are rejected; a large model would also need
distant calls, constants and tables. Linkers diagnose relocation overflow
rather than truncating.

Under the Size goal, a load that is the only use of a kernel symbol's address
can encode the symbol in its memory operand with the same signed relocation.

## Stack alignment

The default x86-64 call boundary is 16 bytes. On `x86_64-unknown-linux-gnu`,
`keel cc` and `keel compile` accept Clang's `-mstack-alignment=8` and GCC's
`-mpreferred-stack-boundary=3` to select the Linux kernel's 8-byte boundary.
`-mstack-alignment=16` and `-mpreferred-stack-boundary=4` select the default
boundary explicitly. The last alignment flag wins.

This setting controls the minimum incoming and outgoing call alignment.
Outgoing stack arguments and local storage can require stronger alignment.
Arrange matching call boundaries across translation units and assembly callers.
The setting is independent of `--code-model` and is applied when emitting
assembly or an object.

## Atomics

`lock cmpxchg`, `lock xadd` and `xchg` are full barriers on x86, so only a
seq_cst store (`xchg`) and a seq_cst fence (`mfence`) depend on the
ordering. A compare-and-swap's flag is `sete` on the ZF that `lock cmpxchg`
leaves, or a fused `jne`. An add, sub, and, or or xor whose old value nothing
reads is one locked instruction.

i128 atomics need CX16 (`--cpu-level v2` or `--target-features cx16`, or a
function's own `target_features`); without it they are rejected. Every
form is `lock cmpxchg16b`, with the address in r11 and RBX saved to a frame
slot around it; the prologue pushes RBX, so a fault there unwinds. A load
exchanges zero with zero, which writes, so it faults on read-only memory.
A store and a read-modify-write loop until the exchange succeeds. With AVX,
an aligned 16-byte `vmovdqa` is atomic, so loads and stores use it instead
and write nothing they only read; a seq_cst store adds `mfence`.

## Two-word aggregate wrappers

The backend keeps small straight-line wrappers in SSA when their System V ABI
is identical to a pair of integer words, which removes argument snapshots and
return-buffer copies. Admission requires a single block, one direct call and a
complete two-i64 result in rax and rdx. Byval layouts must be exactly
`[2 x i64]` or `{i64, i64}`, and every original argument location must equal
the proposed i128 location, including register-pair rollback, stack offsets
and stack alignment. Only private stack homes and incoming byval copies may be
accessed, and every observed word must be initialized. External memory
accesses, captured addresses, several or indirect calls, variadic calls, frame
observers and debugger-visible functions use ordinary lowering. The temporary
i128 function never replaces the public module function.

Small acyclic C leaves also keep `[1 x i32]` or `{i32}` aggregate inputs and
results in registers when the SysV locations match those of scalar `i32`.
Each accessed field must have an exact, non-volatile load or store and a
known value on every incoming path. Calls and escaping home addresses retain
ordinary lowering.

Aggregates of only `float` or `double` members use registers the same way when
their size is 8 or 16 bytes. Each XMM register is one f64 value in the backend's
signature, so two `float` members share one. Arguments, results and private
homes at call sites all qualify.

Incoming eight-byte byval copies in argument registers can also supply scalar
loads directly. The backend checks the ABI locations of all parameters and only
removes the copy when its address stays private and every access is a
non-volatile load within a register word.

Ordinary C calls also pass two-word integer arguments directly from SSA when
each copy is a private 16-byte slot with both words stored in the call's block.
For a pair spilled as a unit before a later scalar claims the last integer
register, the caller places register arguments first and preserves the order
of stack arguments. It checks every register and stack offset against the
original layout, including unchanged arguments. Captured, volatile or partly
initialized copies use ordinary byval lowering. The callee still receives the
original System V ABI.

## Frames

The SysV backend omits the frame for `cc(fast)` leaves and `cc(c)` SIMD
leaves. Scalar C leaves also omit it with tree selection or at the size
goal; the Covers tier keeps their frames. An eligible function needs no
stack storage, incoming stack arguments, callee-saved registers,
special-purpose parameters, TLS addresses, debug files or exception
personality. Calls, including helper calls for wide division and
software FMA, intrinsics, inline assembly and exception instructions keep the
frame.

A single-block function that contains only a direct `return_call`, where each
argument forwards the matching entry parameter, is a single `jmp` when the
arguments are already placed for the callee. That holds for an identical
signature, and for `cc(c)` and `cc(fast)` signatures with the same scalar or
pointer parameter and result types whose callee needs no extension the caller
lacks. Debug files, variadic signatures, `returns_twice` and exception
personalities keep the normal path.

A frameless function leaves `rsp` and `rbp` unchanged. Its CFA is `rsp + 8`,
with the return address at `CFA - 8`, and the assembler still emits an FDE.
Wide-vector stack alignment and vector spills keep frames.

Bounded allocation also omits RBP and alignment padding in eligible leaves
whose only stack use is saving callee-saved registers. The CFA follows RSP
through the saves and restores.

Parallel copies use reserved `r11` for integers and `xmm14`/`ymm14`/`zmm14` when SIMD
locations take part, keeping every lane through a copy cycle. Memory-to-memory
transfers use `xmm15`/`ymm15`/`zmm15`. Ordinary 128-bit vectors do not reserve a stack
copy temporary; wide-vector, F80 and intrinsic recipes keep one.

At `-O2` and `-O3`, functions with a fixed stack pointer can omit RBP setup.
RSP addresses local slots, spills and a preallocated outgoing argument area.
Incoming stack arguments start at the CFA, including stack arguments copied
back to the caller's area for a tail call. The unwind rows follow RSP through
each save, restore and fixed stack adjustment. Call sites keep SysV alignment.

An entry comparison of an i32 or i64 register argument with an immediate
can run before the frame setup. One edge must tail-call a function with
the same argument placement and pass every parameter unchanged. The other
edge must fall through without any register moves. Only that path saves
registers and allocates the frame.

Debug information, an explicit frame-pointer requirement, dynamic allocations,
stack realignment, frame or stack observers, calls that return twice, inline
assembly, and the kernel code model keep the frame pointer. Intrinsics with
target-specific stack effects also keep it. A caller whose frame is inspected
by a nonzero-depth frame or return address builtin needs a frame pointer.

With these presets, a direct call to a private, inlineable function that only
returns its own frame address as an integer can use `rsp - 16` at the call
site. This accounts for the SysV return address and the callee's saved RBP.
The call's register allocation and stack alignment stay in place.

## Size emission

`keel cc -Os` and `keel compile -Os` select size-oriented x86 emission in
addition to the Size IR pipeline:

- Omit implicit 16-byte function alignment and 32-byte loop alignment.
  Explicit function alignment stays a lower bound.
- Omit RBP setup in eligible functions with no stack storage, stack arguments,
  debug information or stack observers. Use RSP-relative unwind rows for
  callee-saved pushes and pops. Add a single padding push when calls need it.
- Leave one or two integer or pointer results in their ABI registers when an
  adjacent return forwards them in order and the allocator emits no transfers
  between the call and return. An adjacent branch can also test a scalar
  call result in RAX when the result has no other uses.
- Pass two-word by-value arguments from SSA when the physical ABI assignments
  match. Size can load the remaining pairs in argument order when the rewrite
  covers every by-value argument at the call. For pairs left as memory
  operands, Size can load both words directly into the ABI registers. The
  parallel copy preserves the address until both loads have used it.
- Omit unused call-alignment padding in leaves with no calls, local storage,
  stack observers, TLS helper, debug information or stack realignment.
- Use a short RSP-relative displacement for eligible fixed-frame accesses.
  Unwinding and inline assembly operands keep using RBP for these frames.
  Fold constant offsets from stack slots into their memory operands, and
  prefer callee-saved registers that need fewer address bytes.
- In eligible frames with several spill slots, place declared stack objects
  below the spills so more spills fit in a signed one-byte RBP displacement.
  The outgoing call area retains its ABI layout.
- Recenter RBP when the emitted stack accesses save enough displacement
  bytes to pay for the prologue and epilogue changes. This requires a frame
  with no explicit frame-pointer requirement or observable frame address.
  Unwind rows describe the original caller frame from the new base.
- Combine single-use integer masks compared with zero into `test`. Use the
  narrowest width that preserves the zero check and keep wide masks that
  cannot use a sign-extended immediate on the ordinary path.
- Branch on the flags of an addition, subtraction or logical operation
  instead of testing its result again, when every reader of the flags needs
  only those the operation sets like the test. The Fast allocator only does
  this for logical operations.
- Use `neg` for a multiplication by minus one.
- Use `test reg, reg` for comparisons of a register with zero when the
  function has no inline assembly or explicit FLAGS observers.
- Use `movzx` for masks that retain exactly a low byte or word when
  the function has no inline assembly or explicit FLAGS observers.
- Encode eligible 32-bit arithmetic and comparisons with a signed byte
  immediate when sign extension gives the original 32-bit operand.
- Fold [memory updates](#memory-operand-folding) and branch on their flags.
- Use `inc` and `dec` for in-place unit adjustments of 32- or 64-bit
  registers in functions without inline assembly or an explicit FLAGS region.
- On targets without BMI1, use a single `bsf` for a 32- or 64-bit trailing
  zero count when the incoming edge proves its operand nonzero.
- Use one-byte `pop rbp` when a fixed empty frame leaves RSP at the saved
  frame pointer. Use one-byte `leave` when RSP also needs restoring and
  there are no other callee-saved registers to restore. Pop other saved
  registers directly when RSP already points at them.
- Share one return epilogue when it is longer than a near jump and the function
  saves registers and has several returns.
- Remove dead register writes after allocation when a later write in the
  same straight-line sequence replaces the value before it is read. A load
  into a temporary can write the following copy's destination directly.
  A zeroing idiom can also write that destination directly when the
  temporary dies.
  Straight-line consumers can also read the original register when the
  copy's destination is dead at the end of the sequence and the replacement
  encodings save bytes. Register liveness across direct branches and SysV
  calls can prove that the copy is dead on every continuation. Transfers
  with unknown register effects preserve all live inputs. Functions with
  exception handlers or calls that can return twice use straight-line
  information. The result registers for the function's actual calling
  convention stay live at return. A register copy can use a 32-bit encoding
  when its upper bits are dead or its source already has zeros there.
  A known zero extension also lets Keel remove a repeated extension.
  When a register already fits in a byte or word, a register XOR or OR
  followed by a mask to that width can write just the low byte or word.
  The upper bits stay zero. The mask's flags must be dead. An intervening
  immediate shift may update a different register, as in a table lookup.
  The original register can supply reads through a 32-bit copy when they
  use only its low bits, or when an earlier write already cleared its high bits.
  A load into a dead temporary can also supply a nearby instruction's
  memory operand when that encoding saves bytes and reads the same width.
  This includes a sign- or zero-extending load when the consumer reads only
  the original width. Intervening instructions must be nonfaulting register
  work that leaves both the temporary and the address untouched.
- Track the physical input registers of each typed call in the late copy
  pass. This includes the indirect target, hidden result pointers and the
  variadic count in AL. Integer arguments and results of up to 32 bits
  use 32-bit register copies. Simple scalar callers can allocate RDX
  when none of their instructions needs it as a scratch register.
- Compare an ordinary single-use load directly with zero when its only
  consumer is a nearby truth branch. The compare reads the exact width of
  the load, including when a sign or zero extension lies between the load
  and the branch.
- Reuse known register constants within a straight-line sequence after
  allocation. Use a register operand, a copy, or LEA with a signed byte
  displacement when the replacement encodes in fewer bytes.
- Remove a copy when its producer can write the destination directly.
  The search can cross independent register assignments that leave both
  registers untouched.
- Omit integer division checks when the divisor's defining operations
  rule out zero or minus one. A signed float-to-integer conversion on
  the true edge of an ordered upper-bound comparison can use CVTT alone.
  The comparison and conversion use the same value, and the conversion
  must precede any instruction that can change the floating-point environment.
- Reuse register values for loads from private spill homes and drop repeated
  writes of the same value. The tracked contents last across untaken branches
  and labels that code only falls into, and end at every other label.
  Overlapping stores and calls invalidate them. A store through a pointer
  does not, unless the function computes the address of a spill home.
  Functions that read the
  frame address, save the stack pointer, or preserve memory faults keep
  their spill accesses.
- Merge identical tails after register allocation in fixed-frame functions
  and some large dispatch functions with dynamic stack allocation. Both use
  RBP for unwinding. The removed copy must cost more than its replacement
  jump. Keel charges two bytes in a fixed frame when a conservative distance
  bound guarantees a short jump. In a dynamic frame, Keel charges for near
  jumps and shares only tails that can fall through to their destination.
  Other paths to that block skip the shared instructions.
  The assembler recomputes named RIP-relative address calculations at the
  shared site.
  Eligible tails can share direct calls to the same symbol. Functions that
  may call a `returns_twice` callee or preserve memory faults keep their
  original call sites.
- Share repeated setup for direct and register-indirect calls across functions
  in the same text section. The helper sets up the arguments and jumps to the
  callee with the original return address. It can use named RIP-relative and
  register-based address calculations. It adjusts fixed, nonnegative RSP
  displacements for the return address. RBP-relative loads require an
  established frame base and an address at or above the allocated stack floor.
  The helpers share one unwind range. Groups that include loop sites must save
  at least 16 bytes, and groups outside loops must save at least four.
  Functions with large dense switches keep their inline call setup.
- Share repeated straight-line sequences of at least 17 instruction bytes
  when the translation unit saves enough code to pay for the calls and returns.
  The second round runs outside loops and can also use frameless functions.
  It requires four bytes of savings per
  group and 32 bytes across the translation unit. It adjusts fixed, nonnegative
  RSP displacements after the call pushes a return address, counting any change
  in their encoding size, and can move named RIP-relative address calculations.
  RBP-relative memory requires an established frame and an address at or above
  the allocated stack floor. The helpers share one unwind range.
- Keep a direct or indirect scalar call's result in RAX when the next
  instruction returns it under the same ABI and no allocator transfer intervenes.
- Materialize single-use constants and symbol addresses directly in memory
  libcall argument registers. Symbol addresses follow the selected code model.
  Stores of a symbolic pointer directly to memory use the kernel model's
  sign-extended 32-bit relocation.
- Use signed 16-bit offsets for local jump tables when the maximum encoded
  distance to every destination fits. Large offsets and shared dispatch
  replicas keep the ordinary 32-bit entries. When many entries repeat, use byte
  indices into a table of distinct offsets if the tables and extra load save
  space.
- For a small dense switch at a loop header, use at most two direct equality
  or range tests when the cases share destinations and edge copies. An
  unmatched value takes the original default edge.
- For a large i64 constant whose complement fits in 32 bits, compare the
  assembler's exact encodings of `movabs` and `mov r32, complement; not r64`.
  Choose the latter only when smaller. Both forms preserve flags, including
  when rematerializing an operand before a conditional move. Constants that
  already fit a zero-extended or sign-extended 32-bit move keep that form.

With tree selection, Speed also reuses spill loads and constants, forwards
copies, removes dead writes, shortens 32-bit copies and extensions, and
folds loads after allocation. The other items in the list stay size-only.

Both Speed and Size omit `test reg, reg` immediately after `and`, `or` or
`xor` writes the same register at the same width. Only comments may
intervene. A label can introduce another path with different flags.
Testing a narrower result can also change the condition. For example,
when `eax` holds 256, `test al, al` sets the zero flag and `test eax, eax`
clears it.

Leaf-frame removal can shorten frame-pointer backtraces, and these choices can
cost runtime. Call sites keep SysV alignment. The last `-O` preset selects the
codegen goal; `--opt-tier` and `-p` override IR passes independently. For
example, `-Os --opt-tier none` keeps size emission, whereas `--opt-tier size`
alone changes only IR passes. The goal is not serialized in IR; apply it again
when compiling an IR file. Library callers set `EmissionOptions::goal` to
`CodegenGoal::Size`; the default is `CodegenGoal::Speed`.

## Adding an operation

After the IR steps in
[adding an operation](../../compiler/design.md#adding-an-operation):

1. Add the lowering to the family module: `x86_64/lower_scalar.rs`,
   `lower_memory.rs`, `lower_control.rs` or `lower_vector.rs`, or
   `x86_64/intrinsic_family.rs` for a target-independent intrinsic. The family
   matches end in a wildcard that panics, so the compiler does not point to a
   missing arm. Feature-gated forms (AVX, AVX-512, BMI) check the function's
   `x86::Features`.
2. Reject shapes the lowering does not handle in `unsupported` in
   `x86_64.rs`, which `plan::preflight` calls, rather than panicking later.
3. Read every operand before writing the destination, since a result may
   share an operand's register.
4. Add a fused form only as a [cover](#covers) or a `patterns.txt` rule, so
   Baseline keeps the plain lowering as its reference.
5. Add a program under `crates/keel-codegen/tests/programs/` and run
   `cargo test -p keel-codegen --test run` and `--test asm_snapshots`
   (`BLESS=1` rewrites the snapshots). Native execution needs x86-64 Linux;
   elsewhere, export the programs with `KEEL_TEST_EXPORT_DIR` as described in
   [testing](../../development/testing.md#native-x86-64-programs-on-another-host).

## Tests

```sh
cargo test -p keel-codegen --test x86_scalar_selection x86_c_leaf::
cargo test -p keel-codegen --test fast_cc
cargo test -p keel-codegen --test vector_x86 x86_unsigned_byte_compare::
```

## Direct emission

`EmissionOptions::backend_mode = BackendMode::CompileSpeed` and CLI
`--mode speed` directly encode supported SysV scalar functions before selection,
liveness and allocation. Values keep zero-extended eight-byte stack homes.
RAX, RCX and RDX are scratch registers; R10 holds indirect call targets. Signed operations extend their inputs
when needed; shifts mask the count by the value's width even when the count
has another integer type. No register cache or optional combining runs.

The supported boundary is normal-purpose i8/i16/i32/i64/pointer arguments,
void, scalar or supported scalar multiple returns, and a frame within the ordinary backend
`i32::MAX / 2` byte limit. Incoming displacements are also checked against the
signed 32-bit address range. The first six scalar arguments use GPRs; later
arguments use eight-byte stack slots. Fixed
stack slots may require up to 16-byte alignment. The frame keeps their base
16-byte aligned. Bodies may use integer constants, add/subtract/multiply,
negation/complement, AND/OR/XOR, signed and unsigned shifts, division/remainder, comparisons,
select, scalar loads/stores, integer extensions/truncation, pointer/integer
casts, pointer addition, stack addresses, branches, explicit traps and returns.
Explicit traps emit `UD2`, matching ordinary lowering. Normal fixed
scalar calls support register and stack arguments and scalar results,
including direct, indirect and recursive calls. Every value keeps its stack home
across calls. The maximum outgoing stack area is reserved below every value
home, edge-copy temporary and fixed slot, so argument stores cannot destroy
staged values or an indirect target. The frame is 16-byte aligned at each call, and outgoing narrow
arguments follow the signature extension attributes. Sources are
staged before block parameters are written, including cyclic edge copies.
Lifetime markers do not reuse fixed-slot storage.

Multiple results use the shared SysV classification: C-compatible pairs occupy
separate eightbytes in RAX/RDX; private `cc(fast)` functions may return up to
seven integer/pointer values in RAX, RDX, RDI, RSI, RCX, R8 and R9. Each call
result is normalized to its width before entering its home. Multiple-result
extension attributes, packed C pairs, floats and excess results retain ordinary
validation or lowering. Fast indirect calls remain invalid in the IR.

`memcpy`, `memmove` and `memset` use their ordinary runtime helpers. Their
three scalar operands use the normal argument registers, and every value
keeps its home across the helper call. These intrinsics use PLT calls even
when the module defines the helper, matching ordinary intrinsic lowering.
`memcmp` retains ordinary lowering.

Unsupported instructions and ABI shapes, variadic/returns-twice
functions, personalities, and modules with debug source files fall back per
function. No bytes are published until eligibility and branch displacements
are resolved. Normal symbol binding, visibility, COMDAT/function sections,
alignment and unwind options are preserved. CFA changes describe each stack
adjustment and every return. Structured, streamed and source output carry the
same encoded bytes. Symbolic direct calls replace fixed five-byte placeholders
and use the ordinary symbol-binding and PLT policy, including weak definitions.
Source represents other encoded instructions with `.byte`. Non-TLS symbol
addresses use the ordinary RIP-relative/GOT policy in PIC mode and the ordinary
zero-extended or sign-extended 32-bit relocation in small/kernel mode. TLS
addresses retain ordinary lowering. Symbolic address instructions replace fixed
five- or seven-byte sites before branch displacements are published.

Switches use a linear compare chain, with cases masked to the selector width
and simultaneous block-argument copies on every edge. Integer division checks
zero before DIV/IDIV. Signed division also traps on MIN/-1 at the original
integer width; signed remainder returns zero for A%-1, including MIN%-1.
These traps use UD2 as in ordinary lowering. Per-function target
feature requests are still validated before direct emission, and the emitted
subset requires only the baseline integer ISA. `direct_functions` reports
how many functions used this path.
