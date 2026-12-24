# Optimizer

`keel-opt` runs function passes through `Pass::run` and module passes through
`Pass::run_module`. This page states each pass's contract: what it does, which
tiers run it, what it preserves and where it stops. The tier pipelines are
defined in code by `OptimizationTier::pipeline`, `BALANCED_PIPELINE`,
`SIZE_PIPELINE` and `DEFAULT_PIPELINE` in `crates/keel-opt/src/lib.rs`. Balanced
and Size join shared round arrays, and Full repeats `FULL_ROUND` three times
before `FULL_EPILOGUE`. [Optimization levels](optimization-levels.md)
summarizes the tiers. Pass-specific admission rules live in each pass module's
rustdoc.

## Pass manager

`Pipeline` is the one entry point: it takes the passes, an
`OptimizationContext`, `OptimizeOptions` and an optional report.
`optimize`, `optimize_with_tier`, `run_passes`, `run_passes_for_target`,
`run_passes_for_target_with_report` and `run_pipeline` are shorthands for it.
`PASSES` lists the registered passes, each a named static in `lib.rs`.

Module passes can declare conditional cleanup through `Pass::cleanup_passes`.
The manager runs that sequence only after the module pass reports a change.
Each cleanup invocation uses the ordinary verification, reporting, disabling
and bisection controls, inherits its parent's enabled functions, and shares
its parent's pipeline index in reports.
Sequences must be acyclic and cannot charge an inlining allowance. The
`word-pairs` and `private-aggregate-cleanup` passes declare stack forwarding,
promotion, canonicalization, instruction combining and dead-code removal this
way. This cleanup retains layout-independent stack forwarding.
Unchanged modules receive no cleanup. Its direct `run_with_cleanup` helper
retains the kernel-only behavior for callers outside a pipeline.

A function pass receives the `OptimizationContext`: the vector target and
capabilities, the pointer `DataLayout` and whether the function is canonical on
entry. `OptimizationContext::new` gives the native vector targets
`DataLayout::NATIVE64` and the portable target no layout. A module pass
receives a `ModuleContext`. It names the functions the pass may change, collects
inline sites for a report and records which functions the pass changed.
Behavior comes from pass properties, never from pass names:
`requires_canonical_form`, `produces_canonical_form`, `deterministic`, `arranges_values`,
`uses_inline_budget` (Full's shared inlining allowance) and `family`, which
names the function policy (inlining, unrolling or vectorization) that adds the
pass to or removes it from a function's schedule.

The manager runs each pass over the module before moving to the next and
verifies, after every pass, each function the pass reports changed, plus any
function a module pass added. A pass that edits a body must report the change:
the deterministic-pass cache trusts the same flag. With debug assertions or
verification on, the manager fingerprints each function before a pass and
panics, naming the pass, when a function it reported unchanged differs
afterwards. It keeps a function's fingerprint while passes report it
unchanged, so it hashes a function again only after a reported change.
`Function::fingerprint` lists the state it covers. Clean-cache
entries belong to pass instances, so a repeated unchanged instance stays
skipped until its function changes.

`gvn`, `gcm` and `canonicalize` have the property `arranges_values`. They undo
part of each other's work in every round, so functions never look unchanged to
that cache. Where a pipeline repeats a round of passes, the manager therefore
skips the second one for each function that only these passes changed in the
first.

`OptimizeOptions` also carries debugging controls. `disabled` skips passes by
name wherever they appear, including function-attribute schedules.
`bisect_limit` runs only the first N invocations; an invocation is one
function pass run on one function or one module pass run, and runs the clean
cache skips are not counted. The smallest limit that shows a miscompile names
the invocation that caused it, in about log2(invocations) runs.
`bisect_verbose` traces each invocation that runs as `bisect: <n> <pass>
@<function>` (or `(module)`). `print_changed` traces each function after an
invocation that changed it, under `; after <pass>, invocation <n>`, and
`print_function` limits that to one function. Traces go to standard error
unless `Pipeline::trace` names a writer. The driver exposes these controls as
`--opt-disable <pass,..>`, `--opt-bisect-limit <n>`, `--opt-bisect-verbose`,
`--print-changed` and `--opt-function <name>` on `cc`, `compile` and `opt`.

Ordinary and reported optimization share one execution loop. Without a report
the loop creates no timers, IR counts or observation records. Completed pass
invocations stay in a partial report when their verification fails, and
skipped invocations keep pipeline order with zero timings. All exits release
analysis and scratch caches.

For modules with at least 1,024 functions, or at least 8,192 instructions in 32
or more functions, the optimizer can batch consecutive independent function
passes while keeping module passes in pipeline order. Below 1,024 functions it
starts at most one worker per 4,096 instructions.
Each batch splits the functions into eight groups per worker. A worker takes
the largest group left, by instruction count, when it finishes one, so a run
of large functions does not leave the other workers idle. The result is the
same for every worker count.
`cc`, `compile` and `opt` default to the available parallelism capped at eight
workers. Use `--opt-threads 1` for serial optimization. Library callers can set
`Pipeline::workers`, which defaults to one worker. Verification, reports,
tracing, bisection, debug builds and x86 modules with per-function target
overrides use the serial schedule.

Each pipeline invocation owns a scoped cache of CFG, dominator and loop-depth
analyses. Pass kernels reach it through a thread-local weak reference; nested
pipelines use independent caches and restore the outer session even on unwind.
Mandatory C inlining and the fixed Wasm pipeline also own sessions.
Standalone kernels compute fresh analyses and retain no cache. Entries are
reused while the function's CFG stamp is unchanged, or when block count,
layout and ordered successors still match. Debug builds check, after each pass
run, that a cached entry carrying the function's stamp still matches its CFG.
The `keel-opt/audit-analysis` feature also recomputes and compares the
analyses on each hit; use `cargo test -p keel-opt --features audit-analysis`
when changing CFG mutation or analysis code.

## Canonical form

Basic runs `simplify-cfg` and then `canonicalize` before scalar consumers.
Balanced, Size and Full run no standalone `canonicalize`: the manager restores
the form before each pass that requires it (see below), and `instcombine`
normalizes the instructions it visits. Operand canonicalization does no
constant evaluation, reassociation, instruction creation or removal, or
motion. Its form is:

- Every operand names its resolved SSA value. Aliases can still exist in value
  tables and block parameter definitions.
- Operands of commutative integer operations (`iadd`, `imul`, `and`, `or`,
  `xor`, `umulhi`, `smulhi`) and checked add and multiply sort by
  `(is_integer_literal, value_id)`, so a single literal is on the right.
- Integer comparisons sort the same way and reverse the predicate on a swap:
  `icmp.slt 37, x` becomes `icmp.sgt x, 37`.
- Complementary left/logical-right shifts of the same i32/i64 source become
  rotates. Variable counts may pass through masks and integer casts that
  preserve their low count bits; constant pairs require nonzero in-range counts.
- Floating-point operand order, noncommutative operand order, select arms,
  edge order, memory effects and trapping behavior are unchanged.

This is a structural form, not a promise that equivalent trees are identical.
Later passes can break it by recording aliases or folding values to literals.
`Pass::requires_canonical_form()` declares an entry requirement: the manager
restores the form right before a requesting pass when an earlier pass reported
a change, unless that pass promised `produces_canonical_form()`, and sets
`OptimizationContext::canonical`. A pass that reports no change must not mutate
the function. This applies to explicit and custom pipelines too. The guarantee
holds on entry to a requesting pass, not during its rewrites or on optimizer
exit. Direct calls to `Pass::run` bypass it, and a caller-built context leaves
`canonical` false; use `Pipeline` or `run_passes`.

## Passes

| Pass | What it does |
|---|---|
| `inline` (opt-in) | Bounded private direct-call expansion; see [inlining](#inlining) |
| `inline-noninterposable`, `inline-balanced-reserve`, `inline-cheap-reserve`, `inline-size`, `inline-size-framed` | Binding-aware inlining variants used by Balanced, Full and Size. x86 Size can inline a private wrapper whose body is one scalar load or store. |
| `inline-late-record-copy` | Inline bounded local record-copy helpers after loop optimization on AArch64 and x86-64 |
| `small-memory` | Expand constant memory intrinsics of 0 to 32 bytes; see [memory passes](#memory-passes) |
| `short-record-copies` | Specialize dynamic record copies, AArch64 byte shifts and stack buffer copies |
| `short-memcmp` | Compare guarded four- to eight-byte ranges directly on native targets |
| `memory-expand` | Expand constant memory intrinsics of 0 to 128 bytes in Fast and Basic; see [memory passes](#memory-passes) |
| `stack-forward` | Block-local byte forwarding for nonescaping fixed stack objects |
| `stack-notrap` | Mark loads and stores proven inside a fixed stack slot `notrap`; see [memory passes](#memory-passes) |
| `canonicalize` | Establish the [canonical form](#canonical-form) |
| `simplify-cfg` | Fold constant `brif` and `switch`, compose arguments through jump-only blocks, merge a block into its only predecessor, drop unreachable blocks |
| `dense-switch` (opt-in) | Re-form dense equality chains as switches over one SSA value or unchanged, nontrapping reads of a fixed stack slot |
| `switch-membership` | In Size, replace small switches with identical case edges by a guarded bit test |
| `switch-tables` | In Balanced and Full, use a constant table for a dense switch of at least five cases that selects a constant or data address. Chains of at least six byte comparisons can also select a small integer code. Missing keys continue at the original fallback |
| `x86-switch-values` | Replace constant switch arguments, returns, and paired stores and returns with compact byte lookups when their estimated combined code and data size shrinks |
| `const-fold` | Evaluate instructions on constants with the machine's semantics; trapping divisions stay. Balanced and Full run it once, before the first inliner, whose admission counts instructions |
| `instcombine` | Worklist combining; see [scalar simplification](#scalar-simplification) |
| `call-contracts` | Apply direct `noreturn` and `nounwind` contracts; see [function attributes](function-attributes.md#optimizer-consumers) |
| `memory-forward` (opt-in) | Block-local exact-address load reuse and store-to-load forwarding |
| `load-reuse` | Bounded cross-block load reuse |
| `debug-load-reuse` | Reuse repeated stack reads at a single source location after control-flow optimization |
| `bounded-stack-dse` (opt-in) | Remove covered notrap stores to private stack bytes within a block |
| `call-load-reuse` (opt-in) | Load reuse across calls with explicit scoped call contracts |
| `known-bits` | Fold masks and comparisons from known-zero and known-one bits |
| `phi-simplify` | Replace uniform block arguments with a dominating value |
| `aarch64-size-entry-args` | In late AArch64 Size, remove block parameters that always forward the same entry pointer, including cycles |
| `gvn`, `gvn-size` | Number pure values over the dominator tree. Native Size keeps constant-offset addresses local to their blocks. On x86, it keeps signed-byte literals of type `i8`, `i16`, or `i32` separate for folding and matches expressions that use equal literals. |
| `dce` | Mark from pinned instructions; dead block parameters die with their arguments; lifetime markers stay only while another needed instruction addresses their slot |
| `gcm`, `gcm-size` | Global code motion; Size preserves adjacent compare/branch pairs when rematerializing branch arguments |
| `gcm-balanced` | Code motion out of loops, upwards only from short ones, that keeps costly constants in place |
| `loop-addresses` | Reuse thread-local and x86-64 indexed external addresses in loops |
| `x86-size-local` | Shorten wrapping sums, scaled fields, guarded differences, read/write addresses, and null comparisons before x86 instruction selection |
| `constant-data` | Fold scalar reads from bounded local immutable initializers |
| `terminal-merge`, `terminal-merge-size` | Share equivalent terminal blocks with nonescaping local definitions. Size can pass a few varying scalar inputs on x86 |
| `stack-promote` | Promote private fixed stack fields to SSA |
| `stack-promote-large` | Promote private fields with pruned SSA and larger release budgets, then number the expressions this made equal |
| `stack-promote-balanced` | Select native promotion budgets for Balanced |
| `stack-promote-size` | Limit stack-field promotion across calls on AArch64 |
| `stack-cleanup-size` | Late x86 Size cleanup of private fixed slots |
| `x86-interrupt-asm` | Recognize operand-free interrupt-control assembly in x86 Size |
| `loop-vectorize`, `loop-reduce`, `loop-reduce-multi` | Vectorize counted maps and wrapping reductions; see [SIMD IR](simd-ir.md) |
| `loop-copy` | Widen guarded forward word copies with a scalar path for short match distances |
| `fast-math` | Finite scalar/packed algebra, AArch64 contraction and refined f32 reciprocal roots, only in `fast_math` functions |
| `fast-loop-dot` | Full-tier SIMD dot, sum-of-squares and squared-distance accumulation, only in `fast_math` functions |
| `auto-loop-batch` | Full-tier native scalar batching for literal or dominating-guard lower bounds of at least 32 trips |
| `loop-batch-scalar` (opt-in) | Experimental native scalar load schedule for ordered floating batches |
| `loop-batch` (opt-in) | Batch contiguous floating sums and absolute values in scalar addition order |
| `loop-dot` (opt-in) | Batch floating dot products while preserving scalar addition order; see [SIMD IR](simd-ir.md) |
| `loop-strength-reduce` | Replace wrapping i32/i64 induction products with recurrences in two-block loops |
| `loop-unroll` | Unroll wrapping reductions by two or four and variable-stride byte stores by four |
| `loop-jam` | Run four iterations of an outer loop in one pass over an inner loop that updates memory, on AArch64 |
| `loop-unroll-exact` | Fully unroll tiny literal-trip loops in scalar operation order |
| `stack-index-unroll` | Expose fixed stack offsets in short readback loops whose arrays can be eliminated |
| `loop-rotate` | Guarded rotation that copies header tests to the latch and keeps the entry guard |
| `loop-rotate-reuse` | `loop-rotate`, then CFG cleanup and load reuse in the functions it changed |
| `loop-unroll-words` | Check the range once per 16 words on x86-64 and four elsewhere. On x86-64, use the remaining distance when the entering edge proves the start is at or below the end. Stop at the first mismatch and form any displaced result pointers on that exit |
| `adjacent-abs` | Convert private scalar absolute-value triangles before vectorization |
| `if-convert` (opt-in) | Bounded scalar if-conversion |
| `loop-matmul` | Guarded four-column tiling of bounded wrapping i32 matrix products on AArch64 |
| `loop-column-reduce` (opt-in) | Alias-checked register tiles for square f32/f64 column sums on native 64-bit targets |
| `devirtualize-const-table` | Version bounded local constant-table calls before Full inlining |
| `specialize-zero-flags` | Share one constant-zero copy of a recursive x86-64 dispatcher |
| `specialize-single-count-exit` | Give a guarded single-element exit a short continuation on AArch64 |
| `thread-entry-status` | Route a constant entry status directly to its destination in large local x86-64 functions |
| `thread-constant-edges` | Bypass a shared integer check on edges that already determine the result in x86-64 Size |
| `thread-boolean-edges` | Bypass a branch-only join when every incoming edge carries a constant or a local comparison in native Balanced and Full. The join may compare the Boolean with 0 or 1 first. Peel a loop tag test when the backedges fix its value |
| `constant-args`, `constant-returns`, `empty-calls`, `unused-functions`, `compact-unused-functions` | [Module cleanup](#module-cleanup) of constant arguments, constant results, empty calls and unreachable functions |
| `discard-inline-only` | Replace bodies that another unit or a GNU external definition provides with declarations, after the last inliner |
| `inline-guards` | Inline bounded scalar no-op guards while retaining the original slow call |
| `word-pairs` | Pass and return two-word integer structs as two `i64` values where the C ABI uses registers |
| `private-aggregate-cleanup` | Pass private two-word by-value aggregates as word pairs |
| `switch-operand` | Replace a second copy of a switch's operand with each case's value |
| `internal-fast-calls` | Final private transport for contained direct calls; see [internal fast calls](#internal-fast-calls) |
| `tail-calls`, `tail-calls-size` | Replace adjacent call/return pairs; see [tail calls](#tail-calls) |
| `branch-facts` | Fold branches and selections whose integer comparison the edges into their block decide |
| `thread-edges` | `branch-facts`, and send an edge past a join when the edge decides the join's branch or switch; see [edge threading](#edge-threading) |
| `range-checks` | Merge tests of one value against constants into one comparison, as in `c >= 'a' && c <= 'z'`, and tests for both cases of a letter. The tests may be successive branches, branches up to eight apart that share an exit, or comparisons joined by `and` and `or`. A test may add or subtract the start of its range first, as in `c - 'a' < 26`. Two tests of a byte that C promoted to `int` merge as a test of the byte |
| `select-arms` | Replace a branch with selects when its arms compute at most one value besides constants, comparisons and a narrowing whose result the arm extends again; a choice between 0 and 1 becomes the condition itself, and then several branches may share an arm; joins of floats convert on AArch64, and on x86-64 after a float comparison |
| `select-arms-fold` | `select-arms`, then branch folding and a second `select-arms` in the functions it changed |
| `fold-zero-byte-suffix` | Combine consecutive wrapping multiplies when a word's high bytes are zero |
| `range-facts` (opt-in) | Extend branch facts with scoped constant bounds and bounded integer arithmetic |
| `outline-cold` | Tail-outline bounded terminal panic records into private cold helpers |
| `x86-outline-diamonds` | Share repeated single-result branches across a translation unit in x86 Size builds |
| `fast-cfg`, `fast-local`, `fast-loop-reduce` | The bounded Fast tier; see [Fast](#fast-tier) |

`-p pass,pass,...` selects any pipeline explicitly, overriding the tier.

No tier runs the opt-in passes. `memory-forward` applies `restrict` parameter
contracts within a block. `call-load-reuse` keeps loads across calls with scoped
contracts or bounded body proofs. `bounded-stack-dse` removes overwritten
private stack stores. Some opt-in entries also expose kernels that tiers run
inside other passes:

- The binding-aware inliners share `inline`'s legality checks, cloning and
  growth budgets.
- `instcombine`, the Wasm basic pipeline and required inline-assembly cleanup
  use the `const-fold` kernel.
- `loop-reduce` and `loop-reduce-multi` run `if-convert` on a trial copy of a
  conditional reduction.

## Adding a pass

1. Write the pass in its own module under `crates/keel-opt/src/`. A function
   pass with a plain kernel is a `BuiltinPass::new(name, description, run)`;
   other passes implement `Pass`, and module passes return `Some(changed)`
   from `run_module`. Return true whenever the pass mutates a function. With
   debug assertions the manager fingerprints each function and panics, naming
   the pass, when a function it reported unchanged differs afterwards.
2. Declare the pass properties: `requires_canonical_form` and
   `produces_canonical_form` for the [canonical form](#canonical-form),
   `deterministic` only if the result depends on nothing but the function and
   the target, and `family` if a function policy turns it off. Put admission
   rules in the module's rustdoc.
3. Register a `pub(crate) static` in `lib.rs` and append it to `PASSES`, the
   `keel passes` order. Add its row to the [pass table](#passes). The
   `registry` test in `cargo test -p keel-opt --test tiers` fails until the
   row exists, and fails for a row that names no pass.
4. Add `crates/keel-opt/tests/golden/<pass>.keel`, whose first line is
   `; passes: <pass>`, and its `.out`; `BLESS=1` writes the `.out`. Put focused
   cases in `crates/keel-opt/tests/<pass>.rs`, with submodules as
   `#[path]` files beside it. The `golden` target's
   [differential tests](../development/testing.md#differential-optimizer-tests)
   already run every registered pass alone on every fixture under the
   reference interpreter. They skip functions that use an operation the
   interpreter does not model, so check that the new fixtures run.
5. Run the pass alone with `keel opt -p <pass>` while developing. To place it
   in a tier, add its name to `FULL_ROUND`, `FULL_EPILOGUE`, the Balanced and
   Size round arrays or `OptimizationTier::pipeline` in `lib.rs`. A pass that
   no tier runs is opt-in and needs a reason in the list above.
6. Run `python3 tools/test.py optimizer --quick`, which adds the C and
   codegen program oracles. If a program miscompiles,
   `--opt-bisect-limit` finds the invocation, `--opt-disable <pass>` confirms
   it, and `--print-changed --opt-function <name>` shows the IR it produced.
7. Before timing, check which functions change with `cargo suite stats` and
   `cargo suite codegen-diff`. A tier change is accepted by the
   [performance guide](../development/performance.md).

## Scalar simplification

`instcombine` first replaces a condition computed by selecting between literals
with a direct test: it evaluates the expression for every way in which the two
compared values can be ordered. `simplify-cfg` does the same for a `switch`, so a
match on a three-way comparison becomes one or two branches. The three-way
result is often a block parameter until `select-arms` turns it into selects.
Balanced and Full therefore run `select-arms-fold`, which folds branches again
in the functions that `select-arms` changed. It does not merge or bypass
blocks. Size creates no selects, so its three-way matches keep their `switch`.

When two nested selects test the same condition or opposite comparisons
of the same operands, the outer choice determines the inner arm.
`instcombine` uses that arm directly and leaves other uses of the inner
select intact.

When a select returns bit `k` or zero after testing that same bit of `x`,
`instcombine` replaces it with `x & (1 << k)`. It combines masks on the same
input even when a third field separates them in an OR expression.

A comparison, branch or select that reads a bit field through shifts tests the
field in place with a mask, if the mask fits a 32-bit immediate. The sign of a
narrow value read through an extension becomes a test of its top bit.

`instcombine` uses a consumer worklist, so a substitution exposes further folds
regardless of block layout. Integer rules follow wrapping arithmetic. Division
identities need a known nonzero divisor, and floating-point identities are
excluded. Effectful and trapping producers stay pinned even when a consumer
becomes constant. Rules include:

- constant evaluation, shared with `const-fold`, including both
  results of checked add, subtract and multiply through i64;
- power-of-two unsigned division, remainder and multiplication as shifts and
  masks;
- the high half of an unsigned 64-bit product as `umulhi`. When rounding
  adds an unsigned word to the 128-bit product, the carry from the low
  word increments the high word before any further shift or truncation;
- Boolean absorption (`x & (x | y) = x`), XOR cancellation and complement
  pairs (`x & ~x = 0`), for all widths;
- integer cast chains: successive truncations or equal extensions, sign
  extension of a zero extension, and truncation of an extension collapse;
  zero extension of a sign extension and extension after truncation stay unless
  possible-bits facts prove the truncated value fits the retained range;
- the wrapping identity `(x & y) + (x | y) = x + y`, including a pair
  separated by one single-use addition, without expanding shared computations;
- wrapping cancellation such as `(x+y)-x` and `x+(-x)`, and grouping of two
  constants in an associative chain whose inner result has one use;
- a bounded three-producer possible-bits query that removes redundant masks
  and shifts and decides comparisons against type or mask bounds;
- `x % n < n` is true, also against a constant above the divisor;
- an unsigned comparison of `x` with a value computed from it: `x < x - c` is
  `x < c` and `x > x + c` is `x >= -c`, because only a wrapped result is on the
  other side of `x`; `x & m`, `x / n`, `x % n` and `x >> n` are never above `x`;
- two masked parts of one value, `(x & a) | (x & b)`, are `x & (a | b)`;
- a choice whose arm already covers the zero case, as in
  `x != 0 ? x + k : k`, becomes that arm;
- constant shift pairs, equality through invertible wrapping operations,
  zero-test selects and grouping of single-use offsets;
- loads of 2, 4 or 8 consecutive bytes assembled into one integer, and stores
  of that many consecutive bytes of one value, replaced by one unaligned access
  of exactly those bytes, with a `bswap` for the reverse order. The assembly
  must have no other uses, and the accesses must all be `trap_ub` or all
  `notrap`. A bounded same-block window admits only instructions without
  effects and, between loads, other movable loads. Effects, source locations,
  volatile accesses and observable faults retain the original byte operations.
- adjacent bit-field updates that write a narrow value, reload a wider word
  and write the word back. If the reload's only use masks off every bit
  outside the narrow write, the pass takes the selected bits from the stored
  value. The wider store absorbs the narrow write. Only pure instructions
  may separate these accesses. The same fault and volatility checks apply,
  and `trap_ub` reads still execute.

`simplify-cfg` folds a `brif` whose two edges reach the same non-self block
into a jump with one select per differing argument. This does not move or
speculate instructions. It accepts at most eight canonical scalar integer or
pointer parameters; identical arguments need no select.

`simplify-cfg` points an invoke's normal edge past a jump-only block when the
edge already passes arguments or the block's target takes none. It gives no
argument to an invoke edge that has none, so that block stays, or merges with
its target.

When `simplify-cfg` removes the last landing pad that catches a type, each
remaining `eh_typeid` of that type becomes the constant -1. A selector is 0 for
a cleanup or the 1-based index of a caught type, so a comparison with the
constant fails, as the comparison with the type's selector failed for every
remaining pad.

`simplify-cfg` also removes private `x ? clz(x) : width` and
`x ? ctz(x) : width` diamonds. Both counts already return the type width at
zero. Each arm must contain only the matching count or literal and its jump;
this fold does not enable general if-conversion.

An AND whose literal covers every source bit of a widening zero extension is
removed, and sign extension of an AND that clears the source sign bit becomes
zero extension. These rules also run in Fast. i128 literals are created only
when the IR's sign-extended i64 immediate can represent them. Combining skips
producers whose result is already aliased.

Each rule has a name, such as `identity-zero`, `power-of-two` or
`compare-range`, declared in the `rules!` list in `instcombine.rs`. The
optimization report counts a rule each time its rewrite is applied, per
invocation, in the invocation's `rules` object. Fast and the other passes that
call the `instcombine` kernel count under their own invocations.

## Integer facts

`known-bits` stores disjoint known-zero and known-one masks for each integer
value from i8 to i128 and propagates them with a worklist to a fixed point.
Block parameters intersect the facts of all incoming edges, including
backedges; entry parameters stay unknown. Transfers cover bit operations,
shifts with known counts, extensions, truncation, selects, the 0-or-1 range of
comparisons and overflow flags, and carry-aware add, subtract and negate. The
pass removes masks that the operands already establish and proves comparisons
from the resulting bounds, including signed ordering. Values are materialized
only when the immediate can represent them. It does not remove loads, stores or
trapping operations. Constant nonzero unsigned remainders establish zero high
bits. Unsigned checked add, subtract and multiply become plain arithmetic and a
false flag when the operand bounds exclude overflow. Signed checked arithmetic
uses signed endpoint bounds through i128, retaining checks when endpoint
arithmetic would overflow the host type.

For i8 through i64, the pass also uses scoped intervals seeded by these masks.
Exact unsigned remainder bounds and nonwrapping add, subtract and multiply
results retain endpoints that bit masks cannot express. Dominating conditional
edges refine both comparison operands, including comparisons with a variable
whose interval is bounded. This proves checked arithmetic in a loop body from
`i < n` when `n` has a sufficiently small upper bound. It does not infer an
induction recurrence or assume that a loop counter starts at zero. Only unique
incoming conditional edges supply facts. Joins and duplicate destinations
establish no new edge facts, and sibling paths do not inherit each other's
bounds. Expression queries have a fixed budget of at most 32 definitions and fall
back to conservative bounds when it is exhausted. Potentially wrapping
arithmetic supplies no narrower interval unless one signed or unsigned domain
proves a nonwrapping result. Balanced, Size and Full also run known-bits before
scalar lowering so division expansion does not hide remainder bounds.

## Phi cleanup

`phi-simplify` checks every incoming edge of a block parameter. A parameter's
own backedge value is ignored only when another incoming value anchors it. The
replacement must be defined in a strictly dominating block, so values defined
inside the loop and unanchored cycles never become copies. Entry ABI parameters
stay. Balanced, Size and Full run it late; placing it before GVN and GCM
regressed interpreter workloads.

## CFG cleanup

Forwarding composes a jump-only block's incoming argument tuple with its
outgoing jump, including permutations and repeated arguments. A forwarding
block whose parameter is used outside its own jump stays. One forwarding step
per round lets closed forwarding cycles collapse to self-loops without changing
nontermination. Block merging takes one edge census and layout snapshot and
retries each predecessor after a merge; the entry block is never merged away.

`terminal-merge` shares blocks of 2–64 instructions ending in a return, trap or
non-self jump. It compares operations, types, external SSA inputs, memory flags,
call contracts and producer facts after renaming block parameters and local
results. On x86, `terminal-merge-size` can also pass a few differing scalar
inputs as new block arguments and match integer division and remainder in
the same position. Functions with a switch and irreducible control flow
keep the exact-input rule and the ordinary instruction set. All uses of a removed block's definitions
must stay in that block, including uses in unreachable code.
Only functions changed by merging receive the subsequent CFG and dead-code
cleanup. Debug, special-entry, returns-twice, invokes, landing pads and
opaque machine-state observers prevent merging. A personality without an
invoke or a landing pad does not. Balanced and Size run this after their
epilogue.
Sharing IR can add machine-level argument copies, so it does not guarantee
smaller code in every block or function.

`x86-outline-diamonds` shares repeated branches whose two private paths
converge with one scalar result. The helper receives the original scalar
inputs and preserves the paths' memory operations and call contracts.
Only functions with the same section and codegen attributes share a helper.
Every use of an outlined definition must stay inside the region or pass
through the join parameter.

## Constant data

`constant-data` folds ordinary integer, f32 and f64 loads from local immutable
data definitions. It reads little-endian initializer bytes directly, preserving
integer widths, floating payloads and signed zero. Fixed-offset pointer chains
are bounded at 16 definitions. The complete access must fit in the initializer
and meet the load's alignment contract.

Objects are at most 4096 bytes. Mutable, nonlocal, weak, TLS, explicitly placed
and relocation-bearing objects remain memory accesses. Volatile and atomic
loads remain unchanged. Opaque module assembly prevents the pass. Inline
assembly, and module assembly for ELF export records and symbol linkage, prevent
folding only the objects whose names appear in those fragments. Opaque
machine-state observers prevent folding within the affected function. The pass
needs an explicit data layout and honors function optimization policies.
Balanced and Size run it before their scalar and inlining rounds, so ordinary
cleanup can use the exposed literals.
Wide literals can cost more instructions than a memory read when later
optimization does not simplify their uses. Selection still determines the
materialization sequence.

## GVN and GCM

GVN sorts commutative operands and reverses predicates for swapped integer
comparisons. It never merges loads.

GCM places each pure instruction between its early block (the deepest block
defining an operand) and its late block (the common dominator of its uses),
choosing the block in the fewest loops and, among those, the latest. That
hoists invariants and sinks code into the branch that needs it, with these
exceptions:

- An instruction that stays in its block keeps its place, so chains of selects
  do not sink past calls and keep their conditions alive.
- Instructions without operands (constants, addresses) are rematerialized in
  each block that uses them, undoing GVN's function-wide merging. The regular
  `gcm` pass keeps the original definitions of stack addresses in functions
  with at least 512 stack slots. In `gcm-size`, a copy supplying a branch
  argument goes before the adjacent comparison so selection can keep the
  comparison and branch together.
- A `ptradd` of a constant offset stays at the late placement instead of being
  hoisted out of loops, whatever its base. Selection folds the offset into
  loads and stores, while a hoisted address is one more pointer live across
  the loop, often spilled.
- When that base is a parameter or a pinned result, each load or store of at
  most 8 bytes at the address gets its own copy of the `ptradd` and constant,
  just before it, so selection can fold the offset there. The offset must be
  one that every backend folds: a non-negative multiple of the access size,
  below 4096 times it. Accesses in a block where another instruction uses the
  address keep the original, which is computed there anyway.
- In an innermost loop of more than 64 instructions, a block that some
  iterations skip keeps its computations. Hoisting from an interpreter's rare
  handler adds work and usually a spill to every entry.

Balanced runs `gcm-balanced` once, on the final IR. Apart from constants and
the addresses of single accesses, it only moves instructions out of loops.
Sinking one past a branch often passes just a loop's exit test, which saves no
work and made lz4 compression slower. A value hoisted from a long loop holds a
register throughout and is often spilled, so this pass hoists only out of loops
of at most 64 instructions. It leaves a constant in place when it dominates its
uses and takes more than one instruction to compute, and hoists a constant-offset
address that some use cannot fold. A copied constant goes before an adjacent
comparison and branch, as in `gcm-size`.

Native `gcm-size` places movable expressions at their latest common
dominator to shorten live ranges. It keeps an existing symbol address when
another block uses it, avoiding repeated address materialization.
AArch64 functions with wide dispatches keep ordinary value numbering and
loop placement. A shared address used more than twice stays shared there.
In x86-64 functions with wide dispatches, code motion splits accesses only
when the offset fits a signed byte, so repeated accesses can share a longer
displacement. On x86-64, code motion keeps `i64` literals shared across blocks
when materializing them in a register would require a full-width `movabs`.

A thread-local address can be a call rather than an instruction or two.
Balanced and Full run `loop-addresses` after code motion to move these
addresses out of loops again. On x86-64 the pass also shares duplicate bases
of indexed external data accesses from the preheader of an innermost loop
without calls. This avoids repeated GOT loads in position-independent code.

Repeating GVN and GCM to a fixed point would undo this placement, so GCM runs
last in each Full round. Size runs `gcm-size,gvn-size,gcm-size,dce` after its last
scalar and memory round, before the shared release epilogue. The middle GVN merges
equivalent computations exposed by motion; the second GCM restores local
constant and address copies instead of leaving them live across the function.

## Inlining

`inline` expands direct calls to same-module `local` definitions present at
pass entry; cloned calls wait for the next invocation. The binding-aware
variants inline `alwaysinline` callees before their callers, so a cloned
wrapper already contains them, and freeze templates before the ordinary sites.
Template instruction and stack costs are cached within that invocation.
Caller stack checks and growth ledgers still use the current caller state.

On AArch64 and x86-64, Full can inline a private `inlinehint` helper that
updates two or more cursors through pointer arguments. The helper must
return no value and have one direct call, with two to six distinct caller
stack slots of at most eight bytes each. Address-taken helpers and volatile
accesses do not qualify. This admits up to 36 short blocks, 128 instructions
and 512 bytes of declared stack. The ordinary growth limits still apply.
Stack promotion checks for escaping addresses after inlining.

For x86-64 Linux and AArch64 macOS C at `-Os`, the frontend can give a large
region of a repeatedly inlined private function one shared body. It keeps small
validation checks inline ahead of a shared decoder. Outlining can share an unlikely path that resumes
the scanner loop by keeping a copy of the loop in the shared body. Large
parsers may retain their first dispatch at direct callers, with a separate
inline copy for a loop and the original path within mandatory wrappers.
Writers can keep an initial output byte store inline ahead of a shared suffix.
An unsigned range check can keep the short path of a repeated encoder inline
and share the larger path.
If no partial region qualifies, at least four mandatory copies of a
frame-independent private body of 240 to 768 IR instructions can share one
private helper. The mandatory call sites inline a forwarding wrapper. An
address-taken wrapper keeps its original entry and signature.
Calls to the shared body pass live values and addresses of any fixed stack
objects used on both sides. The frontend skips sharing when debug locations,
deferred constant queries, or a reachable call can make the new frame observable.

AArch64 Full also admits local pointer scanners with two pointer arguments
and a pointer result. The entry dispatch has two byte cases. The scanner has
at most 16 blocks, no stack slots or store instructions, and at most two direct calls
whose results it does not use. The ordinary instruction and growth limits
still apply.

AArch64 Full can inline a hinted fast-convention floating-point writer
that stores through its buffer argument and returns a pointer. The call
must pass a stack slot of at most 64 bytes. The acyclic writer has at
most four direct call sites, 48 blocks and 576 instructions, with no
live slot addresses or calls. Cold-site and growth limits still apply.

AArch64 Full also admits local record decoders with two pointer arguments and
an integer dispatch argument. The dispatch has 8 to 16 cases. The decoder
reads and writes memory without volatile accesses. It has at most 16 blocks
and 208 instructions, no loops or stack slots, and at most one direct call
with no results. The usual call binding, legality and caller growth checks
still apply.

On AArch64 and x86-64, Full runs `inline-late-record-copy` after loop optimization. It
admits a bounded local record-copy helper with a single direct call and two
separate copy loops. The pass applies the usual call binding, legality and
growth checks. Running it late keeps the original copy loops available to the
loop optimizer before it clones them into their callers.

Cloning remaps block and value handles through direct-index tables when their
arena bounds are at most 4096, limiting each table to 32 KiB for current handle
types. Larger arenas use sparse maps, including small live bodies with many
dead handles. Neither map is iterated, so the representation does not change
block creation, instruction order or printed identifiers.

Full also runs `inline-guards` after its ordinary inlining rounds. For a bound
void helper whose entry has a scalar guard and an empty return edge, it clones
only the guard and retains the original call on the other edge. The caller gains
no aggregate snapshots or stack declarations. Entry effects must be pure scalar
operations or bounded private stack initialization; loads, external stores and
volatile accesses decline. Explicit aggregate transport and debugger homes also
decline. Argument evaluation remains before the guard.

Guard expressions contain at most eight instructions. Growth is capped at 1024
instructions per caller, 4096 per module and 256 sites, and also charges Full's
shared inlining allowance. Binding, noinline, function policies, target features
and caller frame restrictions remain active. An existing matching incoming guard
prevents wrapping the retained call again.
A module merged from several inputs gets at least the sum of their Full
allowances (`Pipeline::inline_allowance`). Full sets aside 4096 instructions of
that allowance for `inline-guards`. Balanced scales its per-round limit by
the same input allowances, from 16,384 to at most 98,304 instructions.
The C driver supplies the merged allowance for `cc -flto`.
`--internalize main` lets a closed executable drop definitions after inlining
removes their last reference.
A frontend can change the size limits on a callee, a caller's growth and its
number of inlined calls with
`Pipeline::inline_limits`. Reports include the allowance,
cumulative ordinary and reserve charges, and each site's admission or first
rejection reason. The binding-aware variants also admit public definitions
that carry a [binding promise](function-attributes.md#explicit-non-interposable-binding).

Native Size can inline short integer helpers when their pointer arguments name
distinct fixed stack slots in the caller. Whole-slot accesses and an integer
literal argument give stack promotion and scalar cleanup a chance to remove
the memory traffic. Size keeps frequently called wrappers that store a scalar
in a temporary and pass its address and size to another call.

Full can reconsider a legal callee rejected for its block or instruction count
when a call supplies integer literals. It simplifies an acyclic private template
copy before admission. The selected body must fit the existing five-instruction
call-cost allowance; larger selected paths retain the call. The original
definition and ABI stay unchanged. Existing
binding, math-mode, target-feature and function-policy checks still apply.
Costing uses the simplified template while preserving the existing cheap-call
exemption and pipeline-wide growth budgets. No
specialized module definitions are created. Balanced and Size retain their
existing admission rules.

This speculative work is bounded per inliner invocation: 64 distinct contexts,
at most four per callee, 64 laid-out blocks and 256 instructions per input body,
with separate arena and metadata limits. Templates with source locations,
debugger homes or explicit aggregate parameter transport decline. Failed
contexts are cached too. Temporary templates release their address-keyed
analyses before their storage dies. Cloned calls still wait for the next round.

The signature must match exactly. Each site gets fresh blocks, values and
stack slots, remapped symbol and signature tables, and a continuation whose
block parameters carry the return values. Argument evaluation keeps its order.
Only callee slots referenced by surviving instructions or debug variable homes
are charged and cloned. Implicit `aggregate_va_arg` homes count as references;
unused slot declarations do not. Existing caller stack accounting stays
conservative.
`byval` arguments up to 128 bytes are copied, padding included, into private
snapshots before callee effects. `sret` keeps the caller's destination. Callee
lines, scopes and stack variable homes move into a fresh scope below the call
site; the IR has no DWARF inline-subroutine representation.
Each cloned slot and each snapshot gets one lifetime per inlined call, so frame
layout can share its bytes with other slots. It starts before the slot's first
write: before the snapshot copy, or after the callee's entry-block `stack_addr`
of the slot. Without one, the inliner adds a `stack_addr` before the jump into
the copy and charges it. It ends at the head of the continuation. A slot with
markers of its own keeps them, and debug and `aggregate_va_arg` homes get none.
Inlining decisions do not count markers.

### Admission and budgets

The ordinary `inline` pass expands only private, nonrecursive definitions at
direct `call` and `invoke` sites. Public/interposable definitions, missing
definitions, variadics,
`returns_twice`, dynamic-frame intrinsics,
tail-call sites, and other preexisting unsupported operations
remain excluded. By-value parameters larger than 128 bytes remain unsupported.

A caller may have a personality. At a `call` site the copy keeps its calls: an
exception from one passes through the caller's frame as it passed through the
callee's. At an `invoke` site each copied direct call becomes an invoke of the
site's landing pad, unless its callee is `nounwind`, and the block continues in
a new block that only this invoke enters. The continuation jumps to the site's
normal destination and is charged as one instruction. A callee with an
indirect call stays out of line at an invoke (`callee_indirect_call_at_invoke`),
because no invoke goes through a pointer. Lifetimes of copied slots end at the
continuation only, so a slot keeps its bytes on the unwind path. Required
inlining of `alwaysinline` callees and the passes that specialize, guard or
share regions still skip a caller with a personality.

A callee with invokes, landing pads or `eh_typeid` instructions keeps them in the
copy. At a `call` site, an exception that leaves a copied pad leaves the caller,
as it left the callee. At an `invoke` site, the call that resumes unwinding from
a copied pad is an invoke of the site's landing pad, so the exception goes on
there. A caller without a personality takes the callee's. A caller with another
personality keeps the call (`personality_mismatch`). The personality of a callee
that has none of these instructions left is ignored and is not copied. The other
reasons to keep such a call are:

- `callee_exception_handling_at_invoke`: the site is an invoke, and its landing
  pad catches something or a pad of the callee lets some exceptions pass. The
  search for a handler reads one landing pad for each call, so a copied pad would
  have to join its clauses with those of the site's pad. A site's pad that only
  cleans up has none to join, as long as every copied pad has a `cleanup` or a
  `catch null` clause.
- `caught_type_limit`: caller and callee together catch more than 63 types,
  the limit of one function's type table.
- `callee_unreachable_block_with_typeid`: the callee has an `eh_typeid` and an
  unreachable block. The copy holds reachable blocks only, so the catch clause
  that an `eh_typeid` needs could be missing.
- `callee_calls_returns_twice`: the callee invokes a `returns_twice` function.

An invoke or an exception instruction in a callee without a personality is
malformed input and stays out of line (`callee_invoke`,
`callee_exception_instruction`). The cheap-helper and tiny-leaf priorities do
not apply to a callee with an invoke. Required inlining of an `alwaysinline`
callee and the passes that specialize, guard or share regions also skip a
callee with a personality.

A callee with inline assembly follows the ordinary cost rules when every copy
of the template assembles and allocates as it does in the callee. Each copy
repeats the labels its template defines, so the template may define only
numeric local labels (`1:`) and labels made unique with `%=`, which includes
the restoration labels of asm goto. Named labels, `name = value` and the
`.set`, `.equ`, `.equiv`, `.eqv`, `.macro`, `.comm`, `.lcomm` and `.symver`
directives keep the callee out of line. So do operands or clobbers that the
caller's frame can reserve: the `rsp` operand, AArch64 x19, x86 r15, and more
than 13 operands and register clobbers in total.
Self and mutual direct recursion are excluded.

Ordinary profitability limits are 64 instructions, 8 blocks and 512 bytes of
referenced callee stack slots, including debug and implicit ABI homes. Unused
slot declarations are neither charged nor cloned; by-value snapshots still
count. `inlinehint` doubles each threshold. Native Size can expand a private
callee with one direct call site and no retained references. Its body can
have up to 256 instructions on x86-64 or 512 on AArch64 with at most 512 bytes of
declared stack slots. Callers with large dispatch switches keep the ordinary
limits. Recursion exclusions and growth budgets still apply.

`alwaysinline` bypasses the soft thresholds. Legality and the hard safeguards
still apply.

A call site in a cold block keeps its call (`cold_call_site`). A block is
cold when it ends in a trap or holds a call to a `noreturn` function, or when
every successor is cold. The rule reads the caller as it is at pass entry:

- A cycle is not cold, so a loop that only a panic leaves keeps its inlining.
- The unwind destination of an invoke is not a successor. An invoke that
  continues to a trap is cold whatever its landing pad does.
- A block that only a landing pad reaches is not cold, although a cleanup
  ends in a call that resumes unwinding. It runs for every exception that
  passes through the function.
- When the entry block is cold, no site of the function is. The body of a
  `noreturn` function and a `main` that ends in `exit` are such functions.

Three kinds of site are inlined in a cold block all the same: an
`alwaysinline` callee or a `flatten` caller; a callee that costs no more than
its call, which is smaller inline; and, under Size, a private callee with one
direct call site, whose body disappears with the call. Everywhere else the
callee keeps its body. A private helper with one hot and one cold site is
inlined once and emitted once, which is larger than two copies by the call
and the helper's frame; a helper with more cold sites, or with a body that is
emitted anyway, is smaller.

A cold site tries no literal specialization either. A callee that is too
large to copy keeps its call there, whatever literals the call passes, and the
site reports the callee's size reason as a site without literals does.

- At most 128 expanded original call sites per caller per invocation.
- At most 2,048 estimated added IR instructions per caller per invocation.
- At most 16,384 estimated added IR instructions across the module per invocation,
  for policies other than Full. Full shares the greater of 196,608 and one half
  of pipeline-entry layout instructions across all its inlining rounds. A separate
  cheap-helper reserve allows 4,096 instructions and 256 sites across those rounds.
  `alwaysinline` sites are neither checked nor charged against this budget.
- At most 65,536 bytes of callee stack slots, and at most 65,536 bytes of added
  summed slot/snapshot sizes per caller per invocation (excluding backend frame
  alignment and spills).

The IR estimate includes two glue instructions and a conservative byte-based
by-value copy allowance. A callee that costs no more than its call, five
instructions plus one per argument and result, adds no growth and counts
against none of the three instruction limits. Bounds cap expansion, not the
original module's size or existing caller frame. Callsite lists are frozen at
pass entry; cloned calls are not revisited in the same invocation. Budgets are
consumed in module/function layout order outside the binding-aware policies.
Those first inline tiny `alwaysinline` leaves (in Full, tiny `inlinehint`
leaves too), then the remaining `alwaysinline` sites with callees before
callers, using the current bodies; templates freeze before the ordinary sites.
A tiny leaf has at most 32 instructions, 64 stack bytes and four acyclic
blocks, and no calls; a memory intrinsic that small-memory expands counts as
its loads and stores, and any other memory intrinsic counts as a call. Full
takes one original site per caller per sweep within each phase.
This is deterministic for a given input. A new pipeline execution receives a
fresh Full allowance; repeated Full passes inside it share charges. Cleanup
never refunds charges, and cloned IR never enlarges the allowance. Caller
instruction, site-count and stack-growth ledgers still reset per invocation;
the recursive caller frame check observes slots from earlier rounds.

In per-file native builds, Balanced reserves up to 4,096 extra IR instructions
and 256 sites for the end of its last inlining round. The reserve considers
local inline-hinted helpers with acyclic bodies, a predicate, at most one direct
call, at most 48 lowered instructions and at most 16 bytes of stack growth per
site. After ordinary decisions, it first retries wrappers denied by recursive
caller size or stack limits. It clones a proven scalar guard for an empty
return edge and keeps the original call on the other edge. A caller can add up
to 1,024 guard instructions with no extra stack declarations. The reserve then
retries whole bodies denied by instruction growth or site count, smallest
first, rotating among callers for equal costs. This step allows up to 384 extra
instructions and 128 extra stack bytes per caller. The hard stack and recursive
frame limits continue to apply to whole-body cloning.

Balanced and Full can admit a helper that exceeds the ordinary block or
instruction thresholds in a merged module. The larger allowance covers up
to 20 blocks and 112 instructions. A local definition with one direct
reference and no address or assembly reference can use up to 36 blocks and
256 instructions, since unused-function elimination can remove its original
body. That rule can also contract an edge in a call cycle. The caller
retains recursive calls and the recursive stack limit. Both allowances cap
the callee's declared stack at 512 bytes and preserve the binding, ABI and
growth checks.

A dispatch function with a switch of at least 64 cases declines the
single-use allowance. Such callers and callers with at least 200 blocks
admit at most 40 instructions per ordinary site. Explicit inline requests
still follow their usual rules.

At a merged site rejected for callee blocks or instructions, Balanced and
Full can try a temporary template with the call's literal integer operands.
The clone must pass the ordinary profitability checks after scalar and CFG
cleanup and cost at most 48 instructions and half the original cost. The
inliner charges and copies the simplified template. Each round tries at most
384 combinations across the module and four per callee.

In per-file native builds, Full can inline a local `cc(fast)` helper in a
call cycle when it has an inline hint, one direct call site and no address
or assembly references. The helper must return multiple values or use an
`sret` parameter. Inlining lets the caller consume the values directly or
reuse its result slot. The ordinary size, growth and recursive stack limits
still apply, and the inliner never expands a direct self-call.

In per-file x86 builds, Full limits growth inside call cycles. A recursive
caller keeps a call to a helper that has at least eight direct call sites
in the module, costs at least 24 instructions and itself makes a direct call.
This limit applies only when expansion would grow the caller. Hot callers,
hot helpers and helpers with `inlinehint` or `alwaysinline` keep their
ordinary rules.

Full's `inline-cheap-reserve` has a separate allowance for cheap recursive
wrappers in callers initially larger than 8,192 instructions. A wrapper must
have at most eight acyclic blocks, a predicate, at most one direct slow call,
and at most 48 lowered instructions. Each site can add at most 16 stack bytes.
Each caller gets at most 384 added instructions and 128 stack bytes per round
for these sites. Existing binding, legality and ordinary growth checks still
apply. The slow call remains out of line. This bounded allowance replaces the
1,024-byte recursive-frame check for these sites only; other recursive calls
retain that check. Other inlining policies keep the large-caller exclusion.

`keel_opt::inline_with_report` returns `InlineReport { changed, skipped }` with
caller, callee, original instruction handle and reason for skipped explicit
`alwaysinline` sites (unsupported callee/caller/site, recursion, unavailable
private definition, signature mismatch, or hard safeguard). The normal pass
interface discards this report.

### Size admission

For duplicated bodies, Size can estimate target bytes for at most 128 IR
instructions. The estimate includes AArch64 wide constants and x86 short
immediates that every use can encode. Ordinary hinted or constant-argument
bodies get up to 20 estimated bytes on AArch64 and 32 on x86-64. AArch64 hinted
leaf helpers that return a small aggregate through `sret` can use up to
28 bytes.

On x86-64, private hinted helpers that require a frame pointer get up to
144 estimated bytes. Bound read-only leaves that require a frame can use up
to 224 bytes without a hint. These leaves have at most 48 instructions, an
acyclic CFG and no surviving stack slots. A framed caller can also inline
short direct-call wrappers that require a frame and disable sibling calls.
The wrapper forwards scalar arguments and results or copies one aggregate
result word from a local slot.

Removable single-use private bodies bypass the byte estimate and use the
instruction and stack limits above. Empty x86 compiler barriers cost zero
bytes. The estimate recognizes x86 memory bit tests and single-instruction
memory subtractions with flag outputs, preserving their memory effects when
inlined. Other unrecognized assembly and intrinsics have no estimate.
Portable targets use the IR policy. These estimates bound admission and leave
final size to instruction selection and allocation.

## Internal fast calls

Balanced, Size and Full run `internal-fast-calls` once, after the last inlining
and before `tail-calls`. It gives a `local` C function `cc(fast)` and drops its
`sext`/`uext` attributes, then updates every direct callee entry. It skips
constructors, destructors, `used`, `retain`, sectioned, weak and `weak_odr`
functions, variadic and `returns_twice` signatures, `sret` and `byval`
parameters, and functions with more than one result. It also skips a function
that is an exception personality, the callee of a call with explicit ABI
operands, or either end of a `return_call`. Inline assembly anywhere in the
module disables the pass.

`cc(fast)` makes no promise to stay callable from C, so a fast function's
address never escapes. A function whose address is taken by `symbol_addr` or by
a data `ptr` with no addend becomes fast only when the module also calls it
directly. Its signature needs at most six scalar or pointer parameters and
results without extension attributes. The pass then adds a local C thunk named
`<name>.c` (with a numeric suffix if that name is taken), whose body is one
`return_call` to the fast function. It redirects every `symbol_addr` and data
pointer to the thunk, so addresses still compare equal and every indirect
caller uses the C convention. While fast and C place these arguments alike,
both backends emit the thunk as a single jump. Other address-taken functions,
data pointers with an addend, Apple RTTI names, and any address taken in a
module with module assembly keep the C convention.

## Tail calls

Balanced and Full run `tail-calls`, and Size runs `tail-calls-size`, after
private calling-convention selection. A call qualifies when the call and a
`return` of its results end a block, with matching return types and extension
metadata. C and Fast v1 use the same scalar result locations. One of two rules
must then hold.

- **Frame-independent closure.** Both nonvariadic signatures fit at most six
  single-register scalar arguments and one result; argument lists may differ.
  The whole direct-call closure contains only scalar arithmetic, control flow
  and calls to strong local bodies with the same property. Unknown callees,
  frame and stack intrinsics, pointers, memory accesses, assembly and implicit
  FMA helpers fail this rule.
- **Frame-free caller.** No value in the caller can address its frame: it
  takes no stack slot address and has no `stack_alloc`, `stack_save`,
  `stack_restore`, `frame_address`, `va_start`, inline assembly or call to a
  `returns_twice` function. It is not variadic and has no struct-return or
  by-value parameter. The callee may be any direct callee, including an
  unknown one, with a nonvariadic signature of at most six scalar or pointer
  arguments and one result, so every argument travels in a register on both
  native targets.

On x86-64, Size shares one epilogue among a function's returns and each tail
call needs its own, so `tail-calls-size` applies only the closure rule there.
Explicit IR `return_call` covers cases outside these rules.

## Memory passes

All memory passes keep the first potentially faulting access and every store
unless a section says otherwise. Volatile and atomic accesses, calls, inline
asm and `debugtrap` end their facts through the IR memory-effects model. A
lifetime start is a write of indeterminate bytes to its whole slot:
`load-reuse` and `memory-forward` drop only the facts that may overlap that
slot, and keep facts on accesses that lie inside another fixed slot. Facts
cross an end, since an access after it is undefined. Passes that do not
handle markers see the registry's `Barrier` effect. A debugger can edit a
variable home between source locations. Only `debug-load-reuse` applies to
functions with debugger-visible homes.
All addresses of one stack slot count as the same base, whichever block computes
them, and accesses that lie inside two different slots never overlap. A pointer
access covers at most 8 bytes on any target.
Alignment, `notrap` and `trap_ub` never establish alias freedom.
`loop-vectorize` may reorder accesses whose fault is undefined behavior.
Strict floating maps admit lane-wise add, subtract, multiply, divide and absolute
value without reassociation. Absolute-value maps use the existing range and
alias guards, including the scalar fallback for partial overlap.
The `instcombine` byte rules may combine such accesses over their exact byte
footprint; they neither touch extra bytes nor cross a possible write.
Fixed-size `memcpy`, `memmove` and `memset` expansion retains the intrinsic's
requirement for valid ranges as `trap_ub` on its loads and stores. Full on
AArch64 and x86-64 specializes two kinds of dynamic `memcpy` in large functions. It
copies one 16-byte record directly when a scaled signed count is one and
skips an eight-byte-element copy when its byte count is zero. The pass only
applies when both kinds are present, and it keeps the original intrinsic for
all other lengths.

In the Full native pipeline, `loop-rotate` can expose a single-block word copy
for `loop-copy`. The latter uses `trap_ub` or `notrap` to widen a forward word
copy to 32-byte chunks when the destination is at least 32 bytes ahead
of the source. It leaves a final scalar iteration and preserves the scalar
path for shorter distances, including overlapping copies that repeat bytes.
The pass also broadcasts an eight-byte pattern from a fixed stack slot to
fill 32 bytes per iteration. The widened path checks that its destination
range is disjoint from the pattern. The scalar path rereads the pattern on
every iteration, so an overlapping store can still change later reads.

### stack-forward

`stack-forward` handles constant-offset addresses of fixed stack objects. An
address passed to a call, returned, converted to an integer, stored or used
outside ordinary loads, stores and address construction makes the object
escape. Volatile or atomic access excludes the object; inline assembly, frame
inspection and stack-state barriers exclude the function. Exact typed stores
satisfy later loads in the same block, and integer loads through 64 bits can be
rebuilt from stored bytes in little-endian order. Across blocks, a store must
dominate the load and be the only writer of every byte in the forwarded range.
A lifetime marker is not an escape. No fact on its slot crosses a start, and
facts cross an end. Across blocks, a start blocks the fact unless it comes
before the store in the store's block or sits in a block that strictly
dominates the store's: every path from such a start to the load runs the
store again.
Stores are removed only when no load from the object remains.

The pass first gives integer copies the types of the fields they move. C struct
assignment loads and stores an object as `i64` and `i32` words. Such a word
becomes one `f64`, or an `f32` for each half, when every other access to the
private bytes it connects is of that floating-point type. A loaded word with a
use other than a store stays an integer. So does a word of a 16-byte struct that
a call or return passes in two integer registers. Splitting a word needs stores
marked `notrap` or `trap_ub`.

With `DataLayout::NATIVE64`, which the native x86-64 and AArch64 contexts
carry, `stack-forward` also forwards an exact eight-byte `i64` store into a
pointer load using `inttoptr`, and an exact pointer store into an `i64` load using
`ptrtoint`. This preserves all address bits, including null,
and neither moves nor widens a memory access. Partial stores, overlapping
writers and over-aligned loads do not qualify. Contexts without a
layout, including the portable and Wasm pipelines, do not apply this
reinterpretation.

On AArch64, `stack-forward` also replaces an exact same-width transfer
between `i32` and `f32`, or `i64` and `f64`, with a bitcast at the load.
The store must cover the complete loaded word and reach it without another
writer. The fixed slot and offset must satisfy the load's alignment.
Volatile and overlapping accesses keep their memory operations.

On x86-64 and AArch64, two complete `i64` writes to a private 16-byte slot can
supply a same-block `i64x2` load. The pass builds the vector with a splat and
lane insertion when the slot satisfies the load's alignment. SSE2 and NEON
keep the lanes in registers, avoiding a wide reload after two narrow writes.

Full also recovers complete `i32x4` constructors from these byte facts. Four
copies of one `i32` become `vsplat`, and four extracts from at most two `i32x4`
snapshots become `vshuffle`, so C literals such as `(U){s,s,s,s}` and
`(U){a[3],b[0],a[1],b[2]}` reach the target shuffle selector. Partial lanes,
other expressions and mixed widths stay in memory.

### small-memory

`small-memory` expands `memcpy`, `memmove` and `memset` intrinsics with constant
i64 lengths from 0 to 32 bytes into exact accesses with alignment 1. `memcpy`
uses 16-byte `i8x16` chunks, then 8, 4, 2 and 1-byte chunks. Copies of at
most 32 bytes involving a fixed stack address use scalar chunks so stack
forwarding can reconstruct their fields. `memmove` and
`memset` use only the scalar chunks, because `stack-forward` and
`stack-promote` see through scalar stores only. Every source chunk is loaded
before any store, so overlap in either direction works. `memset` multiplies
its unsigned-extended fill by the repeated 0x01 pattern. A zero
length removes only the intrinsic. Each operation is expanded alone, never
merged with a neighbouring one. Variable and larger lengths stay. It also
replaces a `memcmp` of at most 32 bytes with chunked loads and compares when
every use checks for zero, either with an equality comparison or as a branch
condition. Balanced, Size and Full run it before
`stack-forward` in the inlining rounds, and the inliner charges an expandable
copy as its loads and stores.

Full on AArch64 and x86-64 also guards a short dynamic `memcmp` path for decoded
lengths. Two words cover each input when its length is four to eight bytes.
The result is the integer difference of the first unequal bytes. Other
lengths use the original intrinsic.

In large local AArch64 functions, `short-record-copies` can specialize a
copy between corresponding buffer fields when the source record carries
its signed length immediately after the pointer. Two 32-bit loads and
stores cover lengths of four to eight bytes. The original copy handles
all other lengths.

On AArch64 the pass checks unsigned length bounds for up to eight
dynamic copies per function. It uses the length expression and dominating
branches, including a merged test such as `length - 4 <= 4` with unsigned
comparison. If the whole range fits between one and two chunks of the
same width (2, 4, 8 or 16 bytes), `memcpy` and `memmove` use two loads
and two stores with no extra branch. When the length can range from
zero to eight bytes, the pass tests the width and skips all memory
accesses for zero. Neither case needs a library call.

On AArch64, a dynamic `memmove` can shift a buffer in either direction
when the pointers differ by a constant offset of one to seven bytes.
The fast path covers one to eight bytes. It loads both ends before
storing either, so overlapping ranges read the original bytes. The pass
uses known bits to skip impossible lengths. For example, if the length
is even, only two bytes need a fast path below four.

AArch64 also specializes dynamic `memcpy` and `memmove` to or from the
base of a 16- to 32-byte stack slot. It copies the first and last 16
bytes for lengths from 16 through 32, or the first and last eight bytes
for lengths from eight through 15. A short shift takes precedence when
both patterns match. The pass adds guards at up to two sites per pattern.
It skips the short shift when the length must exceed eight bytes. Other
lengths use the original intrinsic. Functions that preserve memory
faults skip these buffer optimizations.

### memory-expand

`memory-expand` is `small-memory` with a 128-byte limit for `memcpy`,
`memmove` and `memset`; the `memcmp` limit stays 32. A `memmove` longer than
32 bytes uses 16-byte chunks, so its snapshot needs at most 11 registers.
Fast and Basic run it before `stack-notrap`. They do not inline, so no inliner
prices the larger copies. Balanced, Size and Full keep `small-memory`: the 128-byte
limit after their last inlining round gave no gain on the acceptance hosts and
slowed x86-64 by 0.17%. None runs neither pass, and longer or variable
copies call the C library.

### stack-notrap

`stack-notrap` sets `notrap` on a non-volatile load or store whose address is a
slot's `stack_addr`, or a chain of constant non-negative `ptradd`s from it, when
the access ends within the slot. A fixed slot stays mapped for the whole frame,
so this holds even after its address escapes. Pointer accesses count as 8
bytes. Slots with lifetime markers qualify too: their bytes stay mapped, and an
access outside a lifetime is undefined whatever its flags say. The pass infers
no alignment. `dce` can then delete
such loads when their results are unused. Every tier except None runs it before
a `dce`: Fast and Basic once, Balanced after each round's `stack-forward`, and
Full after each `FULL_ROUND` `stack-forward`.

### memory-forward

`memory-forward` removes a same-type ordinary load when a load or store in the
same block already established its value. Two dynamic `ptradd` instructions
share an address root when their base and index resolve to the same SSA
values. Different indices can still alias. The analysis accumulates constant
i64 offsets from each root using checked signed addition.
Stores invalidate overlapping byte footprints of any type, compared with
circular modulo-2^64 distances because pointer arithmetic can wrap.
Pointer-width stores invalidate all facts. Distinct roots disambiguate a write
only when both have valid entry `restrict_params` contracts; comparisons,
block-argument passing, escapes, volatile and atomic uses disqualify a root.
`AliasInfo` is the private, function-local analysis behind this check.

Tests: `cargo test -p keel-opt --test memory_forward`.

### load-reuse

With debugger-visible homes, Balanced, Size and Full defer reuse to
`debug-load-reuse` at the end of the pipeline. Earlier reuse could let
control-flow simplification remove a breakpoint or change inlining decisions.
The pass keeps every store and the first load of a slot. It reuses ordinary
`notrap` loads of the same direct slot and type within one block at a single
known file, line, column and lexical scope. A possible trap, write, barrier
or block boundary ends reuse.

`load-reuse` makes an ordinary successful load's value available for its exact
type and canonical address in reverse postorder. A merge retains only identical
values available from every predecessor. Unprocessed predecessors supply no
facts. Chains stop after eight edges and snapshots hold at most 128 facts.
Exact stores publish their value, but forwarding a later load also requires a
prior successful read or an explicit `notrap` promise on that load. Writes
invalidate possibly overlapping facts. Register-only NEON instructions
preserve read facts in blocks and across loop iterations. They stay pinned
for FPCR and FPSR effects, so a new entry load cannot move across them.
NEON memory operations still invalidate them. Address analysis is shared with
`memory-forward`. Balanced, Size and Full run it. When reuse changes a function,
it also numbers equivalent pure expressions that depend on the reads removed
by that invocation. This cleanup preserves GCM's local copies of operandless
instructions and address calculations. It leaves unrelated expressions and
branches alone rather than creating new long live ranges after scheduling.
This late numbering is limited to 2,048 layout instructions and 8,192 value
arena entries per function; memory forwarding itself keeps its existing bounds.

For a bounded natural loop with no writes or memory barriers, every
backedge preserves the values available on entry. The header can reuse
values common to all external predecessors, with the same alignment and
eight-edge limits as an ordinary merge. This adds no loads or parameters.

For loops with writes, `load-reuse` can carry exact stored values in header
parameters. A candidate load must use a loop-invariant address SSA value. All
paths from the header to the load must preserve the field, and each backedge
must supply the last exact same-type store or carry the incoming value
unchanged. Joins can pass distinct known values as block arguments. An outer
loop can carry a field through a nested loop whose backedges preserve that
field's incoming value.

Each entry uses an available value with a successful read of sufficient
alignment or the candidate's own `notrap` guarantee. If an entry needs a new
read, the original load must execute before any observable effect or
observable trap on every path from the header. A guarded entry reads only on
the entering edge. The new read keeps the original type and flags. In
particular, the pass only reorders a potentially faulting `trap_ub` read
across another such read when both accesses already execute.

Stores stay in place. The loop analysis refuses possible aliasing writes,
volatile or atomic accesses, calls, other memory barriers, source locations,
and irreducible cycles. It examines up to 16 blocks, 128 instructions and
eight candidate reads per loop, without a fixed-point analysis. The optimizer
report counts the replaced reads as `loop-load-forwarded` and the inserted
entry reads as `loop-entry-load`.

`call-load-reuse` also reuses loads across calls whose explicit scoped
contracts promise no accessible writes, no freeing, no synchronization, no
callbacks and preserved object accessibility. It can also prove a uniquely
bound local or noninterposable body with at most 16 blocks, 128 instructions
and 512 values. Those bodies contain only whitelisted integer operations,
ordinary direct calls to already proven bodies, jumps, conditional branches
and returns. Recursive call cycles and chains deeper than eight edges have no
summary. Memory operations, trapping arithmetic, indirect calls, lifetime
operations and frame observers have no summary. Calls and the first successful
read remain in place, including when a scalar body does not terminate. This
pass is absent from tier presets pending application A/B evidence. See
[LLVM import](../frontends/llvm.md).

Block snapshots are released after their last successor is visited. Local
cleanup keeps one reusable fact table and does not allocate block snapshots.

### bounded-stack-dse (opt-in)

`bounded-stack-dse` removes an ordinary `notrap` store when a later ordinary
`notrap` store in the same block covers all its bytes. It tracks at most 64
pending stores in functions with at most 8192 layout instructions and 32768
value entries. Constant stack address propagation stops after eight scans.
Only in-bounds fixed stack objects whose addresses have no unrecognized uses
qualify. Pointer stores, volatile and atomic accesses, address escapes, frame
observers, stack save/restore, assembly and exception continuations exclude
objects or functions. Debug variable homes and function debug locations exclude
the function. Proven nontrapping reads of disjoint private stack bytes retain
pending writes. Other reads, calls, pinned instructions, lifetime starts and ends, and
instruction source locations clear the pending stores. It never removes a
potentially trapping store. Run `stack-notrap` first to expose eligible accesses;
this pass is absent from tier presets pending application A/B evidence.

Tests: `cargo test -p keel-opt --test bounded_stack_dse`.

### stack-promote

`stack-promote` promotes i8 to i64, f32, f64 and pointer fields reached only
through fixed stack addresses with constant, nonnegative, in-bounds offsets.
An access of another type keeps only the bytes it covers in memory.
The stores of a field that nothing reads are removed.
Accesses to overlapping ranges must agree in offset and type, except that a
covering integer store of a repeated constant byte may initialize a smaller
field. With `DataLayout::NATIVE64`, the accesses of a word may also mix `i64` and
`ptr`, as when a program tests an option of a reference as an integer. The pass
gives them one type first, with `ptrtoint` and `inttoptr` at the others: `i64` if
the stores write integers that are not constant and no pointer, and `ptr`
otherwise. Calls, intrinsics, volatile or atomic accesses, address comparisons and
returned or stored addresses make the slot escape. Inline assembly, frame
observers, stack save and restore and returns-twice calls exclude the
function. A lifetime marker is not an escape.

Promotion adds no block argument to an invoke's own edges. A field that a
destination needs comes from the invoke's block when that block is the
destination's only predecessor: the callee cannot write a private slot, so the
field has the same value on both edges. A normal destination with other predecessors takes the
field as a parameter through a new block that splits the invoke's normal edge.
The arguments that the invoke already passes on that edge move to the new
block's jump.
A landing pad that several invokes share reads the value that its immediate
dominator leaves in the field. That is the value at every one of its invokes
when no path from the dominator to an invoke stores to the field or starts the
slot's lifetime. Inlining a callee with several unwinding calls at an invoke
gives this shape. When such a path writes the field, the invokes carry
different values and the field stays in memory. A function with invokes uses
the backward walk of the large policy under every policy, so a landing pad
that does not read a field does not receive it. The promotion of an object
passed to an entry-block initializer call, described below, still skips a
function with an invoke or a landing pad.

A must-initialization analysis requires an exact or covering store before every
load on every path, including zero-trip paths; the pass never invents a value.
A start of the slot uninitializes it, so a load after a start needs a store
after that start. An end changes nothing.
Promoted fields become block parameters, and a store is removed only when no
overlapping read stays in memory. Limits are 256 blocks, 8192 instructions and
64 fields. Full's `stack-promote-large` and Size's `stack-promote-size` use
up to 8192 laid-out blocks and 262144 instructions. Functions outside the
smaller limits consider at most 32 eligible fields in order of access count,
with ties in instruction order. Escaped and overlapping fields do not consume
that candidate budget.
The small policy propagates possible uninitialized values forward from entry
and lifetime starts until a store defines the field. It passes initialized
values on every edge. The large policy starts at reads that need the incoming
value and walks backward to the defining stores. Reaching entry or a lifetime
start without a store rules out promotion. This walk also identifies the
edges that need block arguments. Each policy visits a block at most once per
field during propagation.

The large policy also handles a select between two fixed stack addresses.
A load selects between field values. A store updates the chosen field and
keeps the other field's old value. The pass tries this on a copy and keeps
it only when both arms promote, including the reads of the old values.
A constant byte offset after the select may identify a field.

Balanced uses `stack-promote-balanced`: the larger policy on AArch64 and the
smaller policy on x86 and Portable. Promotion can trade stack traffic for
register pressure and edge copies; the target choice preserves Balanced's
runtime gates.

On AArch64, `stack-promote-size` keeps a field in its fixed stack home when
its value is live across more than four call sites. This limits the extra
spills and callee-save traffic that promotion can introduce. Other targets
use the larger promotion policy.

In x86 Size, `stack-cleanup-size` retries fixed-slot promotion and forwarding
after the final CFG cleanup, which can expose new initialization and aliasing
facts. It can also expand a constant `memcpy` of 33 to 128 bytes that fills a
fixed stack slot. It keeps the scalar expansion when forwarding and promotion
remove the destination slot's uses and reduce the number of memory operations.
Four-byte-aligned slots use four-byte copy chunks so I32 reads can forward
directly. Empty operand-free compiler barriers can stay between private accesses.
Assembly with operands, other assembly, and frame observers still exclude the
function from those rewrites. A separate overwrite check can remove stores
whose bytes are covered by a later store in the entry block before the first
assembly instruction. Cleanup removes empty countdowns when their iteration
values have no users outside the loop.

Full and Size both run `x86-size-local` before x86 instruction selection.
It keeps long-lived loaded words on the outer add of wrapping sums and gives short
read/write pairs separate addresses so selection can fold both offsets. It
combines the extraction and scaling of single-use integer fields in 32 bits
when the scaled value fits and the scale exceeds the x86 addressing range.
An unsigned upper-bound check on a sign-extended i32 difference can use
zero extension when the bound fits a nonnegative i32 and the only other use
is in the successor reached exclusively by passing the check. Both extensions
reject negative differences. The x86 subtraction already clears the high bits.

The `x86-interrupt-asm` pass recognizes operand-free `cli` and
`sti` templates with at most a memory clobber. It expresses them with their
existing IR instructions and preserves their memory barrier and fault
behavior. Assembly sources that can introduce GNU macros keep the raw
templates.

Both policies also admit a suffix after the entry block's last memory
barrier when later loads derive from incoming pointer parameters: fresh reads
after the barrier seed the SSA values. Follow the pass with
`phi-simplify,dce`.

`stack-promote` also promotes integer and pointer fields of an object passed
to an entry-block initializer call. It seeds them from memory after the last
entry-block effect and carries them through bounded loop SSA. Every later load
must read an exact field or a pointer derived from an entry parameter, so the
pass removes the later stores. A slot with lifetime markers is not promoted
this way, because the seeding loads can come before its start; its markers do
not stop other slots. Limits are 64 blocks, 2,048 instructions and
eight fields (`cargo test -p keel-opt --test stack_cache`).

## Constant-table call versioning

Full runs `devirtualize-const-table` before its first inlining round. It turns a
call through a local constant function-pointer table into a switch of direct
calls. The table has at most eight entries, each a zero-addend pointer to a
local, nonweak, single-block leaf of at most twelve instructions. Targets have
matching scalar signatures, no explicit aggregate transport, no variadics or
returns-twice behavior, and no noinline/optnone or special frame attributes.
Subsequent ordinary inlining exposes the selected body; this pass does not
speculate target instructions.

The native eight-byte pointer layout must be explicit. An index AND mask
proves every table access in bounds; the pointer load's width and alignment are
also proved from the defined object. That load can then be marked `notrap` and
removed by DCE. Mutable, interposable, TLS, weak or underaligned tables,
nonzero-addend entries, unsupported targets, volatile loads and modules with
assembly decline. At most eight sites per function are versioned. Call-site
contracts and function mutation policies are preserved. Balanced and Size do
not run this pass.

## Ordered column-reduction tiles

The opt-in `loop-column-reduce` pass recognizes a complete square f32/f64
column sum with three ordinary arguments: input pointer, output pointer and
unsigned i64 dimension. Each output starts at positive zero and folds
`input[row*n + column]` in increasing row order. Input and accumulator types
must match. Run the pass after scalar stack promotion and combining, before
loop strength reduction or rotation.

The guarded helper runs only for `128 <= n <= 1048576`, nonwrapping matrix
and output byte ranges, and disjoint input/output ranges. The upper limit
keeps dimension products and byte lengths representable. It holds four
128-bit accumulators, covering eight f64 or sixteen f32 columns per tile.
Each lane retains the original row order; completed tiles are stored once.
Remaining columns use scalar folds. The helper never reads output memory.

The original graph handles small dimensions, overlap and failed range checks.
Recognition rejects unmatched effects, volatile or observably faulting
accesses, nonzero seeds, source metadata, stack objects and special frame or
ABI contracts. Modules with assembly decline. At most four functions are
transformed per invocation. This is a bounded column-sum recipe, not general
loop interchange. A leading dimension guard currently prevents recognition, even when it proves
the helper's size range. It remains opt-in because the wrapper and changed fallback
layout can slow small matrices; no optimization tier schedules it.

## Guarded matrix tiling

Full runs `loop-matmul` before its first inlining round on AArch64 with the
native 64-bit data layout. It recognizes a complete three-loop, square i32
matrix product with zero-based unit induction, a zero-seeded wrapping sum,
and row-major `row*n + column` addresses. Every normalized instruction must
belong to that recipe, apart from integer constants. Loads and stores must
be nonvolatile and have no observable fault. No memory or arithmetic operation
from an unmatched body is moved.

The original graph remains as the fallback. The vector path requires
`4 <= n <= 46340`, nonwrapping pointer ranges, and an output range disjoint
from both input ranges. The dimension cap keeps the original signed i32
indices nonnegative without overflow. The inputs may alias each other.
A private helper accumulates four output columns in i32x4 registers, then
handles remaining columns with scalar products. It never reads the output
buffer. Small sizes, overlapping output, and failed range checks execute
the original loop in its original store order.

Recognition is limited to four ordinary parameters (three pointers and an
i32 dimension), at most 96 input instructions and 16 blocks. At most four
functions per module are tiled. Functions with stack slots, source locations,
special frame attributes, or a disabled vectorization policy decline.
Modules with assembly decline. Other targets, Balanced, and Size do not run
this transform. This is a bounded loop-nest recipe, not a general tiler.

General loop interchange still needs loop-carried dependence and alias proofs.
For example, changing column reductions to row traversal preserves each
output's floating addition order, but changes when output stores happen.
If output overlaps input, later reads can observe different values. Such a
transform needs a nonoverlap proof or an alias-checked scalar fallback.

## Module cleanup

On x86-64, Full runs `specialize-zero-flags` before its first inlining round.
It builds at most one local copy per module for a recursive C dispatcher
whose final `i32` argument controls an early single-bit branch. The body must
have at least 128 blocks, at most 16,384 instructions, and a switch with at
least 24 cases. It must call itself directly with zero flags at least twice.
Direct calls that pass zero use the copy, including recursion inside it.
The copy has the same calling convention and signature as the original.
Calls with other flag values continue through the original body.

`constant-args` substitutes an integer or floating literal into a local body
only when every direct call passes the same literal and the function cannot
escape through data, addresses, assembly, retention or lifecycle roots. Weak,
public, variadic, returns-twice and explicit aggregate-transport functions are
excluded. The signature and call arguments stay; the body is not inlined or
cloned. In Size, `constant-returns` substitutes the integer result of a direct
call to a local definition when every return yields the same literal. A body
consisting only of the constant and return can be removed from the call site.
The same pass replaces a local helper whose entire body returns one of its
parameters with the corresponding argument.
An exact one-word byval getter becomes an eight-byte load from the original
argument. The load retains the byval read's fault behavior and does not
assume the alignment of the callee's private copy.
Argument evaluation and calls with other effects or possible faults remain.
The final CFG cleanup can then remove branches on the result without inlining
the helper.
`empty-calls` removes calls proven to have no effect, and
`unused-functions` removes functions that optimization made unreachable. Both
treat constructors, destructors, address references, relocations and assembly
references as roots. Balanced, Size and Full run them late. Full also runs
`unused-functions` after its first inlining and cleanup round so unreachable
helpers do not enter the remaining rounds.
The opt-in `compact-unused-functions` pass first compacts callee declarations that no
layout instruction references. This lets it discard inlined private Fast bodies
without leaving imports that require their local definitions. Surviving calls
keep their declaration attributes and call-site facts. Standard cleanup retains
its Fast-definition policy; frontends choose compacting cleanup explicitly.

## Loop passes

### loop-unroll

`loop-unroll` runs in Full after `loop-reduce-multi` and before `loop-rotate`.
It accepts a zero-based unit-step counted innermost loop, including one
nested inside another loop. A two-instruction signed or unsigned header leads
to a straight-line body with one wrapping i32/i64 reduction and up to two
independent additive auxiliary recurrences. Stores, calls, volatile or atomic
accesses, division, floating point, other liveouts and source locations in the
loop reject it. The pass budgets twenty instructions including the backedge,
two loads and sixteen live scalar values.

An additive update `sum + term` uses independent even and odd accumulators.
For a constant-affine update `k*sum + term`, each parity stream uses coefficient
`k*k`; their final combination is `k*even + odd`. The streams start with zero
and the original seed respectively, preserving arbitrary seeds, zero trips and
wrapping coefficients without a modular inverse. Byte and halfword loads are
admitted for affine updates; additive updates retain their i32/i64 load policy.

The pair guard checks `bound - iv >= 2` in the original signedness, keeping
increments in range. Both complete body copies run in their original order,
including loads. The original loop handles the final odd iteration. No
loop-carried floating-point operation is reassociated.

On AArch64, a wrapping sum without auxiliary recurrences can use four
accumulators when it reads one i64 or two adjacent i64s at a power-of-two
stride from 16 through 256 bytes. The address must be an invariant base plus
the shifted i64 index. These strides exceed the scale of an indexed i64 load.
A pointer advances by four rows per group, so each copy uses a constant
displacement. The replaced address does not count against the instruction
budget. The term may include i128 intermediates, high products, comparisons
and selects. The guard requires four remaining iterations. Loads keep their
original order and the scalar loop handles up to three remaining iterations.

Two contiguous i64 loads can also use four accumulators on AArch64 when
at least one runs backward. Each address uses its own invariant base and
either the loop index or an invariant last index minus the loop index.
Each pointer advances or retreats 32 bytes per group. Inputs shorter than
four iterations enter the scalar loop before pointer setup.

For a single loaded word multiplied by an i64 constant, a checked product
that contributes zero on overflow can use two NEON accumulators. The pass
matches the high word of a widened product against zero or the sign extension
of its low word. It computes the interval of inputs that fit and masks out
the others. Since the sum wraps, the pass can multiply the subtotal once
and then add the seed. Each pair uses two separate 8-byte loads. Fewer than
four rows go directly to the scalar loop.

A saturating product can branch to a constant on overflow and pass the
product directly to the sum otherwise. Before rotation, the unroller
asks `select-arms` to fold this choice only at a strided loop body whose
two paths join at the sum and index update. The resulting loop must pass
the same unroll checks as any straight-line body.

For an unsigned i64 loop that stores a byte at `base + i` and adds an
invariant runtime step, the pass groups four stores per branch. It checks
`start < bound` and `step != 0` before dividing. Only
`(bound - 1 - start) / step` increments are guaranteed to stay below the
bound. The scalar loop handles the remainder and the potentially wrapping
last increment.

### loop-rotate

Use discovery scans the function once per admitted rotation, tracking only the
at most eight header parameters and results that can be carried. The same scan
finds uses of those values outside the loop.

`loop-rotate` copies a small header test to the latch while retaining the
original guard for up to two external predecessors. The test may enter the body
on either outcome. A natural loop may contain
up to 16 body blocks and distinct early exits. Header operations are
restricted to integer constants, compares, and wrapping addition/subtraction.
Every memory access stays in its original block, so an empty loop or an early
mismatch performs no extra loads.

A header with several back edges, as a `continue` or a conditional update at
the end of the body leaves it, gets one new latch block. So does a header
whose only back edge is a conditional branch. The pass creates the latch only
when the copied test replaces a jump there. That is the case when a back edge
is an unconditional jump. It is also the case when a conditional back edge
passes a new value for a header parameter that the branch's other successor
still reads: both values are then live, so the edge needs a move, and code
generation gives that move a block that ends in a jump to the header. A loop
whose back edges are all conditional branches without such a move stays as it
is, because each already ends its iteration in one branch.

The latch takes a parameter for each header parameter that the back edges
pass different values for. A value that every back edge passes needs none.
When that value is an integer or pointer sum that only the back edges read,
as the next index of a scan is, the pass moves the sum into the latch. The
header parameter ends there, so the sum takes its register, even when an exit
between the sum's old place and the latch reads the parameter. Conditional
back edges meet only when this ends every move: each parameter that needed one
must get such a sum. Otherwise the move and its jump would remain after the
copied test, and the loop stays as it is.

Full can rotate just the direct back edge of a byte scan. One edge
increments the index and keeps the slice. The other restarts on a new slice
based on the address of the byte just read. The restart still passes through
the original guard. When the load and the restart are the only users of that
address, the pass recomputes it at the restart so the load can use indexed
addressing. A second use of the increment prevents this rotation.

A loop of at most four body blocks with one latch may carry a header result,
such as the `i + 4` of `i + 4 <= n`, into its body. The carried value becomes a
second induction variable with its own move on the back edge. Larger loops and
loops with a merged latch rotate only when the body and the exits read header
parameters alone.

The pass forwards the current header values as block arguments through up to
twelve downstream blocks dominated by the original header. Existing edge
arguments still reach shared tails. Source locations in the loop, debugger
variable homes and cycles inside the region being rotated reject rotation. Empty lexical scopes alone
allow rotation.

A loop that contains calls rotates only when some path from the first body
block to a back edge passes no call, as in a scan that calls a decoder for
rare input. No profile is consulted: the pass does not ask which path runs
more often, only whether an iteration can finish without a call. A loop that
calls on every path keeps its shape, because the jump that rotation removes is
small beside the call and the copied test would only add code. The copy is at
most the header's four instructions and its branch, whatever the size of the
body.

In a loop that contains calls, several back edges meet in a new latch only
when they all pass the same values, so that the latch takes no parameter. A
latch parameter would live in the latch alone and take a register that calls
clobber, while the header parameter it feeds crosses the call in a preserved
register. Each back edge would then need a move, and each conditional one a
jump after it. A loop without calls has no such split, and back edges that
include a jump may pass different values there.

On x86-64, a two-block loop loading 32- or 64-byte vectors at `a[i]` and
`a[i - k]` can carry a pointer and use a constant byte displacement. The pass
requires a signed, unit-step i32 counter with constant endpoints. It checks
that the subtraction cannot wrap before moving the sign extension. In Full,
a short body with an even trip count may run two iterations per backedge.
Balanced keeps one iteration per backedge. Each store stays before the next
iteration's loads, even when the rows overlap. Volatile accesses and
`-fno-unroll-loops` disable pairing.

Balanced runs `loop-rotate-reuse` after its epilogue. A rotated loop can become
one block, where `load-reuse` keeps a repeatedly stored field in a register.

### loop-jam

`loop-jam` runs in Full in front of the first `loop-vectorize`, on AArch64. It
takes an inner counted loop that updates one array, such as the row of a matrix
product, and the loop around it:

```text
for k in 0..m { let x = a[k]; for j in 0..n { c[j] += x * b[k][j] } }
```

A new loop in front of the original does four iterations of the outer loop
together, so it reads and writes each `c[j]` once and not four times. Each
element still sees the same operations in the same order, so floating-point
results do not change.

The outer loop may test, load and compute before the inner loop, on one path of
at most twelve blocks, and compute after it. The inner loop has one store, the
load of the same address, and at most one more stream of elements. Every access
must be nonvolatile and `notrap` or `trap_ub`. The budgets are 64 instructions
and four loads of the outer iteration and 16 instructions of the inner body.
Calls, other stores, source locations and values of the inner loop that are used
after it reject the nest.

The new loop does what the four iterations do before their inner loops, and then
the shared inner loop. Nothing is stored before all of its tests hold, and each
failing test continues in the original loop:

- Each iteration stays on the common path, so bounds checks keep their order.
- The inner loop runs at least 16 times.
- The inner loops of all four iterations have the same range and output.
- The output does not overlap the elements that they read, or a load in front of
  the second to fourth inner loop. That test comes before the load, because the
  address of a later load can depend on the value.

The original loop also runs the last iterations of the outer loop.

### loop-unroll-exact

Full runs `loop-unroll-exact` after loop rotation and dead-code cleanup. It
accepts counted header/body loops and rotated one-block loops with at most eight
literal iterations. Each loop may clone at most 160 instructions, within a
768-instruction function budget. Scalar integer and floating-point operations,
selections, and nonvolatile loads and stores stay in iteration order; the pass
does not reassociate recurrences. Constant folding then removes the counter.
Local forwarding then removes redundant reads using the same
readability proofs as `load-reuse`; a store alone is not such a proof. Successive stores
to the exact same scalar address collapse only when no intervening access,
trap or source location can observe the earlier store. Input reads that may
alias the field keep the writes separate. Calls, integer divisions, vector
operations, volatile accesses, unsupported control flow and debugger locations reject the
candidate. Empty lexical scopes alone do not prevent unrolling. The final induction update must not wrap in its comparison domain.

### stack-index-unroll

In x86-64 Size, a counted loop with two to eight literal iterations can
expose fixed offsets for a local array. The loop must read at least twice
through computed offsets from the same fixed stack slot. Exact unrolling
preserves access order. A bounded trial folds the offsets and forwards the
stack values. It replaces the original only when the slot has no remaining
address uses and the function has fewer instructions.

### if-convert

`if-convert` admits a branch whose two single-predecessor arms jump to the same
join, with at most eight speculated instructions and eight join parameters. It
moves the arm instructions before the decision and selects each join argument
with the original condition. Only integer constants, compares, selects,
wrapping arithmetic, logic, masked shifts and rotates, high multiply, bit
counts and integer conversions may be speculated; new opcodes do not enter
implicitly. Full's reduction passes run it on a private copy to normalize
[conditional multi-reductions](simd-ir.md#conditional-multi-reduction-normalization).

## Fast tier

Fast runs `fast-cfg, fast-local, fast-cfg, memory-expand, stack-notrap, dce,
fast-loop-reduce`. Each CFG
pass folds branches, forwards one jump-only edge per destination, removes
unreachable blocks and merges straight-line chains up to 64 instructions, with
no fixed-point loop. `fast-local` makes one reverse-postorder pass with the
`instcombine` constant, identity, cast, comparison and power-of-two rules, a
256-entry per-block table of pure expressions, and a 256-entry table that
reuses an executed division's quotient for a matching remainder. Fast builds no
dominator tree or use graph and does no GVN, inlining or loop analysis apart
from the size-capped `fast-loop-reduce` sum transform (at most 256
instructions, 16 blocks, one stream address and eight vector-expression
values). Division by zero and signed MIN/-1 still trap; signed MIN % -1 is zero.

## Terminal panic records

Full runs `thread-edges`, which includes `branch-facts`,
`fold-zero-byte-suffix`, and `outline-cold` after tail-call cleanup. Branch facts track which of the less, equal and greater
outcomes, signed and unsigned, remain possible for a pair of values. A block
with several predecessors gains a fact when every edge proves it for its own
arguments, so a rotated loop drops a check that repeats its condition. The opt-in
`range-facts` pass also propagates scoped signed/unsigned constant bounds for
i8 through i64. They also track zero/nonzero conditions and
bounded add, subtract and multiply expressions when their endpoints stay in the
relevant integer domain. Known-bit masks and unsigned remainder bounds also
supply intervals. Both operands of a conditional comparison can gain bounds,
including comparisons with bounded variables. Signed and
unsigned intervals only constrain each other when their sign region is known;
a wrapped endpoint never becomes a nonwrapping bound. Each expression query
visits at most sixteen definitions. No default tier schedules `range-facts`;
known-bits uses the same scoped analysis for checked arithmetic only.

A condition that is not a comparison counts as a comparison with zero. A switch
edge proves which case its value equals, and the default edge of a switch with
at most eight cases proves that it equals none.

The late `range-checks` pass also uses dominating bounds to remove
`uext(trunc(x))` when all possible values of `x` fit the narrow type.
For example, `index < uext(last_byte) + 1` proves that the index fits in a
byte even when the upper bound is 256. Peeling the first tag test can
separate entry and backedge guards, so the pass that peels the loop
checks again before leaving it.

Only a unique incoming conditional edge establishes a new fact; loops
with another predecessor and duplicate branch destinations do not. Facts are
restored on leaving each dominator subtree. This is neither a loop fixed point
nor a general relational range solver. A fold runs CFG cleanup and DCE so
unreachable panic records stop consuming storage.

When a branch decides an earlier select, its outgoing arguments and any
jump or return dominated by the decision can forward the chosen arm.
Other uses still read the select. If a select chooses a pointer when its
address is nonzero and null otherwise, `instcombine` can reuse the address
for a later integer test without changing the pointer itself.

### Edge threading

`thread-edges` looks at each edge into a join that ends in a branch or a
switch. The edge may decide that choice by a constant it passes, by its own
condition or by a fact that dominates it. Rust drop flags and nested `Result`
matches have this shape. A known tag can select a constant even when the
other arm carries an unknown payload. This includes a selected pointer
converted back to the integer it came from, as in a null error check.
The edge then runs its own copy of the join's
instructions and goes straight to the chosen successor. Every path runs the
same instructions in the same order as before, except the branch. Edges with
the same successor share one copy. Values of the join that later code reads
become block parameters where paths through the join and a copy meet.

A join has 2 to 16 predecessors and at most four instructions besides its
branch, constants and addresses. Calls, volatile accesses, atomics and other
barriers are never copied. The pass leaves loop headers alone, because a copy
would open a second entry into the loop, and it keeps an edge that returns to a
block that dominates the join. An edge from outside a loop that leaves through
the join stays too. Its copy would give the loop's results a second home, and
the loop could pay for the moves in every iteration. The pass runs at most two
rounds and bounds the copied instructions and visited blocks of each. A
function with debug locations, `optnone`, `naked` or `interrupt` attributes,
inline assembly or reads of the x86 flags gets `branch-facts` alone.

The edge passes allow one exception for assembly that passes a register
through a single comment with a tied input and output. The barrier stays
in place. It cannot read flags, so unrelated joins can still be threaded.

Tests: `cargo test -p keel-opt --test branch_facts`.

`fold-zero-byte-suffix` recognizes eight scalar steps that xor successive
bytes of one i64 word into an accumulator and multiply by the same odd
constant. If the word fits in 16 bits, the last six xors have no effect.
After the second xor, a single wrapping multiply by the seventh power of the
constant replaces seven multiplies. Larger words follow the original
recurrence. The skipped arithmetic must have no other users, and both paths
join before the original store.

On AArch64, `specialize-single-count-exit` duplicates one short exit path in
a large function when a signed result count is exactly one. The guarded path
uses the same reads, writes and return test as the original. Counts that can
reach the padding loop keep the original path. The rewrite requires the
duplicated definitions to stay within that path except for explicit branch
arguments.

On x86-64, `thread-entry-status` bypasses a shared status check when the
entry's fast edge supplies a constant. The slow edge still calls its helper
and checks the returned status. The pass requires the constant and status to
have no other uses and runs on large local functions.

The x86-64 Size pass `thread-constant-edges` evaluates a short integer check
using each incoming edge's arguments. An edge with a known result skips the
check. A value used beyond the check follows the selected edge through a
successor parameter when that successor dominates its uses. This pass and
`thread-boolean-edges` each bound the work in one run. The budget counts
the function scan, each bypass and the arguments it forwards, including
new successor parameters. A comparison forwards both arms. A join that
exceeds the remaining budget stays intact. Both passes run in a function with
invokes. An invoke edge enters a join only when the front end wrote arguments
on it. A known result then points that edge at the selected successor with
the arguments the successor takes. An invoke is not rewritten into a
comparison branch, so with `thread-boolean-edges` its edge keeps the join
unless it passes a constant.

A guarded loop can start with a runtime byte tag and write a constant
on its only backedge. `thread-boolean-edges` copies the guard and tag
test for the first iteration, preserving both outcomes. Later iterations
see the constant. If the loop loses its single entry, the pass discards
the change. A zero-trip loop still returns the initial tag if used.

For a private Fast function returning an i64 tag and a pointer, this pass
also checks whether a zero tag always carries null. Every edge into the
single return block must pass a known nonzero tag or a null pointer.
Then a direct recursive caller can use the pointer without selecting null
again for a zero tag. A nonzero tag can still carry null.

When every return edge supplies zero or one, a recursive caller can
forward the tag instead of constructing another one on the error path.
That path must test the tag directly or show that the masked pointer is
non-null. Testing the raw pointer alone does not prove the tag is one.

Cold outlining accepts a private Fast function with at most 256 laid-out
instructions and 4096 instruction/value arena entries. It moves a terminal trap
block containing stack records into a cold, noinline, noreturn helper with the
same return convention, then tail-calls that helper. Constants and symbol
addresses are cloned into the helper; at most six scalar live-ins are passed.
The trap block is limited to 128 instructions. Debug locations, exception edges,
inline assembly, intrinsics, returns-twice behavior and alwaysinline functions
prevent outlining. Stack addresses and opaque calls outside the selected block
also prevent it: tail-calling must not invalidate a captured caller-frame address.
The helper retains the parent's section, target feature permissions, frame and
register limits, and call declarations, but starts with conservative semantic
contracts. Every pass that moves code to a new function builds its attributes
the same way. New helpers are not reconsidered in the
same invocation, and the pass is idempotent.

This isolates cold records rather than implementing general shrink wrapping.
The ordinary frame and unwind machinery handles each helper independently.
Custom pass lists need these passes explicitly; choosing Full includes them.
