# Unwind metadata

Keel's native backends emit call-frame information (CFI) by default for every
function. The `.cfi_*` assembly directives describe how to recover the caller's
stack and saved registers. They are metadata directives, not executed unwind
instructions. On Linux, the assembler turns them into `.eh_frame` records and
relocations. On Darwin, it can also produce compact-unwind records.

`cc` and `compile` accept explicit controls:

```sh
keel cc --target x86_64-unknown-linux-gnu -Os \
  -fno-asynchronous-unwind-tables input.c --emit-object -o input.o
```

The compiler has independent synchronous and asynchronous table requests.
Synchronous tables default off and asynchronous tables default on; the last
flag for each request wins. Optional CFI is emitted while either request is
enabled, so `-fno-asynchronous-unwind-tables` omits it unless
`-funwind-tables` is also given, as in Clang. GCC documents
both requests in its [code generation options](https://gcc.gnu.org/onlinedocs/gcc/Code-Gen-Options.html).
For a build that wants neither request, pass both negative options. They are
independent of optimization level, CPU features, address models and `-g`.
Wasm retains its separate output contract and rejects these native flags.

## What omission means

The flag gates compiler-created CFI during emission. It leaves instruction
selection, allocation, stack frames, callee-saved preservation and function
alignment unchanged, so `.text` bytes are identical with tables on and off.
Debug line and variable information remain available with `-g`.

CFI written explicitly in inline/file-scope assembly is preserved. The assembler
still processes that CFI normally, so a file can still contain `.eh_frame` even
when optional compiler tables are disabled. Standalone `keel asm` behavior is
unchanged. Raw CFI that relies on an enclosing compiler-created CFI procedure
must supply a valid procedure when that compiler procedure is disabled.

A function with an exception-handling personality retains its required CFI and
LSDA association. Current native exception handling is supported on AArch64
Darwin; Linux's existing exception-handling rejections remain unchanged. Removing
ordinary frame tables means callers must not rely on unwinding or stack traces
through those ordinary frames. Omission does not itself create a kernel-specific
unwinder, ORC tables or frame-pointer policy.

## Library API

`UnwindTables::All` is the default. `UnwindTables::RequiredOnly` suppresses
optional compiler-created metadata. `EmissionOptions` combines this policy with
an optional x86 address model, independently of `CodegenPipeline`.

Pass it with `keel_codegen::Request::emission`, then call `text`, `program`
or `program_chunks`. The `compile*` shorthands use the default policies. Cached AArch64 leaf bodies use the same policy as ordinary
functions. The policy is scoped to one call; it uses no process-global state.

On Darwin, a frame built on a frame record has a compact unwind encoding. An
object of such frames has `__compact_unwind` records and no `__eh_frame`, unless
a function names a personality other than `___gxx_personality_v0` or
`___objc_personality_v0`. The [compiler design](../compiler/design.md) lists
the layouts that keep an `__eh_frame` entry. A front end with its own
personality routine assembles with
`keel_asm::ProgramAssembler::with_compact_personalities(CompactPersonalities::Any)`
to give those functions compact records too. An image holds at most three
personalities with compact records; keel-link reports a fourth as an error
that names the routine and the object.

Tests cover source, typed and chunked object parity on both Linux targets and
Darwin, explicit assembly CFI, flag ordering, `-g`, kernel-address relocations,
native C++ exceptions through required Darwin frames, the compact encodings of
frames with saved registers, and a personality under another name.
