# Keel and LLVM IR

`keel-llvm` converts in both directions. The [importer](#native-llvm-import)
translates LLVM text into Keel IR by loading an LLVM 23 shared library at run
time. The exporter reads textual Keel IR and emits a complete LLVM `.ll`
module. Export is for comparing frontend and optimizer output through LLVM, not
a production LLVM backend, and needs no LLVM library. The export API is
`keel_llvm::export(&keel_ir::Module, TargetProfile::AppleArm64) -> Result<String, String>`.

Build and use:

```sh
cargo build -p keel -p keel-llvm
cargo test -p keel-llvm
./target/debug/keel-llvm --target arm64-apple-macosx11.0.0 input.keel -o output.ll
clang -Wno-override-module -c output.ll -o output.o
```

Use `-` for stdin/stdout. The CLI requires an explicit target profile; it never
infers an ABI from the host. The initial profile is Apple arm64, LLVM triple
`arm64-apple-macosx11.0.0`, data layout
`e-m:o-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-n32:64-S128-Fn32` (little endian, 64-bit pointers).
This layout, including Clang's address spaces 270–272, is checked against local
Clang output for the explicit triple by the validation script. The exporter
only emits ordinary address-space-zero pointers.
Custom triples/layouts and other ABIs are rejected. Narrow `i8`/`i16` signature
extensions deliberately map Keel `sext`/`uext` to LLVM `signext`/`zeroext` on
parameters, returns and calls; the native C fixture exercises both signed and
unsigned narrow parameters and a signed narrow return. Aggregate ABI lowering
requires a separate verified implementation; a pointer with ByVal/Sret purpose
is rejected rather than mapped naively to LLVM attributes.

The exporter verifies Keel IR first and buffers the entire translation. Any
unsupported feature fails before stdout or the destination file is written.
The CLI publishes files by a same-directory temporary file and rename, so an
existing output survives translation or write failure. Errors identify the
function, block and instruction for unsupported operations.

## Supported subset

* Integer scalar values (`i8` through `i128` internally), `f32`, `f64`, opaque
  pointers; ordinary C scalar signatures with zero or one return. `i128` ABI
  values are rejected even though internal arithmetic is supported.
* Wrapping add/subtract/multiply, bit operations, shifts, integer and floating
  comparisons, selects, scalar conversions and scalar overflow operations.
  Comparison results remain Keel `i8` 0/1; LLVM `i1` is only an intermediate.
* FP arithmetic, negate, abs/sqrt, ceil/floor/trunc/nearest-even, FMA,
  minimum/maximum/copysign; bit-exact integer-to-FP constant materialization.
  Float-to-integer conversion uses LLVM saturating intrinsics, not `fptosi` or
  `fptoui` instructions (whose invalid inputs yield poison).
* Leading/trailing-zero count (zero gives bit width), population count and
  byte-swap. No invented `nsw`, `nuw`, `exact` or fast-math flags.
* Arbitrary CFGs with block parameters, loops, switches, and parallel edges.
  Each outgoing edge is split into a unique block before PHI construction, so
  two branches to one block can carry different values.
* Fixed stack slots, dynamic allocation, stack save/restore; byte pointer
  arithmetic without `inbounds`; loads/stores retaining alignment and volatile.
  `notrap` is conservatively omitted. Memory remains untyped bytes.
* Direct and scalar indirect calls, function and data addresses, ordinary function attributes,
  internal function/global linkage, constant and writable globals, packed data
  initializers, byte arrays, zero fill, symbol relocations and byte addends.
  LLVM performs the Mach-O underscore prefixing. Symbol bytes are quoted and
  escaped; the exporter does not prepend an underscore itself.
* Existing memcpy/memmove/memset intrinsics and debugtrap/trap. No alias,
  nonnull, alignment or fault-freedom contract is inferred from pointer values.
  Definition-only restrict parameter facts map to LLVM parameter `noalias`
  on definitions only. They do not create call-site or allocation-return facts.

Ordinary user function declarations, definitions and direct calls carry
`nobuiltin`: Keel does not assign libc contracts from function names. Explicit
`llvm.*` intrinsics keep their specified semantics and do not get `nobuiltin`.
LLVM 21.1 documents this attribute as valid on declarations, definitions and
call sites; [InferFunctionAttrs](https://github.com/llvm/llvm-project/blob/release/21.x/llvm/lib/Transforms/IPO/InferFunctionAttrs.cpp)
checks the declaration itself before library-name attribute inference, while
[CallBase/SimplifyLibCalls](https://github.com/llvm/llvm-project/blob/release/21.x/llvm/lib/Transforms/Utils/SimplifyLibCalls.cpp)
checks call protection. Declaration protection is needed in addition to call
protection. No `readonly`, `willreturn` or other libc promise is invented. See
[LLVM 21.1 function attributes](https://releases.llvm.org/21.1.0/docs/LangRef.html#function-attributes).
This syntax and behavior are validated with the installed Apple Clang 21;
compatibility with older LLVM versions is not claimed.

Shifts mask the amount modulo the *left operand's* width, including oversized
or differently typed amounts. The amount is first zero-extended or truncated
to the left operand type; this preserves the low bits needed by the mask.
FP comparisons use ordered predicates except Keel `ne` → LLVM `une` and
`uno` → `uno`; NaNs and signed zeros retain their specified comparison behavior.
Ordinary FP operations assume Keel's default round-to-nearest-even environment;
strict/constrained FP, dynamic rounding and exception observability are outside
this diagnostic subset.

Semantics are grounded in `keel-ir/src/inst.rs`, `types.rs`, `memory.rs`,
`intrinsic.rs`, `function.rs`, and the shift masking in
`keel-opt/src/const_fold.rs`, plus the authoritative
[LLVM language reference](https://llvm.org/docs/LangRef.html) sections for PHIs,
shifts, saturating FP conversion, overflow, memory and mathematical intrinsics.
Keel's FP conversion contract saturates infinities/out-of-range and converts NaN
to zero for signed/unsigned 32/64-bit destinations, from both FP source widths.
The fixture covers all eight source/destination/signedness combinations.

## Explicit limitations

Unsigned remainder exports with a zero-divisor check and an explicit trap.
Integer division and signed remainder are rejected: Keel requires traps for
zero divisors and signed division overflow, whereas naive LLVM instructions
introduce undefined behavior/poison. Signed remainder MIN/-1 also needs
deliberate handling. Rotates and high-half multiply are currently rejected.
Other rejected features include vectors, atomics/fences, inline assembly, tail calls,
exception handling, debug metadata/locations, TLS, varargs/va_arg/va_start,
returns-twice, frame-address, multiple returns, aggregate parameters/returns,
and user symbols in LLVM's reserved `llvm.` namespace. Invalid IR is rejected
by the existing verifier. This is not a full-application compatibility claim.

The next useful expansion is guarded integer division and signed remainder
in reduced hot functions, with explicit trap CFGs and MIN/-1 tests. Aggregate ABI support
and full application linking need a separate design and validation effort.

## Compare before/after Keel optimization and Clang

Start with a reduced aggregate-free C function, such as `crates/keel-llvm/tests/fixtures/hot.c`.
Generate IR without `-g`. The full Keel pipeline can introduce vectors, which
this exporter rejects; the explicit scalar pipeline below omits vectorization.

```sh
mkdir -p target/llvm-compare
./target/debug/keel cc --emit-ir --target aarch64-apple-darwin crates/keel-llvm/tests/fixtures/hot.c -o target/llvm-compare/raw.keel
./target/debug/keel opt --target aarch64-apple-darwin -p inline,simplify-cfg,canonicalize,instcombine,call-contracts,simplify-cfg,gvn,stack-forward,canonicalize,instcombine,dce,gcm target/llvm-compare/raw.keel -o target/llvm-compare/optimized.keel
./target/debug/keel-llvm --target arm64-apple-macosx11.0.0 target/llvm-compare/raw.keel -o target/llvm-compare/raw.ll
./target/debug/keel-llvm --target arm64-apple-macosx11.0.0 target/llvm-compare/optimized.keel -o target/llvm-compare/optimized.ll
clang -target arm64-apple-macosx11.0.0 -S -emit-llvm -O0 crates/keel-llvm/tests/fixtures/hot.c -o target/llvm-compare/clang-O0.ll
clang -target arm64-apple-macosx11.0.0 -S -emit-llvm -O2 crates/keel-llvm/tests/fixtures/hot.c -o target/llvm-compare/clang-O2.ll
clang -O2 -S target/llvm-compare/raw.ll -o target/llvm-compare/raw-llvm.s
clang -O2 -S target/llvm-compare/optimized.ll -o target/llvm-compare/optimized-llvm.s
```

If standalone LLVM `opt` is installed, this produces verifier checks and an
actual pass-by-pass trace, for either exported input:

```sh
opt -passes='verify,default<O2>,verify' -print-before-all -print-after-all -S target/llvm-compare/raw.ll -o target/llvm-compare/raw-llvm-opt.ll 2> target/llvm-compare/raw-passes.txt
```

Apple's Command Line Tools and Xcode do not ship `opt`, `llvm-as` or `llc`;
without a separate LLVM installation, Clang acceptance and native correctness
can still be checked, but no pass trace is produced.

## Validation

On arm64 macOS, `cargo test -p keel-llvm --test export -- native` compares
native output: handwritten Keel versus LLVM at O0/O2 (loops, duplicate branch/switch edges, wrapping and
overflow arithmetic, signed/unsigned/oversized/mixed-width shifts, stack,
volatile store, memory copy, direct call, global relocations, FP NaN comparisons
and saturating conversion boundaries), then Clang C versus unoptimized and
scalar-optimized Keel through both native Keel and LLVM. It checks the
profile's data layout against Clang.
The extended fixtures cover nested stack save/restore inside a loop (including
16-byte alignment and fixed-slot survival), volatile and unaligned memory,
overlapping memmove, memset, external data, relocation addends and local
function addresses. FP checks include exact f32/f64 constant-bit round trips,
signed-zero minimum/maximum in both operand orders, sign manipulation, rounding
ties and fused cancellation. Arithmetic checks cover all six overflow ops and
zero-input bit counts through i128, plus multiple CFG backedges and mixed PHIs.
The native Keel backend currently rejects i128 multiply-overflow; those two
exported ops are compared to a Clang C `__builtin_mul_overflow` oracle instead.
NaN arithmetic payloads with unspecified results are classified, not compared
as exact bit patterns.

The ordinary-libcall reducer links an external custom `strlen` provider,
compiled separately with `-fno-builtin`. Keel and exported LLVM at O0/O2 must
preserve an unused call's side effect and a constant-string call's nonstandard
return. Optimized IR must retain both calls, and a negative control without
`nobuiltin` must fail. Trap is exercised in subprocesses
at O0/O2 and must terminate abnormally. Rust tests cover unsupported feature
families, whole-module buffering, quoted symbols, CLI errors, output preservation
and temporary-file cleanup on write failure.

Each harness invocation needs a fresh `--out` directory (default
`target/keel-llvm-validation`); existing manifests are never overwritten. The
`manifest.json` records every command and output, compiler and exporter hashes,
source revision and tool versions, and every produced artifact hash.
This is a correctness exercise, not a performance campaign or speed claim.

## Native LLVM import

`keel_llvm::import::Importer` loads a trusted LLVM 23 shared library once and
imports LLVM text in-process. Each translation creates its own LLVM context,
parses and verifies the original module through LLVM's C API, then parses and
verifies the complete Keel output. It has no build-time LLVM installation or
linker requirement. No Python process or external Keel executable is required.

```sh
cargo build -p keel-llvm --bins
./target/debug/keel-llvm-import \
  --libllvm "$(rustc --print sysroot)/lib/libLLVM.dylib" input.ll -o output.keel
```

`keel-llvm-import` is the only LLVM importer. Unsupported constructs fail the
whole module with an `llvm-import:` diagnostic, and nothing is written. Errors
keep their rejection category and context; the exact wording is not a stable
interface. Diagnostics decode names as lossy UTF-8, but supported symbols use
only ASCII letters, digits, `_`, `.` and `$`. Sizes and addends use checked
integer arithmetic, with products computed in u128/i128 before narrowing to
LLVM's u32 object and addend bounds.

Some translations are fixed choices. Overflow flags, GEP constraints and
optimizer metadata are omitted rather than turned into Keel facts. Signed
division guards MIN/-1 on masked poison paths. i1 values become canonical i8
values. FP constants keep their raw bits. memcpy becomes memmove, which also
covers LLVM's identical-pointer case. ODR copies, hidden RTTI, aggregate
parameters and sret keep their bounded acceptance checks.

`ffi.rs` holds all dynamic symbol loading, C calls, pointer handling and
resource disposal. Each translation owns its LLVM context, module and target
data, and disposes of them in dependency order on success or error. Handles
never leave the private import implementation.

The importer also retains scalar load/store alignment and function or
declaration `inlinehint`, `alwaysinline`, `noinline`, `noreturn`, `nounwind`,
`cold`, `hot` and `optnone` attributes. It keeps LLVM's ABI-default access
alignment when source IR omits an explicit alignment. Alignment never implies
`notrap`. Call-site-only attributes remain omitted because Keel has no matching
per-call representation; they are not promoted to callee or caller promises.
`optnone` preserves the request to suppress optional optimization, together with
LLVM's required `noinline` companion. It does not promise identical optimizer
pipelines or instruction selection across compilers.
LLVM permits simultaneous `cold` and `hot` hints; both are omitted when they
conflict, because Keel requires mutually exclusive frequency hints.
`--localize-odr-functions` retains its explicit no-outside-TU-reference
assertion. The CLI buffers output and atomically replaces destinations only
after verification succeeds. The Keel module is always verified in-process.
An optional `--keel PATH` adds an external `keel opt` verification step before
publication; the suite uses it to check failure handling.

The three-input harness uses the Rust API directly. Native interoperability and
rejection checks for compiler-emitted and handwritten LLVM IR run against the
CLI under `suite/ir/` through `cargo suite test-frontends`; see
[the suite README](../../suite/README.md#frontend-correctness-checks).

## Semantic contracts

The [LLVM import semantics guide](../../docs/frontends/llvm.md) explains
memory and call contracts, pointer and range facts, load-result metadata,
definedness and the exporter's known loss of ordinary memory faults.
