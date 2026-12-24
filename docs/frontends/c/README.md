# C frontend

Keel compiles C11 with selected GNU extensions. Native targets are AArch64
Darwin, AArch64 Linux and x86-64 Linux; WebAssembly has a narrower frontend
and backend subset. This is not full GCC or Clang language compatibility.

`keel-c` preprocesses C source and compiles one translation unit to one module:
`keel cc in.c -o out.s`. `keel cc -E` prints the preprocessed text. `.i` inputs
and the library's `compile` API skip preprocessing; the `preprocess` API
returns text that `compile` accepts. Line markers (`# 12 "file.c"`) carry
source files and lines through to diagnostics and `-g`; output whitespace and
columns need not match Clang.

## Supported areas

- Native preprocessing, declarations, expressions, control flow and constant
  evaluation, including the GNU forms needed by the pinned kernel fixture.
- Structures, unions, packed records and enums, bit-fields, aggregate values,
  initializers and target-dependent layout.
- Native calls, varargs, aggregate ABI transport, TLS and executable lifecycle
  metadata, within the target's documented ABI subset.
- Bounded VLAs, cleanup attributes, GNU case ranges, union casts, statement
  expressions, type queries and overflow builtins.
- Scalar atomics and selected generic atomic builtins.
- GNU vector types, vector expressions and selected x86 intrinsic headers.
- Symbol visibility, weak definitions, checked function aliases, sections,
  retention and function optimization attributes.
- File-scope assembly and checked extended inline assembly, with a broader
  x86-64 constraint set than AArch64.

Beyond ISO C11 the frontend accepts `__attribute__((..))`, `#pragma pack`,
`__asm("_name")` symbol renames, C23 enums with a fixed type, zero-length
arrays and empty structs, block pointers (`^`, as plain pointers), `__int128`,
`typeof`, `__auto_type`, `__extension__`, statement expressions, `a ?: b`,
case ranges, range designators, computed `goto`, selected `__builtin_`
operations and `_Generic`. `setjmp` and friends are marked `returns_twice`.

Statements, blocks, records, declarators and operands may nest 1,024 levels
deep. Labels and `else if` links do not count.

## Preprocessing

Phase 2 line splicing precedes comment removal and preprocessing
tokenization. Macro expansion uses argument prescan, stringification,
placemarkers for empty pasted arguments, and rescanning with the remaining
input. As in GCC and Clang, a macro is disabled only while its own replacement
is rescanned, so deferred repetition macros expand once per later scan. C and
GNU named variadics are accepted; GNU
`, ## __VA_ARGS__` distinguishes missing and explicitly empty arguments.
Conditional expressions use 64-bit signed and unsigned preprocessing integers
with short-circuit evaluation. `defined` produced by macro expansion is
accepted, as in Clang.

Quoted includes search the including file's directory first, then `-I`
directories, `-isystem` directories, embedded compiler headers and system
directories. Angle includes skip the first step. `include_next`, `#import`,
`__has_include_next`, include guards and canonical-path `#pragma once` are
supported, as are `#line`, line markers, `#error`, pragma forwarding,
`_Pragma`, `__FILE__`, `__LINE__`, `__BASE_FILE__`, `__FILE_NAME__`,
`__INCLUDE_LEVEL__` and `__COUNTER__`. `#ident` and extra tokens after a
directive have no effect. Includes and macro argument nesting are limited to
200 levels, and each expansion has a token and work limit. `-D` and `-U` apply
in command-line order after the predefined macros.

Includes and `__has_include` queries keep spaces, commas and macro names
inside literal header names. For example, a macro named `version` does
not change `<version.h>`. With `#include HEADER` or `__has_include(HEADER)`,
Keel expands `HEADER` before looking up the file.

`keel cc` defaults to `-std=gnu11`, which omits `__STRICT_ANSI__`, allows
conditionals within function-like macro arguments, and treats an empty
argument to a macro whose only parameter is `...` as omitted. `-std=c11` defines
`__STRICT_ANSI__` and turns these extensions off. `-include FILE` loads forced headers in
command-line order after `-D` and `-U`. `-nostdinc` keeps explicit search
directories and skips embedded headers and host SDK discovery.
`-fmacro-prefix-map=FROM=TO` rewrites file-name macro expansions. When
multiple maps match, the last one wins.

For a single raw C input with object output, `-Wp,-MMD,FILE` writes a Make
dependency rule for the object, source and non-system headers.
`-save-temps=obj` leaves the preprocessed C and assembly beside the object.
`-Wundef` warns when an undefined identifier is interpreted as zero in a
preprocessor condition.

The preprocessor scans about 4,096 tokens at a time. It can split long lines
of ordinary text and emit runs of simple macro calls as soon as their
replacements are complete. Expansion limits apply across chunks. Directives,
unfinished calls and replacements that need further rescanning can keep a
larger run in memory. An unterminated comment in the main file still takes
precedence over directive errors. An unmatched quote is an error only in
program text.

A header keeps its tokens for later inclusions until its include guard is
defined or `#pragma once` applies. The preprocessor then releases them.
It records the positions of inactive groups and tokenizes them only if a
later inclusion activates them. Including a header again after `#undef` of
its guard scans it again.

With at least two frontend workers, the driver can preprocess raw inputs of
256 bytes or more on a worker while the main thread lexes and parses. The
worker sends preprocessed tokens through a queue of up to four batches. The
lexer keeps location and pack state across batches. A serial frontend keeps
the preprocessed text until parsing finishes. Preprocessing diagnostics come
first. A preprocessing error suppresses lexer and parser diagnostics. The
producer finishes preprocessing even if lexing stops early.

Use `--frontend-threads 1` for a serial frontend. Under GNU make, the
[jobserver](../../toolchain.md#sharing-gnu-makes-worker-limit) can lower
the number of workers available to the frontend. The driver uses the text
path for `.i`, `-E`, saved temporaries, dependency output
and shared header lexing. Library callers can use
`compile_raw_with_diagnostics_and_workers` for overlap, or continue to pass
preprocessed text to `compile`.

For raw-source batches, `PreprocessCache::preprocess` and
`BatchCompiler::compile_raw` reuse caller-owned header contents and unexpanded
lexical tokens. `keel cc -flto --reuse-header-lexing a.c b.c` enables the same
cache for a CLI invocation. The default keeps the existing per-TU caches.
Each TU has fresh macros, counters, include search, include guards and pragma
once state. The first inclusion per TU rereads disk contents and compares
bytes before reusing tokens, including same-length edits. Canonical paths key
storage; tokens receive the current include spelling for locations and
`__FILE__`. No expanded header output is cached. The CLI drops the cache before
merging and optimizing the owned translation units. Caller-owned storage grows with
distinct headers until the caller clears or drops the cache. Headers must stay
stable during each call, as with ordinary preprocessing; edits between calls
are allowed. Reuse saves lexical work when a batch shares headers; retained
header contents and tokens can increase peak memory during preprocessing.

The preprocessor runs no external commands and has no Clang fallback. Gaps
include trigraphs, universal character names in identifiers, C23
`__VA_OPT__` and newer directives, date and time builtins, dependency output,
complete framework lookup, Clang-specific pragma semantics and exact
diagnostics. `#warning` is accepted without output. The implemented semantic
pragma is `pack`. The CLI uses C11 mode.

## Target environment

`predefined_macros` generates integer types, ranges, literal suffixes, printf
formats, endian markers, atomic constants, floating-point limits and
data-layout macros for the LP64 targets from shared type descriptions. Darwin
`int64_t` is `long long` and Linux `int64_t` is `long`; `intmax_t` is `long`
on both. Darwin `wint_t` is signed and Linux `wint_t` is unsigned. Darwin
`long double` is `double`, and Linux has 80-bit `long double` layout macros.

`__KEEL__` and `__KEEL_VERSION__` identify Keel, alongside Clang 18.0.0 and
GCC 4.2.1 compatibility identities. These select source paths; they do not
promise compiler parity. CPU and vector feature macros are not copied from the
host. Standard capability macros report incomplete complex and VLA support and
no C threads implementation. `__has_builtin`, `__has_feature` and
`__has_attribute` use a conservative registry of what Keel implements; unknown
names return zero, ignored attributes are not reported, and `cleanup` reports
zero. Externally Clang-preprocessed files reflect Clang's answers instead.
`keel cc -E -dM` dumps the final macro set for either target.

## Sysroots and deployment

`--sysroot` (also `-isysroot`) selects the target SDK. Native lookup uses
`<root>/usr/include`, preceded by `<root>/usr/include/x86_64-linux-gnu` on
Linux, and Darwin frameworks use `<root>/System/Library/Frameworks`. An
explicit root adds no host include directories, and `-I`/`-isystem` paths are
not rebased. Native Linux uses `/` when no root is given and the target
matches the host. The macOS driver consults `SDKROOT`, then the SDK path
reported by `xcrun --sdk macosx --show-sdk-path`, which it reads directly for
the Command Line Tools. The library API leaves SDK selection to its caller.

The macOS deployment version defaults to 11.0. `-mmacosx-version-min` and
`MACOSX_DEPLOYMENT_TARGET` select the deployment macros; SDK selection does
not change them. `keel cc` does not link, so pass the same version to the
[native Mach-O linker](../../linking/macho.md) or the system linker.

## Compiler-owned headers

`include_str!` embeds ten C11 headers in the compiler, so installation needs no
source checkout or Clang resource directory. The same files serve every
target, with conditional ABI macros. `stddef.h` supplies target types,
`offsetof`, `max_align_t` and libc's `__need_*` inclusions. `stdarg.h` exposes
the frontend's `__builtin_va_list` and variadic builtins. `stdint.h` and
`limits.h` wrap sysroot headers with `include_next` in hosted environments and
stand alone otherwise. `float.h` uses the generated format limits;
`FLT_ROUNDS` describes the default rounding mode. `stdbool.h`, `stdalign.h` and
`stdnoreturn.h` provide the C11 spellings. `stdatomic.h` maps the C11 atomic
API to Keel's atomic builtins. `ptrcheck.h` supplies Darwin's pointer
annotations with bounds checking reported unavailable. The x86 vector headers
are described in [x86 intrinsics](../../targets/x86_64/intrinsics.md).

Libc headers, libraries, startup objects and runtime helpers come from the
target SDK. Keel does not ship a libc.

## Lowering

The driver uses up to two available frontend workers by default. After
parsing, native function validation and lowering use the same worker budget.
The driver starts a pool only when there are at least 16 function definitions
and at least 2 MiB of typed body nodes, and budgets 1 MiB of nodes per worker.
The library's `compile_with_diagnostics_and_workers` takes an explicit budget.
`BatchCompiler` applies its budget across translation units and runs each
unit's frontend serially.

Workers lower function bodies against the complete declaration tables.
The translation unit's reachability walk still controls emission order,
including the interning of strings, initializer bytes and debug information.
`LanguageOptions::definition_order` then sorts the functions by definition,
so an edit that adds or removes a call does not move other functions. `keel cc`
sets it with `-flto-partition=balanced`.
Calls and addresses that depend on an unprototyped declaration's first call
are lowered during that walk. Worker count does not change the emitted
module or diagnostic order.

`-funsigned-char` and `-fsigned-char` set the signedness of plain `char`.
`-fshort-wchar` selects unsigned 16-bit wide characters and UTF-16 wide
strings with the `L` prefix. These choices apply to predefined macros and
literal types. The `u` and `U` prefixes always select 16-bit and 32-bit
unsigned code units respectively. For example, `sizeof(u"hi")` is six
bytes, including the terminator. Put numeric escapes above ASCII in the
prefixed literal itself. Keel rejects them in a plain literal adjacent to
a wide literal.
`-ftrivial-auto-var-init=zero` initializes uninitialized automatic objects,
except declarations marked `__attribute__((uninitialized))`.
`-fno-delete-null-pointer-checks` keeps potentially faulting accesses
observable in the IR optimizer.

The driver supports `-Wvla`, `-Wmissing-declarations`,
`-Wmissing-prototypes` and GCC-style `-Wcast-function-type`, plus the
pinned Linux build's `-Werror=…`
checks for implicit declarations and types, prototypes, return types,
incompatible pointer types, designated initializers and date macros.
`-Wenum-conversion` uses C enum identities at implicit conversion sites.
`-Wimplicit-fallthrough` and `-Wimplicit-fallthrough=5` check reachable
switch edges and recognize GNU fallthrough attributes.
`-Wframe-larger-than=BYTES` reports the native static frame including spills
and register saves. Runtime-sized allocations are excluded.
`-Wall` enables unused-object, label, typedef and value checks, along with
implicit-int, return-type and enum-comparison diagnostics.
`-Wextra` enables enum conversions, function-pointer casts, mixed-signedness
comparisons, empty bodies and attribute-based fallthrough diagnostics.
`-Wunused` enables the unused diagnostics independently. `-Wextra` in
combination with `-Wall` or `-Wunused` also checks unused parameters.
Specific diagnostic switches take precedence over groups in either order.
Group membership is limited to Keel's implemented diagnostics.

- **Parsing.** C cannot be parsed without knowing which names are types, so
  the parser keeps scopes, type-checks as it goes and builds a typed tree in
  which every implicit conversion is an explicit `Cast`. IR generation follows
  the tree.
- **Assignment order.** Keel currently computes the destination of a scalar
  assignment before evaluating the right operand. Compound assignment also
  reads the old value first. In `a[i] = f()`, a change to `i` inside `f`
  leaves the destination unchanged. C allows either operand to run first.
  Use separate statements when the order matters.
- **Static arrays.** For integer elements up to eight bytes wide, the parser
  packs consecutive positional integer literals into runs of bytes. This
  applies to file-scope arrays and local `static` arrays. Designators and
  expressions end a run. Automatic arrays keep individual stores.
- **Locals.** A scalar or vector local whose address is never taken and that is
  not `volatile` becomes an SSA builder variable; everything else gets a stack
  slot. Assigning one lane of a vector counts as taking its address. A declaration without an initializer starts a new value each time it
  is reached, so a local declared in a loop does not carry its value round the
  loop. Loops seal their header after the back edge, and labels are sealed at
  the end of the function.
- **Debugging native code.** Use `-O0 -g` to inspect and edit locals in
  memory. With `-O1 -g`, `-O2 -g`, `-O3 -g` or `-Os -g`, Keel keeps
  eligible scalars up to eight bytes in SSA and describes their registers
  and spills with DWARF location lists. Keel can also track a struct of
  up to 16 bytes initialized in the entry block as two adjacent values.
  It must be read through those same pieces and never modified or passed
  by address. The debugger can display it while both pieces are available.
  Volatile objects keep stack homes. A debugger can report an optimized-out value, especially
  across assignments, calls and branches. Use `-gline-tables-only` for
  source breakpoints and backtraces without local variable or type data.
  The last of `-g`, `-gline-tables-only` and `-g0` wins. Debug builds
  can still change instruction selection and runtime. Measure with the flags
  used for deployment.
- **Debug types.** Type checking compares `Ty`s, in which a typedef is the
  type it names, an enum is `int` and qualifiers are gone. A declaration also
  records a `Sugar` (`types.rs`) tree that adds typedef names, enums and
  qualifiers back for debug info. Only compound statements and `for` loops
  that declare variables become debug scopes.
- **Aggregates** are addresses: a struct-typed expression evaluates to a
  pointer to its bytes, assignment copies (loads and stores up to 64 bytes,
  `memmove` beyond, since the source may alias the destination), and calls
  pass them `byval` and return them `sret`. The frontend freezes by-value
  argument bytes when later arguments or callee evaluation may change memory.
- **Temporaries.** Slots the frontend makes for values, not objects, carry
  lifetime markers, so frame layout can give disjoint ones the same bytes.
  An argument snapshot lives to the end of its call. A call result, complex
  value, union cast or volatile snapshot lives to the end of its full
  expression (C11 6.2.4p8): its expression statement, initializer,
  condition or return. Named locals and compound literals get no markers.
  With `-g` nothing is marked.
- **Initializers** are flattened to (offset, value) items while parsing.
  Locals are zeroed and then stored to; static objects become bytes plus
  relocations.
- **Emission.** External definitions are always emitted; other functions are
  emitted only when something emitted refers to them. An inline-only
  definition becomes a local copy. A GNU `extern inline` body is never
  emitted. At `-O2` and `-O3` the inliner may copy the ones that emitted code
  calls, unless they use inline assembly or call an `always_inline` function;
  every other use refers to the external definition. `-flto` leaves such calls
  alone. A file-scope `extern` or non-inline
  declaration requests public emission unless the function is `static`. See
  [function attributes](../../compiler/function-attributes.md#c-declarations-and-contracts).
- **Qualifiers.** Expression qualifiers survive pointer arithmetic,
  dereferences, casts, decay, members, typedefs, `typeof`, `__auto_type`,
  conditional pointers and function returns. Volatile aggregate reads use
  explicit qualified accesses, and copies involving volatile storage never
  become `memcpy` or `memset` calls. Local objects too large for IR stack slots
  are diagnosed.
- **Alignment.** Access alignment comes from stack slots, global declarations,
  rounded local addresses, `__builtin_assume_aligned` and pointer offsets, and
  is written into `MemoryFlags`. Copy chunks get the alignment of their byte
  offset. Unknown pointers and unresolved block parameters have alignment one,
  and packed accesses are not strengthened. Alignment never implies `notrap`,
  immutability or alias freedom.
- **Faults.** A faulting non-volatile access is undefined behavior in C, so
  every non-volatile load and store carries `trap_ub`. Volatile accesses keep
  observable faults.

Target facts come from `Options::target`. All native targets are LP64.

| Target | Plain `char` | `va_list` | `long double` |
| --- | --- | --- | --- |
| `aarch64-apple-darwin` | signed | `char *` | `double` |
| `x86_64-unknown-linux-gnu` | signed | SysV's one-element `__va_list_tag` array | x87 80-bit layout, values rejected |
| `aarch64-unknown-linux-gnu` | unsigned, as is `wchar_t` | AAPCS64's 32-byte `__va_list_tag` struct | binary128 layout, values rejected |

Where values are rejected, `long double` is an opaque type: declarations
parse, but values are errors. An arm that a constant condition of `?:` never
selects may contain them. On x86-64 Linux `__float128` and
`_Complex long double` are opaque the same way. The C frontend does not map `long double` to F80. The
[wasm32 profile](../../targets/wasm/README.md#freestanding-c-frontend) is ILP32.

## Implementation notes

- **Target capabilities.** Both native AArch64 targets define
  `__ARM_FEATURE_UNALIGNED` for ordinary loads and stores.
- **Computed goto.** `&&label` is the label's number in its function, starting
  at 1, and every `goto *p` jumps to one shared dispatch block that switches
  on that number; the switch becomes a jump table. When every computed goto in
  a function subscripts the same immutable, nonvolatile pointer table, the
  frontend switches on the subscript instead. The table must have a supported
  constant layout, at most 4096 entries and at most twice as many entries as
  address-taken labels; zero destinations trap. Other forms keep the numeric
  lowering for the whole function. Numbers work in static tables, and
  `&&a - &&b` offsets work.
- **Atomics.** `_Atomic(T)` is a separate type (`Ty::Atomic`) for native-width
  integers, pointers, float and double, and for `__int128` where the target has
  16-byte atomics. AArch64 always has them. x86-64 has them only with CX16
  (`--cpu-level v2` or `--target-features cx16`); without it, each 16-byte
  atomic is an error that names those options. The same rule sets
  `__GCC_HAVE_SYNC_COMPARE_AND_SWAP_16` and the answer of
  `__atomic_always_lock_free(16, 0)`. Reads are atomic loads, and
  assignment, compound assignment and `++` are atomic stores or
  read-modify-writes, all seq_cst. GCC's `__atomic_*` and `__sync_*` and
  Clang's `__c11_atomic_*` builtins become IR atomic instructions;
  `compare_exchange` stores the old value back to `*expected` only on failure.
  It passes both orders, using seq_cst for a failure order that is not a
  constant, and branches on the compare-and-swap's flag. The `_weak`
  spellings and a constant nonzero weak argument give a weak
  compare-and-swap. `__sync_bool_compare_and_swap` returns the flag.
  Float and double operations use integer representations and CAS loops.
  Generic buffer operations support naturally aligned 1, 2, 4 and 8-byte
  objects, and 16-byte objects under the same rule as `__int128`. Atomic pointer `++` and `--` scale by the pointee size; pointer
  `+=` and `-=` are unsupported.
- **`__auto_type`** declares one variable with a plain identifier and an
  initializer, following
  [GCC's rules](https://gcc.gnu.org/onlinedocs/gcc/Typeof.html). The name
  enters scope after the initializer. Bit-fields and incomplete values cannot
  supply the type, and inference is not allowed in parameters, members,
  typedefs or type names.
- **`__builtin_debugtrap()`** emits the resumable `debugtrap` intrinsic
  (`brk #0xf000` on Apple ARM64, `int3` on x86-64). Code after it stays
  reachable; without a debugger it normally raises SIGTRAP.
- **Integer constant expressions** are evaluated exactly at every width up
  to 128 bits. Signed overflow and `<<` into or past the sign bit wrap, and
  out-of-range floating conversions saturate, with NaN giving 0, as GCC and
  Clang do. Division by zero and shift counts outside `[0, width)` of the
  left operand's type are not constants. An enumerator of a 128-bit type
  must have a value that fits 64 bits, and `switch` on a 128-bit integer is
  diagnosed. Conversions between 128-bit integers and floating types fold in
  constant expressions but are rejected at run time.

**Decisions.** Integer constant evaluation has one exact kernel,
`crates/keel-c/src/int_const.rs`. Shift counts out of range in a constant
context are rejected, not clamped as Clang does. Constant `__int128` ↔
floating conversions fold exactly; runtime support through compiler-rt calls
is separate work. `switch` on `__int128` stays a parser error. A 128-bit
enumerator is accepted only when its value fits 64 bits, and
`enum : __int128` is not supported. Complex ↔ `__int128` conversions stay
rejected in every context until runtime `__int128` ↔ floating conversions
exist, since a complex conversion goes through its element type. Once the
kernel is the only folder, irgen's literal folds will run only at `-O0`, so
the optimizer sees one IR shape at every other level.

The planned C11 initializer model settles these behaviors, not all of which
are implemented yet. An initializer overridden by a later designator is
skipped together with its side effects, as Clang and GCC do. A GNU range
`[a ... b] = e` evaluates `e` once. Wide-string element types are checked by
name on every target. The GNU flexible-array forms that Clang rejects stay
accepted: designators into the member, and file-scope compound literals.

## Boundaries

Support for a syntax or attribute does not imply every GCC extension or every
placement is supported. Unknown attributes can still be accepted without
semantic effect; code must not depend on that behavior. `naked` and `interrupt`
metadata do not establish executable entry/return support.

Multidimensional automatic block VLAs, VM typedefs and pointers, dependent
parameter bounds and prototype-only `[*]` have a bounded implementation.
[Jump checks](extensions.md#cleanup-aware-jumps) prevent entry past a variably
modified declaration. Functions with such types cannot use `alloca`.
Float and double complex values support a bounded arithmetic and ABI subset.
Multiplication and division call the target's compiler-runtime helpers.
Keel diagnoses extended complex types and complex varargs. Old-style definitions support
explicitly typed integer, float, double and pointer parameters. Nested
functions, `_Atomic` structs, generic atomics outside the native size subset,
block literals and the Blocks runtime are unsupported.

Keel does not ship a complete system SDK, libc or compiler runtime. Vendor
intrinsic headers are subsets. Kernel acceptance uses pinned, preprocessed
64-bit inputs and an explicit feature policy; it is not a general Kbuild driver.

## References

- [Language extensions and layout](extensions.md), including [library builtin policy](extensions.md#c-library-memory-builtins).
- [Function attributes and optimization policies](../../compiler/function-attributes.md).
- [AArch64 inline assembly](../../targets/aarch64/c-inline-asm.md) and [x86 inline assembly](../../targets/x86_64/c-inline-asm.md).
- [x86 intrinsics](../../targets/x86_64/intrinsics.md) and [Wasm frontend](../../targets/wasm/README.md#freestanding-c-frontend).
- [Linux integration](../../../suite/integration/linux-kernel/README.md) and [application tests](../../../suite/README.md).

Tests in `crates/keel-c/tests/` define the accepted and diagnosed cases. Test
programs use both external Clang preprocessing and Keel's native
preprocessing, compile with and without optimization, and must behave like
Clang. The [suite](../../../suite/README.md) builds applications and scalar
library kernels from pinned upstream sources.
