# Native macOS arm64 linker

`keel link` links arm64 Mach-O objects and archives into a signed, runnable
macOS executable or dylib without invoking Apple's `ld`, `lld` or `codesign`. It is an
explicit, opt-in path: `keel cc`/`keel compile` output and the suite's Clang
link path are unchanged, and native errors never silently switch linkers.

## Usage

Build the CLI with Cargo and link objects produced by Keel, Clang or Keel's
assembler:

```sh
cargo build --release -p keel
target/release/keel cc -O --emit-object main.c -o main.o
target/release/keel link main.o libhelpers.a -lc++ -o program
./program
```

On macOS the default link target is `aarch64-apple-darwin`; libSystem is always
linked, after the other libraries. An import binds to the first library that
exports it, in command-line order. Supported options:

| Option | Meaning |
| --- | --- |
| `-o PATH` | Output file (default `a.out`). |
| `-l NAME`, `-lNAME` | Link `libNAME.tbd`, `libNAME.dylib` or `libNAME.a` from the first `-L` directory that has one, else `usr/lib/libNAME.tbd` from the SDK. |
| `-L DIR`, `-LDIR` | Add a library search directory. |
| `PATH.dylib`, `PATH.tbd` | Link a built dylib or a TAPI interface directly. |
| `-dylib`, `-dynamiclib`, `-shared` | Write an `MH_DYLIB` instead of an executable. |
| `-install_name NAME` | The dylib's install name (default: the `-o` path as given). |
| `-current_version V`, `-compatibility_version V` | The dylib's `X[.Y[.Z]]` versions (default 1.0.0). |
| `-rpath PATH` | Add an `LC_RPATH` entry for `@rpath/` install names. |
| `--sysroot SDK`, `-syslibroot SDK` | macOS SDK to read interfaces from. |
| `-mmacosx-version-min VERSION` | Minimum deployment version, raised to the greatest input minimum. Without it, keel uses `MACOSX_DEPLOYMENT_TARGET`, then the SDK version, as Clang does. |
| `--dead-strip`, `-dead_strip` | Opt-in garbage collection of unreferenced functions, data and sections. |
| `--require-export SYMBOL` | Extra dead-strip root for symbols used only at runtime. |
| `--icf` | Opt-in [folding of identical code and constants](#identical-code-folding). |
| `-x`, `--strip-local-symbols` | Leave [local symbols and private externs](#local-symbols) out of the symbol table. |
| `--debug-map DIR` | Retain object snapshots in `DIR` for LLDB source debugging. |
| `--dsym PATH` | Build a dSYM with `/usr/bin/dsymutil` after signing. |
| `--system ...` | Forward the remaining arguments to the Clang driver instead. |

Any other option is rejected with a pointer to `--system`. Place `--system`
before Clang-only options so they are forwarded opaquely, including Clang's own
target, response-file, config and environment handling; see the
system-link compatibility boundary.
External Clang Wasm selection is not Keel Wasm support.

SDK discovery order is `--sysroot`, `SDKROOT`, then the SDK that
`xcrun --sdk macosx --show-sdk-path` prints. When the developer directory, from
`DEVELOPER_DIR` or `xcode-select`, is the Command Line Tools, Keel reads its
`SDKs/MacOSX.sdk` directly instead of running `xcrun`, which gives the same path.
Other developer directories, such as Xcode's, still run `xcrun`.
Linking works on any host given an SDK;
running the output requires macOS arm64.

### Library API

The `keel-link` crate takes named object/archive bytes and explicit `Dylib`
interfaces, from `Dylib::from_tbd` or `Dylib::from_macho`. `link` returns a
**not yet signed** Mach-O image plus warnings.
`write_signed` and the streaming `link_signed` write a sibling temporary file,
sign it in process, and atomically install the executable only after
signing succeeds. `Input.name` is only a diagnostic label and is never opened.

For repeated signed links, parse large unchanged Mach-O objects once with
`PreparedObject::parse`. Pass each as `MachOInput::Prepared` and pass changed
objects and archives as `MachOInput::Bytes` to `link_signed_prepared`. Keep their
original input order. The prepared object borrows its immutable Mach-O bytes
and retains parsed symbols and section descriptors. Each link selects archive
members and symbol winners, collects dead code when requested, and lays out
and signs the image. Debug maps still use the original object snapshots.

Large links use scoped workers for owned/cache input adaptation, per-object
GC preparation, the GC reachability walk, relocation, DWARF FDE decoding and
output page hashing. Small stages stay serial. The image does not depend on
the number of workers.
Native contributions that exceed a worker's share split at validated fixup
boundaries; balanced contributions, foreign relocation pairs and unwind payloads
stay whole. Workers read shared metadata and
return private results in input order, preserving layout and diagnostic order.
Page hashing reads immutable output spans, including zero-filled gaps, without
assembling another complete image buffer. `write_signed` hashes a large image
from memory on workers while it writes the file, and `link_signed` reuses the
hashes from emission, so signing reads back only the header page. Archive
selection, global symbol selection and final layout remain ordered and serial.

While workers relocate a large file image, helper threads build what depends
only on the final layout: the export trie, the function starts and, without a
debug map, the symbol table. The unwind metadata is relocated first, so that
`__unwind_info` is built at the same time. Each result is read where a serial
link would build it, so the first error is the same. The helpers count against
the worker limit.

GC walks validated native fixup ranges directly. Each object's unwind records
find the functions that own them independently, and the records that stay are
rebuilt per object; results merge in input order. After atom boundaries are
final, ordinary local definitions map to cached graph nodes independently per
object; large symbol tables use workers. This mapping demands no imports.
In a large graph, workers share the reachability walk: each claims a node
once and hands half of a long work list to a worker that waits. The live
nodes, the demanded imports and the live commons are the same in any visiting
order. A walk that meets an error, or an edge that was not decoded ahead of
it, is repeated on one thread, which reports the first error in its own
visiting order.
Globals and moving metadata retain lazy resolution. Foreign records use the
object-format pair decoder. Native writes in dead atoms are removed after
boundary validation and marking; foreign pairs retain their validation order.
GOT/stub discovery tracks each symbol's branch and GOT uses independently,
so repeated references do not rebuild keys or repeat map updates. A static branch
can still be followed by a GOT reference to the same symbol.
Local symbol targets resolve directly from their object and symbol IDs.
Definitions and commons receive stable numeric global IDs before GC. Forward
references reuse those IDs; otherwise unresolved names are interned only after
GC demands them. Each source symbol keeps its own reference flags. GC, undefined
reference aggregation and relocation read the selected target by ID. Object ID
tables omit trailing locals, including native atom symbols. Discarding a
definition does not change its ID. Imports and emitted definitions retain name
order, including weak/strong selection and per-source live import demand.

Relocation workers append rebase addresses to flat buffers. Emission sorts and
deduplicates the merged addresses once. Unwind generation decodes each object's
FDEs independently, then builds a sorted flat address index. Equal function
addresses retain the later input FDE; decoding errors retain input order.

### JIT images

`link_jit` links owned units and object or archive bytes into an image for an
in-process loader such as [keel-jit](../../crates/keel-jit/README.md). The
image is an `MH_DYLIB` laid out at a caller-chosen base, a multiple of
16 KiB, with every segment at its final address. It names no dylibs.
`JitSymbols` resolves each name the inputs leave undefined: `prior` first
(earlier images; archive extraction treats these names as defined), then
archive members and section boundaries, then `system`. The linker writes the
resolved addresses into GOT entries, pointers and page references, so the
image has no rebases, binds or chained fixups. A branch to a resolved name is
direct when it is within range and goes through the image's stub otherwise.
`redirect` gives a stand-in address for a global function the image defines:
references use it and unwind records keep the body. `slot` gives an 8-byte
word outside the image that GOT loads and stubs use instead of an image GOT
entry; such loads are never relaxed to `adrp`/`add`.

The image goes to a `JitOutput`. Its `layout` call receives every segment's
file range and address before any byte is written, so a loader can claim and
map the memory and then take each `write` straight at the segment's address.
`Vec<u8>` implements `JitOutput` and collects the image in file layout. A JIT
image has no code signature, and its UUID comes from its base address.

### Owned link inputs and compilation caches

For in-process AArch64 Darwin builds, `Assembly::into_object` or
`ObjectAssembler::finish_object` returns a semantic `keel_object::Object`.
`keel_link::link_objects` consumes named `ObjectInput` units alongside ordinary
Mach-O objects and archives. Owned units precede byte inputs in symbol-selection
order. Their undefined symbols participate in archive extraction.

The unit separates numeric atoms from named linkage symbols. Atoms carry a
section-relative location, whether it starts an independently movable boundary,
and whether it is a dead-strip root. Local assembler names are omitted; global
and undefined names retain visibility, weak-binding and common-definition rules.
The linker currently adapts atoms to anonymous local definitions internally.

Fixups name an atom or linkage symbol and carry explicit addends. A difference
is one operation, and adjacent page/low-word fixups with the same target and
addend share one operation and target calculation. A pair cannot cross an atom
boundary. Operations are ordered and nonoverlapping; their ranges are checked
at ingestion instead of reconstructed during emission. Ordinary Mach-O inputs
retain prefix/pair decoding and arbitrary-order relocation validation.
Section buffers move into the linker without synthetic object addresses,
Mach-O layout, nlist grouping, or writes to hide addends in payload bytes.

Native compact-unwind records carry their owning atom, length, encoding and
optional personality/LSDA targets directly. Ownership follows this object's
copy of a function even if a weak linkage name selects another copy. Collection
keeps a live function's unwind dependencies and discards dead records before
import and GOT planning. DWARF FDE payloads remain for fallback unwinding.
Explicit compact-unwind sections whose nonstandard fixups or labels cannot be
represented directly use the ordinary section path.

`Object::encode` writes cache version 3: a flat, explicitly little-endian header,
section/atom/symbol/fixup/unwind tables, linkage-name bytes and section payloads.
Records use fixed-width integers and alignment-one zerocopy types. They contain
no pointers, Rust enum layouts or host-sized integers. Unknown versions,
truncated entries, invalid ranges and trailing bytes are rejected. Older cache
versions must be rebuilt.

`keel_object::Cache::parse` borrows tables, names and payloads from a stable
immutable byte slice, including an unaligned subslice or mapped file.
`keel_link::link_caches` accepts named cache bytes alongside ordinary object and
archive inputs. It materializes mutable linker metadata and borrows section
bytes, copying a payload when relocation or unwind rewriting needs mutation.
Output assembly still copies live bytes into output sections. `Object::decode`
is the owned convenience path.

Cache keys, compiler-version invalidation, dependency tracking and atomic cache
installation belong to the caller. The CLI continues to use object files.
Equivalent linked behavior is the contract; byte identity with the Mach-O route
is not required. Darwin debug maps require original Mach-O snapshots, so the
owned/cache APIs reject `debug_directory`. Use the Mach-O route for debug maps
and dSYM generation. ELF owned inputs are not implemented yet.

## Code signing

The in-process signer implements the narrow linker ad-hoc contract used by
LLVM's [lld CodeSignatureSection](https://github.com/llvm/llvm-project/blob/main/lld/MachO/SyntheticSections.cpp):
`LC_CODE_SIGNATURE` points to an embedded SuperBlob containing one version
0x20400 CodeDirectory, SHA-256 hashes of 4 KiB file pages (the last page hashes
only its actual bytes), the output file name as identifier (as in ld64),
`CS_ADHOC | CS_LINKER_SIGNED`,
and the `__TEXT` executable segment extent, with `CS_EXECSEG_MAIN_BINARY` for
executables only. There
are no special slots, entitlements, requirements, CMS identity, certificate
chain or timestamp. This supports local execution and integrity checking; it
provides no Developer ID identity, notarization or Gatekeeper trust, and it is
not a general-purpose signer for arbitrary Mach-O files.

The writer hashes each 4 KiB page as it writes the image. It derives the UUID
from those page hashes and then patches it into the header page. The signer
finalizes the signature load command and `__LINKEDIT` sizes, then rehashes the
16 KiB header page it rewrote. `link_signed` reuses the writer's hashes for
every other page, which costs 32 bytes of memory per page. `write_signed`
does the same for an image of 2 MiB or more, hashing it from memory. It reads
a smaller image back, at most 64 KiB at a time, keeping at most 16 page hashes
in memory. The code limit excludes the signature itself. Signed files are
limited to 32-bit Mach-O file bounds, with overflow rejected before patching.

Output is never memory mapped while being written or signed. A fresh temporary
inode is closed before atomic replacement, avoiding premature Darwin signature
cache entries and keeping running executables intact. Failed writes or
signatures leave the destination unchanged and remove the temporary file.

## Output format

- One thin `MH_EXECUTE`, arm64 ALL, PIE/two-level namespace, base 4 GiB, 16 KiB
  segment pages, inaccessible `__PAGEZERO`, RX `__TEXT`, `__DATA_CONST`, RW
  `__DATA` and R `__LINKEDIT`. As in ld64 output, `__DATA_CONST` holds
  `__DATA,__const`, every input `__DATA_CONST` section, initializer pointers
  and the GOT. It carries `SG_READ_ONLY`, so dyld write-protects it after
  applying fixups. File-backed data precedes zero-fill data. Section alignment up
  to 64 KiB is retained. Individual and merged sections are limited to 512 MiB.
  A `b` or `bl` that cannot reach its destination goes through a
  [branch island](#branch-islands).
- `__TEXT` sections follow ld64's order: `__text`, other code, `__stubs`, the
  rest in input order, then `__unwind_info` and `__eh_frame`. Linker-made
  `__got`, `__stubs` and `__common` sections are omitted when empty.
- Equal NUL-terminated strings in `S_CSTRING_LITERALS` sections, such as
  `__TEXT,__cstring`, share one copy across all inputs, as in ld64.
- Code starts right after the load commands, as in ld64 output, not at the
  next page. The header keeps 32 bytes of padding, ld64's and LLD's default,
  besides the 16 bytes the signer needs. An `install_name_tool` edit that
  needs more load-command space fails; relink with the new names instead.
- `LC_MAIN` enters `_main` through dyld's normal libSystem startup and return
  convention; there is no synthetic crt trampoline. `_main` may be in any
  file-backed `__TEXT` section marked `S_ATTR_PURE_INSTRUCTIONS` or
  `S_ATTR_SOME_INSTRUCTIONS`, including a custom code section, but not in
  zerofill.
- `S_MOD_INIT_FUNC_POINTERS` sections are retained in order for dyld initializers.
  The linker rejects partial pointers and alignment gaps between inputs. C
  destructors use private initializer thunks calling libSystem `atexit`; see
  [C lifecycle](../frontends/c/extensions.md). When an input refers to
  `___dso_handle` and none defines it, the linker defines it as a private
  extern at the image header, so C++ static destructors can call
  `__cxa_atexit`.
- Imports use eager non-lazy binding, one GOT slot per referenced symbol and
  12-byte `ADRP/LDR/BR x16` stubs for external calls. As in ld64, a GOT load
  (`ADRP` plus `LDR x`) of an address fixed inside the image becomes
  `ADRP/ADD`, and the symbol gets no slot unless something else needs it. dyld binds imported
  pointers and rebases local PIE pointers, and indirect symbol tables describe
  GOT and stubs. Exports use a deterministic trie, so
  applications can look up their own symbols with `dlsym`. The trie's node
  order and padding match ld64's.
- The symbol table includes local functions and data, so backtraces name static
  functions. Assembler labels that start with `L` or `l` are left out. `strip`
  accepts the file. [`-x`](#local-symbols) leaves the local symbols out.
- With a minimum macOS version of 12 or later, the fixups are chained, as
  ld64 writes them: `LC_DYLD_CHAINED_FIXUPS` lists each page's chain start and
  the imports, and each pointer holds its rebase offset or import index
  (`DYLD_CHAINED_PTR_64_OFFSET`). Bind addends outside 0 to 255 use 64-bit
  import entries. Weak-coalescing slots bind through dyld's weak lookup, which
  finds a strong definition in any image before a weak one. Exports go in
  `LC_DYLD_EXPORTS_TRIE`. Older targets, and images with a pointer that is not
  4-byte aligned, get `LC_DYLD_INFO_ONLY` opcode streams instead. The default
  minimum is the SDK version, so links against a current SDK get chains.
- `LC_FUNCTION_STARTS` lists every named function in code sections, so
  profilers and crash reporters find functions in stripped images. Assembler
  temporaries and stubs are left out.
- Load commands include `LC_BUILD_VERSION`, `LC_SOURCE_VERSION` (0), `LC_MAIN`,
  a content-derived SHA-256 `LC_UUID` (current dyld refuses to launch without
  one) and `LC_CODE_SIGNATURE`.
- The linker builds a version-1 `__unwind_info` the way ld64 does: adjacent
  entries with equal encodings fold, encodings used twice or more go in the
  common table, and each page is compressed when that holds more entries. It
  has explicit no-unwind gaps, a three-slot personality table pointing at GOT slots, LSDA
  indexes and DWARF FDE section offsets. Without dead stripping, whole
  `__eh_frame` sections keep their CIE/FDE relative layout.

### Dylibs

`-dylib` (or `Options.library`) writes a thin `MH_DYLIB` with
`MH_NO_REEXPORTED_DYLIBS` instead of `MH_PIE`. `__TEXT` starts at address 0,
with no `__PAGEZERO`, and dyld slides the image. `LC_ID_DYLIB` records the
install name and versions; there is no `LC_LOAD_DYLINKER` or `LC_MAIN`, and no
`_main` is required. Every public definition is exported and is a dead-strip
root. `__mh_dylib_header` is private extern.

References inside the dylib bind directly, as two-level namespace lookup
requires: an executable cannot interpose on them. Public weak definitions go
through the GOT and weak bindings, so dyld coalesces them with
another image's copy, and a strong definition in the executable wins. Undefined
symbols must resolve through a linked library, as for executables.

An executable links against a dylib through its install name. A name that
starts with `@rpath/` needs an `-rpath` entry in the loading image, such as
`@executable_path` or `@loader_path`. `@executable_path/` and `@loader_path/`
install names are also accepted. Load commands record compatibility version
1.0.0 for every library, which any library version satisfies.

Linking the same Lua and SQLite objects with a macOS 13 minimum, keel's
executables are within 40 bytes of ld64's. Binding is eager. No link-speed or
startup performance claim is made.

## Input contract

Objects must be thin little-endian arm64 `MH_OBJECT` files, as produced by
`keel-asm` or Clang.

- Relocations: UNSIGNED (64-bit pointers; 32/64-bit differences paired with
  SUBTRACTOR), BRANCH26, PAGE21/PAGEOFF12, GOT_LOAD_PAGE21/PAGEOFF12,
  POINTER_TO_GOT, TLVP_PAGE21/PAGEOFF12, and signed 24-bit ADDEND prefix pairs,
  each with range/alignment checks. Local UNSIGNED section references keep their
  object-address addends. POINTER_TO_GOT fields are replaced without treating
  embedded bytes as an addend, matching
  [ld64](https://github.com/apple-oss-distributions/ld64/blob/main/src/ld/parsers/macho_relocatable_file.cpp)
  (Apple's assembler can leave nonzero placeholders there).
- Data: text constants, writable data and pointer constants, BSS and Darwin TLS.
  Commons are coalesced by maximum size/alignment; strong definitions override
  tentative commons; duplicate strong definitions are errors.
- Unwind: ARM64 compact encodings, DWARF-mode compact entries plus `__eh_frame`
  with explicit pointer-difference relocations, `__gcc_except_tab`, and
  personality/typeinfo references. Personality and typeinfo symbols must resolve
  through selected dylib interfaces, e.g. `-lc++`. Foreign implicit FDE fixups
  are rejected and need the system linker.
- `LC_LINKER_OPTIMIZATION_HINT` is accepted and ignored (hinted instruction
  sequences are not relaxed). Data-in-code payloads are rejected.
- Regular custom code/data sections and `N_NO_DEAD_STRIP` symbols are accepted;
  see [C sections and retain](../frontends/c/extensions.md).

## Dylib interfaces

A built dylib, thin arm64 or the arm64 slice of a universal file, provides its
`LC_ID_DYLIB` install name and the names in its export trie, from
`LC_DYLD_INFO_ONLY` or `LC_DYLD_EXPORTS_TRIE`. Weak trie entries are weak
exports. Symbols that a dylib re-exports through `LC_REEXPORT_DYLIB` without
trie entries of its own are not visible; link the re-exported library too.

TBD interfaces are read from `-L` directories and `usr/lib/libNAME.tbd` in the
SDK. Only TAPI v4 is
accepted, in the YAML subset TAPI writes: block and flow collections, plain and
quoted scalars and comments. Anchors, aliases, block scalars, multi-line
scalars and escapes are rejected. Only arm64-macos and compatible
arm64e-macos groups are admitted, and embedded or external re-exported libraries
are traversed. Runtime paths come from install names, and alias interfaces are
deduplicated. Unknown imports fail before any output is written. TAPI
availability directives, Objective-C synthesis and deployment-conditioned
symbol substitutions are not implemented. Lua, QuickJS and SQLite need libc
data imports and pointer rebasing as well as function calls; libm and pthread
resolve to libSystem.

## Archives

BSD/Darwin archives use demand extraction to a fixed point, ignoring the archive
symbol index. Every member is validated in input order, including unused ones.
A name that only commons define also extracts the first member that defines it
in a section without instructions, as Apple's linker does.
Extraction keeps symbol and section summaries while borrowing member bytes;
only selected members receive owned section payloads, relocation arrays and
debug snapshots. Extraction is whole-member. Thin and GNU long-name archives,
LTO/bitcode and universal archives require the system linker. See
[static archives](archives.md) for creating archives with `keel archive`.

## Thread-local storage

Darwin TLS supports `S_THREAD_LOCAL_REGULAR` data, `S_THREAD_LOCAL_ZEROFILL` BSS
and 24-byte `S_THREAD_LOCAL_VARIABLES` descriptors from Keel and Clang objects
and archive members. Initialized template sections precede TLS BSS in one
contiguous VM range; the first template section uses the greatest
template-section alignment. Descriptor bootstrap pointers bind to libSystem's
`__tlv_bootstrap`; the third descriptor word is relocated to a template-relative
offset with no rebase. Descriptor sections are aligned to eight bytes even when
a Clang input advertises byte alignment. If alignment would insert padding
between descriptor inputs, the linker repacks that table, placing the most
strictly aligned input that fits at each boundary. It diagnoses a remaining
gap before writing the image. `MH_HAS_TLV_DESCRIPTORS` asks dyld to
initialize descriptor keys and thunks. TLVP page relocations address eager GOT
slots; local descriptor pointers rebase and dylib descriptor imports bind
normally. Export trie entries carry the thread-local kind, and TAPI
`thread-local-symbols` are imported.

TLV accesses are not relaxed, and there is no synthesized TLS runtime; per-thread
allocation follows dyld's TLV implementation, with no extra guarantee for
over-aligned data. Legacy `S_THREAD_LOCAL_INIT_FUNCTION_POINTERS` is rejected
(on the tested OS neither Apple-linked nor native-linked probes called its
callback); use compiler guard/wrapper initialization instead.

## Weak symbols

- External section-based `N_WEAK_DEF` symbols coalesce to the first weak
  contribution, or to the first public one when some are private extern; any strong definition wins regardless of object order. A
  losing copy stays allocated, except under `--dead-strip` in an object with
  `MH_SUBSECTIONS_VIA_SYMBOLS`, where nothing references it and it is removed.
  Each copy that stays keeps the compact unwind records and FDEs of its own
  object, so unwind lookups do not mix copies. Private-extern weak definitions coalesce only statically.
- Weak dylib exports keep their TAPI identity. A strong interface is preferred
  over a weak one. Weak exports carry the export-trie flag and `N_WEAK_DEF`;
  coalescible calls go through stubs/GOT, and pointer slots take weak
  bindings: sorted weak-binding streams, or chained binds to dyld's weak
  lookup. Strong executable overrides set `MH_WEAK_DEFINES`, and opcode
  streams also get `NON_WEAK_DEFINITION` records; weak binding locations set
  `MH_BINDS_TO_WEAK`. Direct page references that cannot take part in
  dynamic coalescing are diagnosed, unless some object defines the symbol as a
  private extern weak definition. Such an object, usually built with
  `-fvisibility=hidden`, addresses this image's copy.
- Available weak imports use their dylib ordinal and the weak-import bind flag.
  A symbol referenced **only** with `N_WEAK_REF` may be absent from every
  interface; explicit weak flat lookup then lets dyld write null. (Apple's
  linker needs `-Wl,-U,_absent` for the same result.) Any strong reference
  still requires a definition or interface.
- Legacy coalesced sections, weak local/absolute definitions, aliases and
  resolvers are errors. Dynamic behavior follows dyld's image and namespace
  rules; this does not imply general interposition.

## Source debugging

```sh
keel link main.o libhelpers.a --debug-map "$PWD/program.objects" -o program
# LLDB reads the retained object snapshots directly; keep the directory.

keel link main.o libhelpers.a --dsym program.dSYM -o program
# Runs /usr/bin/dsymutil after signing; snapshots may then be removed.
lldb program
```

`__DWARF` is retained only with `--debug-map DIR` or `--dsym PATH`; otherwise a
single DWARF-omission warning is returned per link, regardless of the number
of selected objects or archive members (runtime unwind is handled independently).
The CLI prints that warning.
The linker writes exact, content-named object snapshots (including selected
archive members) to the debug directory and emits `N_SO`, `N_OSO`, `N_FUN`,
`N_GSYM` and `N_STSYM` debug-map records mapping object addresses to executable
addresses, including tentative `-fcommon` globals at their final addresses.
`--dsym` defaults the snapshot directory to the output path with extension
`debug-objects`; `--debug-map` overrides it. Use a distinct directory per
executable. Snapshot files may remain after a failed signing or dsymutil run.

In the API, set `Options.debug_directory` (an absolute UTF-8 path); `link`
returns `Executable.debug_objects` without touching the filesystem, and
`write_signed` materializes them. Callers writing the image themselves must also
write those snapshots.

LLDB source-line breakpoints, argument/local values and backtraces are tested
for unoptimized Clang and Keel `-g` C objects, both through the debug map alone
and through a standalone dSYM. Optimized variable recovery, split DWARF, debug
type archives, Swift/Objective-C debugging and arbitrary producer DWARF
extensions are outside the tested contract.

## Local symbols

A private extern (`.private_extern`, or `hidden` in Keel IR) is internal to
the link: other objects of the image resolve it, the export trie leaves it
out, and no other image can bind to it. By default its name still goes in the
symbol table, as the names of local symbols do. Apple's `ld` does the same.
`dladdr`, a debugger without debug information, `atos` and a crash report
without a dSYM read function names from that table, so removing them is the
caller's decision.

`-x` (`--strip-local-symbols`, or
`keel_link::Options::strip_local_symbols = true`) writes a symbol table with
only the exported definitions and the imports. Local symbols, private externs,
private commons and section boundary symbols are left out. This is what `ld -x`
does. It works for executables and dylibs. JIT images reject it, because their
loader resolves local names.

What stays the same with `-x`:

- `LC_FUNCTION_STARTS` still lists every function, so a profiler or a crash
  reporter finds function boundaries. It has no names.
- The export trie and the imports, which are all that dyld reads.
- A debug map (`--debug-map`, `--dsym`): the `N_OSO`, `N_FUN` and `N_STSYM`
  records carry their own names and addresses. `dsymutil` looks the address of
  an `N_GSYM` variable up in the symbol table, so a variable that `-x` leaves
  out is written as `N_STSYM`. With `ld -x` the dSYM gives such a variable the
  address 0.
- A GOT slot or stub of a name that is left out is marked
  `INDIRECT_SYMBOL_LOCAL` in the indirect symbol table.

What is lost: backtraces through `dladdr` or `backtrace_symbols` name only
exported functions, and tools without a dSYM show addresses.

Under [`--icf`](#identical-code-folding) one kind of local name goes without
`-x`: a local symbol of a removed copy whose name and address equal those of
an earlier symbol. Two objects that each compile the same static function
give that. The entry that stays answers every lookup by name or by address.

## Section boundary symbols

Raw assembler names `section$start$SEG$SECT` and `section$end$SEG$SECT` resolve
to the start and one past the end of an ordinary merged regular or zerofill
section. Assembly and objects from Clang, whose asm labels accept these exact
names, can refer to them. `keel cc` rejects such a label because it has no leading
underscore. Boundaries include inter-contribution padding but not padding after
the final contribution. They are private-extern, resolved after layout, and
have no dyld export, import or stub; GOT slots and pointer rebases work
normally. Selected input definitions (including weak and common) take
precedence over synthesis, and a name exported by a selected dylib resolves as
an import first, as in ld64.

Only `__TEXT`, `__DATA` and `__DATA_CONST` segment names are accepted.
`__DATA,__const` merges into `__DATA_CONST,__const`, so either spelling
addresses it; other `__DATA` and `__DATA_CONST` sections of the same name stay
separate, as in ld64. TLS and other special or reserved sections are excluded. A
request for an absent ordinary section creates an empty section with equal
start and end, even for a weak reference, and does not extract archive members.
This follows [ld64's boundary atoms](https://github.com/apple-oss-distributions/ld64/blob/main/src/ld/Resolver.cpp)
and [LLD's empty-section handling](https://github.com/llvm/llvm-project/blob/main/lld/MachO/SymbolTable.cpp);
the ELF linker's absent-section policy differs.

## Dead stripping

`--dead-strip` (or `keel_link::Options::dead_strip = true`) removes what no
root reaches. The default is off.

The unit of removal is an atom. In an object with `MH_SUBSECTIONS_VIA_SYMBOLS`,
which every Keel and Clang object sets, each section splits at its symbols. An
atom starts at offset 0 and at each defined symbol that is not `N_ALT_ENTRY`
and whose name starts with neither `L` nor `ltmp`. Aliases share an atom, and
an unwind record's function range joins the atoms it covers. A section of an
object without the flag is one atom, because its assembler may have resolved
references between its symbols without a relocation. Module-init,
`S_ATTR_NO_DEAD_STRIP` and DWARF sections are never split, and thread-local
descriptor sections split only at 24-byte steps.

A live atom keeps its offset modulo its section's alignment, so alignment
inside it holds and consecutive live atoms need no padding. An extern
relocation targets its symbol's atom whatever the addend. A section-relative
pointer targets the atom at its address. A relocation that crosses an atom, or
a section-relative difference into a section with several atoms, is an error.
When no atom of a section dies, the section is placed exactly as without
`--dead-strip`.

Roots are `_main` (for a dylib, every public definition), the atoms of symbols marked `N_NO_DEAD_STRIP`, sections
marked `S_ATTR_NO_DEAD_STRIP`, module-init sections, and `--require-export`
symbols. Exported symbols are not roots, so an unreferenced global function
goes even when its neighbours stay.
C `retain` produces a linker root; compiler-only `used` does not. A live TLS
descriptor keeps its template contribution and bootstrap import.

Use `--require-export _name` (or `Options::required_exports`) for executable
definitions reached only through `dlsym`, runtime-loaded DSOs or callbacks with
no static relocation edge. Names use exact Mach-O spelling, including the
leading underscore. These are roots, not an export allowlist. Private-extern or
absent required exports are errors, and required exports do not extract archive
members.

Other rules:

- Archive extraction still runs to its fixed point first, so a dead reference
  can select a member. Retained sections inside unselected members, and
  section-boundary references, do not extract members.
- Edges come from branch, page, GOT, TLVP and pointer relocations, both
  operands of SUBTRACTOR/UNSIGNED pairs, and decoded ADDEND prefixes. Dead
  imports, GOT slots and stubs disappear; live undefined references still fail.
  Dylib load commands are kept (no `-dead_strip_dylibs`).
- Live code keeps its compact unwind records and FDEs; live FDEs keep their CIE
  and personality/LSDA targets. Metadata does not root code. Unwind tables are
  rebuilt from surviving ranges. Unwind ownership must be unambiguous (one code
  contribution per record, symbolic code targets, local anchors); foreign
  implicit FDEs, external symbols in moving unwind metadata, and relocations
  crossing record boundaries are diagnosed. A losing weak copy that stays keeps
  its own unwind records.
- Boundary symbols describe only surviving atoms; a boundary reference does not
  retain a section. Mark each registration record `retain`/`.no_dead_strip` to
  keep it and its callback edges; unmarked records in the same section go.
- Debug maps omit removed atoms and keep exact original object snapshots.

References: [ld64 manual](https://github.com/apple-oss-distributions/ld64/blob/main/doc/man/man1/ld-classic.1),
[LLD mark-live](https://github.com/llvm/llvm-project/blob/main/lld/MachO/MarkLive.cpp),
[LLD unwind ownership](https://github.com/llvm/llvm-project/blob/main/lld/MachO/UnwindInfoSection.cpp),
[LLD subsection granularity](https://lld.llvm.org/MachO/ld64-vs-lld.html#subsections-via-symbols-and-warn-missing-subsections-via-symbols).

## Inspecting live imports

`keel_link::live_imports(inputs, options)` takes the same object and archive
bytes and options as `keel_link::link`. It reports the link's undefined symbol
table entries after archive extraction, coalescing and optional dead stripping.
Each `LiveImport` gives the exact Mach-O symbol name, the install name of the
selected dylib interface and whether every surviving reference is weak.
A missing install name denotes weak flat lookup. Dyld can bind a coalescible
weak export to a different image at runtime.

The probe stops after symbol resolution. A full link checks section placement,
the entry point, relocations and output constraints.

## Memory use

The CLI maps stable regular input files (reading unmappable ones) and streams
the executable through `link_signed`, so it never holds a complete output
buffer. Preparation plans section sizes and offsets without copying payloads
into output buffers. Relocation appends patched contributions once, reserving
space for their final output section. A complete owned contribution moves
into its output buffer directly. Ordinary payloads are released after merging,
while relocated `__eh_frame` and `__compact_unwind`
payloads live until unwind generation. DWARF bounds are validated even when
debugging is omitted, but DWARF payloads are only snapshotted when requested.
`link_to` writes directly into an empty `Write + Seek` sink. The byte-returning
API reserves and keeps the full image.

This reduces copies but is not out-of-core linking: input section copies,
symbol/relocation metadata and merged output sections still use memory. Inputs
must stay unchanged until linking completes. Outputs and debug snapshots are
installed by atomic replacement, so using an input path as the output does not
truncate a mapped inode.

## Branch islands

A `b` or `bl` reaches 128 MiB either way. In an image larger than that, a
branch that cannot reach its destination goes to an island: `adrp x16`,
`add x16, x16` and `br x16`, which reach 4 GiB either way. The destination is
the branch's target, or the stub of an imported or public weak one. No option
controls this, and an image in which every branch reaches is laid out as
before.

Islands stand in groups between the contributions of code sections in
`__TEXT`: after one input section's bytes and before the next one's. A group
may follow the first contribution and each later one that ends 32 MiB or more
past the previous group. A first contribution of 32 MiB or more has a group
before it too. A branch uses the group nearest to it, and the branches that
use a group share one island per destination. ld64 spaces its island regions
further apart and chains `b` instructions through them; the single jump
through x16 is LLD's form.

A group moves the code after it, which can put more branches out of reach.
The linker plans again until no group needs more room, and in each round
also reserves room for the branches that the round's own growth will put out
of reach. A group can end up with a few bytes of padding after its islands
when such a branch reaches after all.

Limits:

- A branch needs a group within 128 MiB, and no group stands inside one
  input section. An input section of more than 224 MiB can leave a branch in
  its middle without a group, and that branch is still reported as
  `BRANCH26 out of range`.
- Islands have no symbols and no unwind information. `LC_FUNCTION_STARTS`
  marks where each group starts.
- JIT images get no islands.

References: [ld64 branch islands](https://github.com/apple-oss-distributions/ld64/blob/main/src/ld/passes/branch_island.cpp),
[LLD thunks](https://github.com/llvm/llvm-project/blob/main/lld/MachO/ConcatOutputSection.cpp).

## Identical code folding

`--icf` (or `keel_link::Options::icf = true`) keeps one copy of functions that
are the same and gives every name of the others the address of that copy. It
does the same for [constants without a name](#constants). The default is off,
and `--dead-strip` does not turn it on. The two options work alone or together.
JIT images reject it.

Folding makes two functions compare equal by address. Use it only for programs
that never rely on distinct functions, or distinct constants without a name,
having distinct addresses.

The unit is the [dead-strip atom](#dead-stripping), so `--icf` alone has the
same input rules as `--dead-strip` and reports the same errors with the prefix
`icf:`. Without `--dead-strip` every atom is a root and nothing is removed for
being unreferenced.

Two atoms fold when all of these hold:

- Both are non-empty atoms of a regular `__TEXT` code section with the same
  segment and section name, attributes and alignment, in objects with
  `MH_SUBSECTIONS_VIA_SYMBOLS`, and both start at the same offset modulo that
  alignment.
- Their bytes are equal and their relocations have the same places, kinds and
  addends.
- Each pair of relocation targets is the same. A dylib import, a public weak
  definition and a section boundary symbol compare by name, because a public
  weak definition is reached through a slot that dyld binds by name. An
  absolute symbol compares by value. Any other definition compares by the atom
  it is in and its offset there, where two atoms that fold count as the same
  atom.
- Their unwind information is equal: the same number of compact unwind records
  and FDEs at the same function offsets, with equal encodings, FDE and CIE
  bodies, personalities and LSDAs. Two LSDAs are equal under the rules of this
  list, with their GOT-relative fields compared by target. An FDE's padding is
  not compared.

The comparison runs to a fixed point. It starts from the assumption that all
atoms with equal bytes and relocation shapes are the same, then separates
atoms whose targets differ until nothing changes. One pass that compares
targets by address would miss callers that differ only in which copy of a
folded function they call, identical recursive functions and identical
cycles. Only the atoms that refer to a separated atom are compared again, so
the depth of a call chain does not limit folding.

The copy of a function that stays is the first in input order. The others
contribute no bytes, relocations, unwind records, FDEs or function starts.
Under `--dead-strip`, an LSDA referenced only by a removed copy goes too. Every
symbol of a removed copy stays in the symbol table and the export trie with
the address of the copy that stays, at the same offset inside it. The one
exception is a local symbol whose name and address equal those of an earlier
symbol, which is [listed once](#local-symbols). Debug maps describe only the
copy that stays.

### Constants

An atom of data folds when all of these hold:

- It is in a regular section named `__const` of `__TEXT`, `__DATA` or
  `__DATA_CONST`. The image maps all three read-only. `__DATA,__const` and
  `__DATA_CONST,__const` are one output section, and their atoms fold with
  each other. An atom of `__TEXT,__const` never folds with one of
  `__DATA_CONST,__const`.
- Every symbol in it is a local, linker-private label: a name that starts with
  `l`. Compilers give those to constants that have no identity in the
  source, such as the table of a `switch`, the initializer of a local array, a
  promoted literal or a virtual table. A constant with any other name, local,
  private extern or exported, keeps its own address, because a program may
  compare the addresses of two named objects or use one as a unique key. A
  label marked `N_NO_DEAD_STRIP` also keeps its atom.
- No unwind record names it as an LSDA. LSDAs compare, so that functions with
  equal ones fold, and stay with their functions.
- Its bytes, relocations and relocation targets equal those of another such
  atom, under the rules above for code. The fixed point covers both: a table
  of pointers to functions that fold is one table, a function and its jump
  table fold as a pair, and functions that differ only in which copy of a
  constant they read fold.

The section's alignment and the atom's offset are not compared. Of the equal
copies, the one whose address is known to be the most aligned stays, and of
those the first in input order. An atom at offset `o` of a section with
alignment `2^a` has an address that is a multiple of `2^min(a, t)`, where `t`
is the number of trailing zero bits of `o`. Every reader that needed some
alignment of a removed copy therefore still gets it.

A folded constant has no entry in the symbol table, as before folding, and
its pointers get no rebase or bind.

Any other data stays as it is. Writable sections can never fold. Other
read-only sections are left alone because a program may walk one from end to
end, as a table of records between
[section boundary symbols](#section-boundary-symbols), where a missing record
changes what the program does. Literal sections are covered under
[Not supported](#not-supported).

Limits:

- A constant with a section-relative relocation, such as a pointer to a
  `__cstring` literal in a Clang object, does not fold.
- A constant without a name does not fold into an equal one with a name.
- Functions that differ only in which public weak definition they call do not
  fold. For C++ objects, `-fvisibility=hidden` makes template instances
  private and lets their callers fold.
- A label belongs to the atom that starts at its address, so a label that
  marks the end of a function or of a constant is a name of the next atom.
  The linker cannot tell that it measures the atom before it, and folding
  moves one without the other. When the next atom folds, the label takes the
  address of the copy that stays, which can be before the function it was
  meant to end. When the atom before the label folds and the label's atom
  stays, a reference to the start reaches the copy that stays, and the label
  is where it was. A program that measures code as the difference between an
  end label and a start label, or walks a table from a start label up to an
  end label, then computes a wrong size or reads other data. Nothing is
  reported, so link such a program without `--icf`. Compilers reach the end
  of a constant as its start label plus an offset, which follows the copy.

References: [LLD ICF](https://github.com/llvm/llvm-project/blob/main/lld/MachO/ICF.cpp).

## Not supported

No general ld64 compatibility is claimed. Not supported: bundle or static
executable output; re-exporting libraries from a dylib; `-undefined
dynamic_lookup` and flat namespaces; framework search; reading
`LC_REEXPORT_DYLIB` targets; custom entry points; legacy `S_COALESCED` sections (other than `__eh_frame`);
local/absolute weak definitions; symbol aliases and resolvers; general
interposition; Objective-C metadata; legacy TLS initializer sections;
arm64e/PAC; data-in-code synthesis;
`__literal4`, `__literal8` and `__literal16` deduplication, with or without
`--icf`; relaxation
other than GOT loads; LOH optimization; linker
scripts and order files. Unsupported options and forms are diagnosed.

Only macOS 27 with the macOS 27 SDK has been tested; an older minimum version in
`LC_BUILD_VERSION` is not evidence of compatibility with older releases.

## Testing

```sh
cargo test -p keel-link -p keel
cargo test -p keel --test macho_link
```

The Rust tests cover signing (buffered vs streaming equivalence, independent
SuperBlob/CodeDirectory decoding, page hashes, short reads/writes, injected I/O
failures, re-signing rejection, overflow bounds), CLI output with an explicit
minimal SDK and empty `PATH`, input-as-output replacement, dead-strip graph
rules, folding of identical code and constants, the symbol table with and
without local symbols, and branch islands. Portable tests run on any host; runtime and `codesign --verify --strict`
assertions run only on macOS arm64, where tampered fresh inodes are also checked
to fail verification and be killed at launch.

## Format references

The implementation follows the SDK's `mach-o/loader.h`, `nlist.h`,
`arm64/reloc.h` and `compact_unwind_encoding.h`, and:
[ld64 design](https://github.com/apple-oss-distributions/ld64/blob/main/doc/design/linker.html),
[dyld sources](https://github.com/apple-oss-distributions/dyld),
[dyld TLV initialization](https://github.com/apple-oss-distributions/dyld/blob/main/libdyld/ThreadLocalVariables.cpp),
[chained-fixup definitions](https://github.com/apple-oss-distributions/dyld/blob/main/include/mach-o/fixup-chains.h),
[nlist weak-symbol definitions](https://github.com/apple-oss-distributions/xnu/blob/main/EXTERNAL_HEADERS/mach-o/nlist.h).
