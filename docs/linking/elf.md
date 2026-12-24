# x86-64 ELF executable linker

`keel link` has a native, host-independent ELF64 executable path for x86-64
Linux. It consumes relocatable objects from Keel, Clang or GNU as, regular
archives (including CLI-loaded GNU thin archives) and ELF shared-library interfaces, resolves symbols and relocations,
and writes an `ET_EXEC` image without invoking a system linker. It can
cross-link from macOS. See [AArch64 Linux](#aarch64-linux) for the native ARM path.

On x86-64 Linux, [keel-jit](../../crates/keel-jit/README.md#linux-x86-64)
uses `elf::relocatable::link_jit` for archive selection and partial linking.
The loader applies relocations at the final addresses in its memory arena.

The default executable layout writes extended ELF section counts and
`SHT_SYMTAB_SHNDX` companion tables for symbol section indexes at or above
`SHN_LORESERVE`, including dynamic exports. Script layouts retain their
existing section-count limit.

## Usage

Linux is the default link target on an x86-64 Linux host; select it explicitly
elsewhere with `--target x86_64-unknown-linux-gnu`:

```sh
cargo build --release -p keel
cat > start.s <<'ASM'
.text
.globl _start
_start:
mov eax, 60
mov edi, 42
syscall
ASM
target/release/keel asm --target x86_64-unknown-linux-gnu start.s -o start.o
target/release/keel link --target x86_64-unknown-linux-gnu start.o -o program
./program; echo $?   # 42, on x86-64 Linux
```

The entry symbol defaults to `_start`. The kernel's initial stack (argc, argv,
environment, auxiliary vectors) is passed through unchanged; calling `main`,
exiting and any runtime initialization are the startup code's job. When an
input object defines `main` and none defines `_start`, `keel link` adds the
installed C runtime and C library itself (see
[Hosted C programs](#hosted-c-programs)):

```sh
keel cc --target x86_64-unknown-linux-gnu --sysroot ubuntu -O --emit-object hello.c -o hello.o
keel link --target x86_64-unknown-linux-gnu --sysroot ubuntu hello.o -lm -o hello
```

| Option | Meaning |
| --- | --- |
| `-o PATH` | Output executable (default `a.out`). |
| `-e SYM`, `--entry SYM` | Entry override; scripts may define a validated physical entry. |
| `-T PATH`, `--script=PATH` | Bounded GNU script for static x86-64 final layout. |
| `-z max-page-size=SIZE` | LOAD alignment override; decimal or hexadecimal. |
| `-z stack-size=SIZE` | Request a main-thread stack size in `PT_GNU_STACK`. |
| `-r`, `--relocatable` | Emit an ELF relocatable object without applying final addresses. |
| `--whole-archive`, `--no-whole-archive` | Enable or disable unconditional archive member inclusion. |
| `--start-group`, `--end-group` | Search an archive group to a fixed point; groups may nest. |
| `-L DIR`, `-LDIR` | Add a library search directory. |
| `-l NAME`, `-lNAME` | Search `libNAME.so`, then `libNAME.a`, in each directory. `-l:FILE` selects an exact filename. |
| `-Bstatic`, `-Bdynamic` | Switch how subsequent `-l` options search. |
| `--static`, `-static` | Static library search only; shared inputs are rejected. |
| `--sysroot DIR` | Search target-relative library directories under `DIR`. |
| `-nostdlib` | Add no C runtime objects or C library to a hosted link. |
| `-nostartfiles` | Add the C library but no C runtime objects. |
| `-pie`, `-no-pie` | Write a position-independent executable or a fixed-address one (last option wins). Hosted links default to `-pie`, other links to `-no-pie`. |
| `--dynamic-linker PATH` | Interpreter path (default `/lib64/ld-linux-x86-64.so.2`). |
| `--no-dynamic-linker` | Name no interpreter. `-static -pie` implies it; see [Static PIE](#static-pie). |
| `--defsym=NAME=VALUE` | Define `NAME` as an address, or as another defined symbol with an optional `+N` or `-N`. |
| `--dependency-file=FILE` | Write a make rule that lists the inputs. |
| `-Map=FILE`, `-Map FILE`; `-M`, `--print-map` | Write a map of the output's sections and symbols by address to `FILE`, or to standard output. The format is LLD's, with symbol names not demangled. Not available with `-r` or a linker script. |
| `--compress-debug-sections=METHOD` | Accepted for `gcc -gz`; a method other than `none` warns, because the output is not compressed. |
| `--disable-new-dtags`, `--enable-new-dtags` | Record `--rpath` as `DT_RPATH`, or as `DT_RUNPATH` (the default). |
| `--rpath PATH`, `-rpath PATH` | Emit `DT_RUNPATH`; repeat to join paths with colons. |
| `--fatal-warnings` | Fail without output when the link has warnings. |
| `--gc-sections`, `--no-gc-sections` | Opt-in section garbage collection (last option wins). |
| `--relax-got`, `--no-relax-got`; `--relax`, `--no-relax` | Address definitions in the x86-64 output directly instead of through the GOT (the default), or do not (last option wins). |
| `--merge-constants`, `--no-merge-constants` | Opt-in record and exact string pooling (last option wins). |
| `-S`, `--strip-debug` | Omit input `.debug_*` sections. |
| `-s`, `--strip-all` | Omit `.symtab` and debug sections. |
| `-X`, `--discard-locals`; `-x`, `--discard-all` | Omit `.L` temporaries, or every local symbol, from `.symtab`. |
| `-E`, `--export-dynamic`, `--no-export-dynamic` | Export every visible definition in `.dynsym`, or only those a linked shared library looks up (the default; last option wins). |
| `-shared`, `-soname NAME`, `-h NAME`, `-hNAME` | Write a shared library; see [Shared libraries](#shared-libraries). |
| `--hash-style=gnu`, `sysv`, `both` | Dynamic symbol hash tables (default `gnu`). |
| `--build-id`, `--build-id=sha1`, `none`, `0xHEX` | Write `.note.gnu.build-id` with a digest of the output (the SHA-1 of the SHA-1 digests of each MiB) or the given bytes (default `none`). `fast` and `tree` mean `sha1`, `md5` writes its first 16 bytes, and `uuid` writes random bytes. |
| `--as-needed`, `--no-as-needed` | List subsequent shared libraries in `DT_NEEDED` only when a strong reference binds to them, or always (the default). |
| `--push-state`, `--pop-state` | Save and restore the `--as-needed`, `--whole-archive` and `-Bstatic` settings. |
| `--fix-cortex-a53-843419` | Work around this erratum; see [AArch64 Linux](#aarch64-linux). |
| `-m elf_x86_64`, `-m aarch64linux` | Select the target, and treat the command line as a compiler driver's; see [Compiler drivers](#compiler-drivers). |
| `@FILE` | Read more arguments from `FILE`. |
| `--` | End of options. |
| `--target aarch64-apple-darwin` | Use the [Mach-O linker](macho.md) instead. |
| `--system ...` | Forward to the Clang driver instead. |

Other options are rejected. As in GNU ld, a known multi-letter option may take
one dash: `-entry=SYM` is `--entry=SYM`, and `-export-dynamic` is
`--export-dynamic` rather than `-e xport-dynamic`. `-Ttext=`, `-Tdata=` and
`-Tbss=` are rejected; set section addresses in a linker script. `--target`
also accepts `--target=TRIPLE` and `-target TRIPLE`. Native Linux links also search the conventional
x86-64 Linux library directories. Cross links consult only explicit paths and
`--sysroot`, never host Darwin directories, and nothing is downloaded.

### Compiler drivers

GCC, Clang and rustc run a linker with a complete command line: they name the
startup objects, `libgcc` and the C library, and always pass `-m`. With `-m`,
`keel link` therefore adds no runtime of its own, and `AS_NEEDED` in library
scripts means `--as-needed`.

A link to `keel` named `ld.keel` or `ld` is that linker. It targets the host
when the command line has no `-m`, and answers `--version`, `-v` and `--help`
in the form that CMake, Meson and libtool look for:

```sh
ln -s "$PWD/target/release/keel" ~/bin/ld.keel   # a directory in PATH
clang -fuse-ld=keel hello.c -o hello
ln -s "$PWD/target/release/keel" tools/ld        # GCC knows no other name
gcc -Btools hello.c -o hello
RUSTFLAGS="-Clinker=clang -Clink-arg=-fuse-ld=keel" cargo build
```

These driver and build-system options are accepted and change nothing, because
the output is already that way or because they only tune how a linker works:
`--eh-frame-hdr`, `--allow-shlib-undefined`, `--no-copy-dt-needed-entries`,
`--no-add-needed`, `--sort-common`, `--icf=MODE`, `--color-diagnostics`,
`--no-keep-memory`, `--warn-common`, `--warn-shared-textrel`,
`--no-warn-execstack`, `--no-warn-mismatch`, `--no-warn-rwx-segments`,
`-O<N>`, `-EL`, `-rpath-link DIR`, and `-z` with `now`, `lazy`, `relro`,
`noexecstack`, `separate-code`, `text`, `undefs`, `nostart-stop-gc` or
`common-page-size=N`. Three of these ask for something keel does not do, but
the output works the same without it: imports bind at startup even with
`-z lazy`, `--icf` folds nothing, and `-z pack-relative-relocs` and
`--pack-dyn-relocs` leave relative relocations in `.rela.dyn`. Static output
has no `GNU_RELRO` range, even with `-z relro`.

`-plugin`, `-plugin-opt` and `-flto` are accepted because GCC passes the first
two to every link, but no plugin runs: LLVM bitcode and GCC objects that hold
only LTO data are errors.

The library API is `keel_link::elf::link(&[Input], elf::Options)`, which returns
image bytes and warnings without filesystem access. The CLI maps or reads the
inputs, writes a temporary file beside the destination, sets executable
permissions on Unix (mode 0644 for `-r`) and renames it into place; a
failed link preserves an existing output. Allocated image size is limited to 512 MiB.

For bounded GNU script final linking through the library API, see
[GNU linker scripts](gnu-scripts.md).

## Supported scope

- Little-endian x86-64 ELF64 `ET_REL` objects with the System V/Linux OS ABI.
- Allocated PROGBITS code, read-only constants, writable data and NOBITS BSS.
  Within each permission/zero-fill class, input sections are grouped by output
  section name in input order, at the first contribution's position. As in the
  GNU ld default script, `.text.*` goes in `.text`, `.rodata.*` in `.rodata`,
  `.data.rel.ro.*` in `.data.rel.ro`, other `.data.*` in `.data`, and likewise
  `.bss`, `.tdata`, `.tbss` and `.gcc_except_table`; other names are their own
  output section. Adjacent contributions with the same output name, type and
  permissions share one section header. Each contribution keeps its own
  alignment, symbols and relocations. Mergeable strings and constants are kept
  without deduplication unless `--merge-constants` is given. Power-of-two alignment is bounded by the 512 MiB image limit.
- Local, global, absolute, common and weak symbols. Strong definitions override
  commons and weak definitions; commons combine maximum size and alignment; the
  first weak definition wins. Undefined weak references resolve to zero. Strong
  duplicate definitions and unresolved references are errors. The most
  constraining visibility among all symbols of a name applies. Same-named locals in
  different objects keep distinct identities.
- RELA relocations: `R_X86_64_NONE`, `64`, `PC32`, `PLT32`, `GOTPCREL`, `32`,
  `32S`, `PC8`, `PC64`, `GOTPCRELX` and `REX_GOTPCRELX`. Ordinary static calls bind directly.
  For selected section or common definitions, canonical 64-bit RIP-relative MOV
  address loads (`REX_GOTPCRELX` or `GOTPCREL`) become LEA, and calls and jumps
  through the GOT (`GOTPCRELX` or `GOTPCREL`) become direct, so they need no GOT
  slot. `--no-relax-got` keeps the loads, calls and jumps through resolved slots.
  Imports, undefined weak and absolute symbols, nonstandard addends/prefixes,
  overlapping relocation fields and other instruction forms keep the GOT.
  AArch64 output, linker scripts and partial links keep every GOT reference.
  Instruction lengths do not change. S + A and
  S + A - P use ELF64 address arithmetic, which wraps modulo
  2^64. The wrapped result is then overflow-checked against the field: `32`
  as unsigned, `32S` and the PC-relative fields as signed. A PC-relative
  reference across the top of the address space, or across the
  canonical-address gap with `PC64`, uses the short wrapped distance. The
  default and script layouts share this encoder.
- The default layout uses base `0x400000` and the maximum page size (4 KiB on
  x86-64, 64 KiB on AArch64) for LOAD alignment. The file and program headers
  are followed by read-only data, code, the RELRO data of dynamic output, then
  the other writable data and zero-filled BSS. Each LOAD starts on a new page
  in the address space. The code LOAD also starts and ends on a page boundary
  in the file, as GNU ld's `-z separate-code` does, so no data is mapped
  executable. The other LOADs continue the file where the previous one ended,
  at an address one or more pages further on. There is a non-executable
  `GNU_STACK` header. Static output has no interpreter. Static startup applies
  [IFUNC relocations](#indirect-functions-and-unique-objects) when present.
  Shared libraries and static PIE use base 0.
- Section headers and local/global symbol tables for `readelf`, `nm` and
  debugger function bounds. Input `.debug_*` sections are kept; see
  [Debug information](#debug-information). Other nonallocated PROGBITS
  sections, such as rustc's `.rustc` crate metadata, are copied too, even with
  `--strip-debug`. `.comment` and tool metadata (`.note*`, `.gnu*`, `.llvm*`,
  `.stab*`) are omitted silently.
- `.eh_frame` inputs (PROGBITS or `SHT_X86_64_UNWIND`) merge into one section,
  with a generated `.eh_frame_hdr` and `PT_GNU_EH_FRAME` search index. See
  [Runtime unwind scope](#runtime-unwind-scope).
- Dynamic output includes a writable `DT_DEBUG` slot for the loader and
  debugger. Its `.dynamic`, GOTs, `.data.rel.ro` and preinit/init/fini arrays
  form a `PT_GNU_RELRO` range that ends on a 4 KiB boundary, so the loader
  makes them read-only once relocations are applied. Imports bind eagerly, so
  their GOT is part of the range.

Not supported: REL relocations, other allocated notes, unrestricted GNU
scripts, identical-code folding and general relaxation. Unsupported sections,
flags, relocations and options are errors. This is not a general GNU ld
replacement.

`-r` output keeps contribution identities and relocations instead of applying
GNU ld's default coalescing and unwind compaction, so intermediate files and
some final addresses differ from GNU. It preserves COMDAT groups, common and
weak selection and linked section indices. It rejects REL relocations and
extended section-index output, and scripted partial links are unsupported.

## Debug information

Each `.debug_*` output section concatenates the input sections of that name
in input order, as GNU ld does, after the loaded image and with address 0.
DWARF offsets between debug sections are section-symbol relocations, so each
unit's debug data stays consistent. In `SHF_MERGE | SHF_STRINGS` sections such
as `.debug_str` and `.debug_line_str`, equal strings are stored once; suffixes
of longer strings are not shared.

Supported debug relocations are x86-64 `R_X86_64_64`, `32`, `32S`, `DTPOFF64`
and `DTPOFF32`, and AArch64 `R_AARCH64_ABS64` and `ABS32`. Debug relocations do
not extract archive members or keep sections alive under `--gc-sections`. A
field naming code or data that COMDAT selection or GC discarded holds 0, or 1
in `.debug_ranges` and `.debug_loc`, where 0 would end a list.

Debug sections compressed with zlib (`SHF_COMPRESSED`, as `-gz` and some GNU as
builds write by default) are decompressed; the output is never compressed.

An object whose debug sections are compressed with zstd or in the older
`.zdebug` form, use another relocation type or have unexpected flags keeps none
of them, and the link warns. `-S` omits all
debug sections from executables; `-r` output keeps them with their
relocations. Linker-script links keep no debug sections.

`.symtab` keeps input local symbols for debuggers and profilers, except `.L`
temporaries in mergeable sections, which GNU ld and LLD also drop. Hidden and
internal definitions become local symbols, as the gABI requires.

## Static archives and shared libraries

Regular GNU/BSD `ar` archives (for example from [`keel archive`](archives.md))
are extracted lazily, left to right, and each archive is rescanned for newly
introduced dependencies until no more members are needed. Strong unresolved
references and the entry symbol pull members; undefined weak references do not.
An archive's strong definition can replace an earlier common. Unused members
are not linked, so their duplicate symbols do not conflict, and only selected
regular-archive members get full target/relocation validation. Whole-archive
controls include otherwise unused members. Explicit groups rescan their
archives to a fixed point and may nest. Outside a group, repeat an archive
after its users when dependencies cross archives.

Each archive occurrence decodes a candidate's ELF, group, relocation and symbol
metadata once. Extracted members leave stable empty slots, preserving scan order
without shifting later members. Cached demand summaries and selection plans are
recomputed only when a selected COMDAT signature changes that candidate's group
retention. Unselected candidates never reserve signatures. Provider searches
follow the original scan order.

The CLI snapshots GNU thin archives by reading member paths relative to the
archive. This materialization validates all member objects and regenerates an
index. Library callers use `archive::materialize_thin` with an explicit reader,
then pass the resulting regular bytes to the selection API.

Library callers can retain an `elf_selection::Selection` and pass it to
`elf::link_selected` or `elf::relocatable::link_selected`. Selection retains
COMDAT plans and parsed shared-library interfaces while borrowing the original
bytes, so linking does not repeat archive selection or interface preparation.
The CLI uses this route. `Selection::inputs()` and the raw-input link APIs remain
available. A selection may be linked repeatedly without cloning its plans.

Final linking requires the same effective entry used for preparation. Resolve
`Options::effective_entry()` before selecting; it includes script `ENTRY` and
explicit overrides. A mismatch returns an error before image emission. Partial
linking requires a selection prepared with an empty entry root. Target, DSO and
output-mode validation still runs when linking a prepared selection.

```sh
keel link --target x86_64-unknown-linux-gnu start.o libhelpers.a -o program
keel link --target x86_64-unknown-linux-gnu start.o -L target-libs -lhelpers -o program
```

Supplying ELF shared libraries produces a dynamically linked `ET_EXEC`, or an
`ET_DYN` with `-pie` (see [Position-independent executables](#position-independent-executables)). The
linker reads their dynamic symbol tables, default symbol versions and SONAMEs;
it does not embed their code. At run time the loader performs eager `GLOB_DAT`
and writable `R_X86_64_64` relocations. PLT32 calls use short indirect stubs
through imported GOT slots, and GOT-based function addresses equal the address
seen inside the DSO.

A non-PIC executable may also take an imported function's address directly.
The function's stub in the executable then becomes its address in every module,
as the psABI describes, so function pointers still compare equal. The stub
jumps through its own `JUMP_SLOT` record.

Imported `STT_OBJECT` data that non-PIC or PIE code addresses directly gets a
copy relocation, as GCC's default PIE objects expect for globals such as `stdout` and
`optind`. Direct references are PC32, 32, 32S, PC64 and read-only 64-bit
fields on x86-64, and PREL, ABS32, read-only ABS64, ADR, ADRP and low-12
fields on AArch64. The executable reserves `st_size` bytes in `.dynbss`,
aligned like the library's definition, defines the symbol there in
`.dynsym` so the library binds to the copy too, and emits `R_X86_64_COPY` or
`R_AARCH64_COPY`. Every reference then resolves to the copy at link time;
GOT loads keep their `GLOB_DAT` slot. Imported data without a size is an
error. Dynamic relocations into read-only sections are diagnosed;
compile such code with `-fPIC`. Lazy binding is not implemented.

### Position-independent executables

`-pie` writes an `ET_DYN` executable with `DF_1_PIE` in `DT_FLAGS_1`. It
always has an interpreter and `.dynamic`, even without shared libraries. The
image keeps the default layout and its `0x400000` link address; the kernel and
the loader move it by the difference between the load address and the first
`PT_LOAD`. The linker emits `R_X86_64_RELATIVE` or `R_AARCH64_RELATIVE` for
each 64-bit pointer into the image and for each GOT slot of a definition in
the image, including copied library data. `.got` is writable so the loader can
fill those slots. Absolute symbols, TLS offsets and undefined weak references
stay fixed. A 64-bit pointer in a read-only section, and any 32-bit or shorter
absolute field that targets the image, is an error that names the input
object, target and section; compile that code with `-fPIE` or link with
`-no-pie`.

- A visible executable definition is exported in `.dynsym` when a linked shared
  library looks it up: an undefined reference, or a preemptible definition the
  executable interposes. `-E` exports every visible definition, for libraries
  loaded with `dlopen`. Strong undefined references in a shared library
  can pull definitions from later archives.
- `.dynsym` lists undefined imports first, then definitions, including copies
  of library data. `.gnu.hash` covers the definitions, which are sorted by
  its buckets, with four symbols per bucket and 12 Bloom filter bits per
  symbol. `--hash-style=sysv` writes the SysV
  `.hash` table instead, and `--hash-style=both` writes both.
- Every explicitly supplied shared library becomes `DT_NEEDED`, in input order,
  unless `--as-needed` applies to it and nothing uses it.
  Repeated SONAMEs coalesce; conflicting interfaces for one SONAME are errors.
  A library without a SONAME is named by its input basename. Transitive
  dependencies are left to the runtime loader.
- An absent weak reference stays a weak dynamic lookup when shared libraries
  are present, unless it is hidden: then it is zero. On x86-64, an absent weak non-TLS symbol referenced with
  `R_X86_64_32`, `R_X86_64_32S` or `R_X86_64_PC32` instead binds to zero
  throughout the executable, including GOT references to the same symbol.
  This supports optional callbacks in non-PIC CRT objects. A DSO-provided
  symbol still requires supported import relocations.
- Default imported GNU symbol versions become `.gnu.version` and
  `.gnu.version_r` requirements; non-default/hidden versions are excluded.
  Explicit `name@VERSION` aliases are unsupported.
- Library scripts such as glibc's `libc.so` and `libm.so` are expanded:
  `INPUT`, `GROUP` and `AS_NEEDED` name the inputs, and `OUTPUT_FORMAT` and
  `OUTPUT_ARCH` are ignored. As in GNU ld, absolute names in a script found
  inside the sysroot are looked up inside the sysroot. Every listed DSO,
  including one inside `AS_NEEDED`, becomes a `DT_NEEDED` entry unless `-m` is
  given. Other script
  commands are errors.

Use `$ORIGIN` to locate adjacent libraries, for example when cross-linking on
macOS against Linux libraries copied locally:

```sh
keel link --target x86_64-unknown-linux-gnu start.o program.o \
  target-libs/libhelper.so.1 --rpath '$ORIGIN' -o program
```

libc calls (`puts`, `memcpy` including glibc IFUNC, `exit`) are tested with
custom startup; this does not establish support for arbitrary libc APIs. The C
frontend emits ordinary weak definitions and references; see
[C weak symbols](../frontends/c/extensions.md).

### Shared libraries

`-shared` writes an `ET_DYN` shared library with no interpreter, and
`-soname NAME` (or `-h NAME`) sets `DT_SONAME`. The library is linked at
address 0, so the loader picks its address. Without `-nostdlib`, the link adds
`crti.o`, `crtbeginS.o`, the C library, `crtendS.o` and `crtn.o`, as
`gcc -shared` does. An entry symbol is optional.

- Every visible definition is exported, unless a [version script or
  `--exclude-libs`](#exported-symbols-and-versions) hides it. A
  default-visibility definition stays preemptible unless `-Bsymbolic` or a
  dynamic list binds it: GOT loads of it use a
  `GLOB_DAT` slot, calls go through a stub, and 64-bit pointers to it in
  writable data become `R_X86_64_64` relocations against it. An executable's
  copy relocation or an `LD_PRELOAD` definition therefore replaces it inside
  the library too. Hidden and protected definitions bind directly.
- Undefined symbols become imports that the loader resolves, whether or not a
  linked library provides them.
- Other pointers into the library get `R_X86_64_RELATIVE`. On AArch64, the
  corresponding `R_AARCH64_*` types do the same work.
- The library's own TLS uses symbol 0 in `R_X86_64_DTPMOD64`,
  `R_X86_64_TPOFF64` and `R_X86_64_TLSDESC` relocations. General- and
  local-dynamic accesses are not relaxed.
- A PC-relative or absolute 32-bit reference to a preemptible or imported
  symbol, and a local-exec TLS relocation, are errors; compile such code with
  `-fPIC`.

Not supported: lazy binding and the versioned names that `.symver` puts in
object files.

### Exported symbols and versions

| Option | Meaning |
| --- | --- |
| `--version-script=FILE` | Export the names under `global:`, hide those under `local:`, and give exported ones the version of their node. |
| `--no-undefined-version` | Reject a version script that names an undefined symbol. |
| `--dynamic-list=FILE` | An executable exports the listed definitions. A shared library binds its references to all other definitions within itself. |
| `--export-dynamic-symbol=GLOB` | Treat matching definitions as listed, without affecting others. |
| `--exclude-libs LIB,...` | Hide the definitions of these archives' members. `ALL` means every archive. |
| `-Bsymbolic`, `-Bsymbolic-functions`, `-Bsymbolic-non-weak-functions`, `-Bno-symbolic` | Bind a shared library's references to all of its definitions, its functions, its functions that are not weak, or none (the default). |
| `--wrap=SYM` | Resolve an object's undefined references to `SYM` to `__wrap_SYM`, and those to `__real_SYM` to `SYM`. As in GNU ld, the object that defines `SYM` keeps its own references. |
| `-u SYM`, `--undefined=SYM` | Extract the archive member that defines `SYM`, and keep it during garbage collection. |
| `-z defs`, `--no-undefined` | Reject undefined symbols in a shared library. Executables always do. |
| `-z nodelete`, `-z origin` | Set the loader flags `DF_1_NODELETE`, or `DF_ORIGIN` and `DF_1_ORIGIN`. |

Version scripts and dynamic lists accept `*`, `?` and `[...]` patterns, quoted
exact names, `#` and `/* */` comments, and `extern "C"` blocks. An exact name
wins over a pattern, a later version's pattern over an earlier one's, and `*`
matches what is left. Named versions are written to `.gnu.version_d`.
`extern "C++"` blocks are errors, because the linker has no demangler; list
mangled names instead. A definition a script hides becomes a local symbol and
is no garbage collection root.

## Opt-in constant and string merging

`--merge-constants` (or `elf::Options::merge_constants = true`) pools equal
fixed-width `SHF_MERGE` records and exact `SHF_MERGE | SHF_STRINGS` strings.
It is off by default; `--no-merge-constants` disables it. It requires
x86-64 final output with the default layout. Scripts, AArch64 output and `-r`
are diagnosed when enabled. GOT relaxation is a separate option.

Pooling runs after COMDAT selection, GC and unwind rewriting, before address
planning. Eligible sections are read-only PROGBITS with names starting with
`.rodata`, a positive entry size divisible by their alignment, and complete
records. Strings end at an all-zero character of the declared entry width;
wide characters containing individual zero bytes do not terminate strings.
Only exact strings merge; suffix merging is not implemented. Compatible
contributions agree on entry size, string mode, alignment and retained flags.
First input occurrence determines canonical order. Section aliases, local and
global values, interior offsets, symbol sizes and dynamic exports follow the
canonical records. Empty input contributions retain empty output headers.

A section containing relocations stays unchanged. A sized symbol must fit in
one record. Absolute section-symbol relocations map their complete input
offset, while ordinary symbols keep arithmetic within their own record,
including its one-past address. Nonzero addends on other relocation forms,
including PC-relative and GOT forms, leave the target contribution unchanged.
This avoids treating instruction biases as input section offsets. See
[LLD's `getSymVA`](https://github.com/llvm/llvm-project/blob/main/lld/ELF/Symbols.cpp)
for the section-symbol distinction. Unsupported record shapes, unterminated
strings, invalid reference ranges and incompatible alignments also retain the
original contribution. Boundary registration tables are outside this subset.

Auxiliary work is bounded to 32 MiB of merge-marked input bytes and fewer than
131,072 records. Reaching either limit leaves the pass unchanged. The option
remains experimental pending application performance gates; size savings alone
do not establish a runtime gain.

## Opt-in section garbage collection

`--gc-sections` (or `elf::Options::gc_sections = true`) enables collection. It
is **off by default**, and `--no-gc-sections` turns it off again.

Order of operations: archive extraction, COMDAT selection, symbol resolution,
GC, unwind filtering and merging, common/import/GOT/stub sizing, then layout
and relocation. Extraction sees undefined references even from sections GC
later discards. `SHF_GNU_RETAIN` never extracts an archive member. Duplicate
strong definitions and unsupported inputs are diagnosed before GC. TLS follows
COMDAT selection and section GC.

Granularity is the input section: a live function keeps unrelated functions in
the same section, and mergeable sections are not split. For finer collection,
compile with `-ffunction-sections -fdata-sections`. `keel cc` and
`keel compile` accept both, as does `EmissionOptions` in `keel-codegen`. Each
function then goes in `.text.<name>`, `.text.hot.<name>` or
`.text.unlikely.<name>`, and each data object in `.data.<name>`,
`.rodata.<name>`, `.data.rel.ro.<name>` or `.bss.<name>`. Thread-local data
keeps sharing `.tdata` and `.tbss`, and string literals keep sharing the
mergeable `.rodata.strN.N`. Functions and objects with a `section` or
`retain` attribute keep their names. Selected COMDAT
groups are atomic liveness units. Commons are reached individually; only live
commons enter `.bss.common`.

Roots:

- The entry symbol (`_start` or `-e`/`--entry`).
- Sections with `SHF_GNU_RETAIN`. Compiler `used` alone only forces object
  emission and is **not** a linker root.
- Every preinit/init/fini array, `.init`, `.fini` and admitted empty
  `.tm_clone_table`, together with their relocation targets. The selected
  `.note.ABI-tag` stays.
- Every dynamic export (see [Static archives and shared libraries](#static-archives-and-shared-libraries)).
  Hidden definitions are reached only through references.

A section with `SHF_LINK_ORDER`, as Clang writes for AddressSanitizer globals, is
live when the section that its `sh_link` names is. Such sections are placed in
the order of the sections they link to.

A **live** undefined `__start_NAME`/`__stop_NAME` reference retains every
contribution named `NAME` (C-identifier names only, matching GNU ld's default;
there is no `-z start-stop-gc` mode). Dead references create no root and
allocate no imports, GOT entries, stubs or dynamic relocations. Live strong
undefined references still fail. Selected DSOs remain `DT_NEEDED`; GC is not
`--as-needed`.

Unwind data follows code: each FDE belongs to the code contribution addressed
by its initial-location relocation. Live code keeps its FDE, CIE and
personality/LSDA targets; dead FDEs and unused CIEs are removed before merging,
with CIE back-references and relocation offsets adjusted. Unwind metadata never
roots code. A shared LSDA section is indivisible. For safety the rewrite is
stricter than GNU ld: every FDE needs an executable owner and an
initial-location relocation within the owner's original section; a live FDE
whose PC symbol rebinds to another contribution and unrelocated nonzero
relative pointers in rewritten records are diagnosed.

For `R_X86_64_64`, `R_X86_64_32` and `R_X86_64_32S` references into
`.eh_frame`, GC remaps both the symbol and its target byte. Both must
survive compaction. An offset-zero reference into an originally empty
contribution, as in `crtbeginT.o`, marks the start of a registration range.
The marker points at the next record or the terminating zero length.
Other relocation forms, references between unwind records and dynamic
exports into rewritten `.eh_frame` remain unsupported.

GC also collects AMD64 SFrame v3 metadata. Complete records survive
only with their code, FRE blocks are preserved exactly, and an all-dead table
becomes a valid 28-byte empty header with its `PT_GNU_SFRAME`. SFrame never
roots code. GNU property reduction still covers every selected object, even
objects whose code is collected.

```sh
keel link --target x86_64-unknown-linux-gnu --gc-sections start.o -o program
cargo test -p keel-link --test elf -- elf_gc:: elf_sframe::
```

## COMDAT selection before native garbage collection

An ELF `SHT_GROUP` with flag `GRP_COMDAT` selects the first included group for
each signature name, regardless of the signature symbol's binding. Selection is
independent of symbol resolution: a strong symbol can override a weak
definition in a selected group without discarding the group's other members.
Distinct signatures do not make duplicate strong symbols legal. Unnamed
`STT_SECTION` signatures use the section name, as in GNU ld and LLD. Signature
symbols defined in the group (as GAS/Clang emit) are metadata, not definitions,
and create no archive demand.

Selection is atomic across code, data, BSS, lifecycle arrays and their RELA
sections. Group structure is validated, including in losing groups; unknown
flags, special metadata members and orphan membership are
errors. A group without the flag is kept from every object, and its members
only live and die together. References from kept sections to discarded global/weak definitions use
normal resolution; references to discarded locals or section symbols are
errors. Unreferenced losing definitions do not become duplicates or imports.

Archive extraction uses the same plan: only extracted members reserve
signatures, losing definitions cannot satisfy demand, and relocations only in
losing groups cannot extract members.

In a shared `.eh_frame`, FDEs whose initial-location relocation targets
discarded code are removed with their relocations, along with CIEs only they
used; kept CFI bytes are unchanged. References into a rewritten contribution,
symbols spanning discarded records, and unrelocated relative pointers needing
rebase are errors. Grouped notes and grouped SFrame are unsupported.

Native IR `weak_odr` definitions produce real COMDAT groups with weak signature
symbols on x86-64 ELF. C `weak` remains ordinary weak binding; there is no GNU C
COMDAT attribute or C++ frontend. Mach-O has no ELF groups; its `weak_odr` uses
weak symbol atoms.

Without `--gc-sections`, selected sections stay even when a selected weak symbol
is overridden; with it, groups follow the GC rules above.

```sh
cargo test -p keel-link --test elf elf_comdat::
cargo test -p keel-codegen --test weak_odr
```

Real compiler fixtures live in `crates/keel-link/tests/fixtures/comdat`.
References: [System V section groups](https://www.sco.com/developers/gabi/latest/ch4.sheader.html#section_groups),
[signature binding clarification](https://groups.google.com/g/generic-abi/c/2X6mR-s2zoc),
[LLD ELF input selection](https://github.com/llvm/llvm-project/blob/main/lld/ELF/InputFiles.cpp).

## Registration-table boundaries

Allocated PROGBITS/NOBITS sections with C-identifier names (for example
`registry`, but not `.registry`) are placed contiguously by name, in input
order, at the first contribution's position within their permission class.
Same-name contributions must agree on type and WRITE/ALLOC/EXEC flags. Each
contribution keeps its own symbols, relocations and alignment, and one section
header spans them, including the padding between them.

Undefined `__start_registry`/`__stop_registry` resolve to the first byte and one
past the last contribution. They are hidden global NOTYPE symbols, never
dynamic imports or exports, matching GNU ld's
[`-z start-stop-visibility=hidden`](https://sourceware.org/binutils/docs/ld/Options.html).
An existing strong, weak or common definition wins for each name. An empty
section has equal bounds. An absent section supplies no symbols, so its names
resolve normally (including imports from shared libraries); without a provider,
strong references fail and weak references are zero. Bounds never select
archive members. With `--gc-sections`, live boundary references root matching
sections. Rules follow [GNU ld](https://sourceware.org/binutils/docs/ld/Orphan-Sections.html)
and [LLD](https://github.com/llvm/llvm-project/blob/main/lld/ELF/Writer.cpp);
`cargo test -p keel-link --test link section_bounds::` compares Clang objects linked
by Keel and LLD (or GNU ld via `KEEL_TEST_ELF_LD`).

## C custom sections and retention

Supported allocated custom code/data/read-only/NOBITS sections, including
`SHF_GNU_RETAIN`, are accepted; the flag and GNU OSABI are preserved in the
output. With `--gc-sections`, retained contributions are roots; otherwise all
selected supported sections survive. Retention does not extract archive
members. See [C sections and retain](../frontends/c/extensions.md).

## Executable initialization and termination

The [C frontend lifecycle subset](../frontends/c/extensions.md) emits default-priority typed
init/fini arrays.

Dynamically linked output advertises `.preinit_array`, `.init_array` and
`.fini_array` through their address/size dynamic tags. Arrays are contiguous,
with `.init_array.N`/`.fini_array.N` ordered by numeric priority and
input order for ties. An unsuffixed contribution has priority 65536. Arrays need the
matching ELF section type, WRITE/ALLOC flags, 8-byte entries and 8-byte
alignment when nonempty. They may also carry `SHF_GNU_RETAIN`; the flag is
preserved in the output. Input entry sizes of zero or eight are accepted.

Split `.init` and `.fini` contributions stay in input order with NOP padding.
`DT_INIT`/`DT_FINI` reference the defined `_init`/`_fini` symbols (hidden is
fine) rather than assuming the section start is the entry. Empty arrays and
unmarked code create no tags.

The dynamic loader and libc startup perform the dispatch. A syscall-only
`_start` must invoke the arrays itself. Legacy `.ctors`/`.dtors` conversion
is unsupported.

### Linker-defined bounds

With the default layout, a reference to one of these names that no input
defines gets the address the linker knows:

| Names | Address |
| --- | --- |
| `__ehdr_start`, `__executable_start` | The ELF header. |
| `etext`, `_etext`, `__etext` | The end of the code. |
| `edata`, `_edata` | The end of the initialized data. |
| `__bss_start` | The start of the zero-filled data. |
| `end`, `_end` | The end of the image. |
| `__preinit_array_start`, `__preinit_array_end`, and the same for `__init_array` and `__fini_array` | The bounds of the array; equal when it is empty. |

### Indirect functions and unique objects

Each referenced `STT_GNU_IFUNC` definition gets one callable stub and one
writable `.got.plt` slot. Calls, GOT loads and function pointers use the stub.
The symbol table names the resolver. The linker rejects a resolver outside
executable code and an IFUNC entry point.

In static output the stubs are in `.plt` and `IRELATIVE` records in `.rela.plt`
name each resolver and slot. Startup must walk
`[__rela_iplt_start, __rela_iplt_end)`, call each resolver and store its result
before calling the function, and keel requires references to both bounds.
In dynamic output the stubs are in `.iplt`, the records come last in
`.rela.dyn`, and those two bounds are equal. The dynamic symbol of an IFUNC
with a stub is a plain function at the stub, so its address is the same in
every module. A preemptible IFUNC of a shared library has no stub; the loader
resolves it by name.

`STB_GNU_UNIQUE` object definitions use strong symbol resolution after COMDAT
selection. Visible definitions keep their GNU binding, also in `.dynsym`.
Linker scripts support neither extension.

### Static PIE

`-pie` with `-static` or `--no-dynamic-linker` writes a position-independent
executable without `PT_INTERP`. Its startup code, such as glibc's `rcrt1.o`,
applies `.rela.dyn`. On x86-64 the linker turns GOT loads, calls and jumps to
definitions in the image into direct ones even with `--no-relax-got`, because
`_start` runs before the GOT is relocated.

### Static startup

`--static` requires explicit startup objects and archives. The Linux CLI
test links `crt1.o crti.o crtbeginT.o main.o`, a group containing
`libgcc.a libgcc_eh.a libc.a`, then `crtend.o crtn.o`. It exercises glibc
startup, `memcpy`, an application IFUNC, constructors and `atexit` with
and without `--gc-sections`.

## Linker-owned anchors and CRT clone-table bounds

Undefined `_GLOBAL_OFFSET_TABLE_` resolves to Keel's `.got` anchor, and in
dynamic output `_DYNAMIC` resolves to `.dynamic`. These names never extract
archive members or become imports, appear as hidden local `.symtab` symbols, and
cannot be defined by inputs. A strong `_DYNAMIC` reference requires dynamic
output; a weak one in static output is zero. Shared libraries requiring either
anchor from the executable are rejected. This does not enable `R_X86_64_GOTPC32`,
the reserved GOT-entry protocol, lazy PLT binding or general GOT ABI
compatibility.

Empty writable PROGBITS `.tm_clone_table` contributions with alignment eight are
grouped so CRT list/end bounds stay equal. Nonempty clone tables are errors.

## Bounded GNU note metadata

Objects may contain `.note.gnu.property` and one Linux
`.note.ABI-tag` (`SHT_NOTE`, `SHF_ALLOC` only, zero entry size/link/info,
alignment eight and four respectively). A property note may also lack
`SHF_ALLOC`, as in rustc's `symbols.o`; the output note is always allocated. Allocated `.note.Linux` uses 4-byte
alignment and bounded Linux-owner records; descriptor bytes and unknown record
types are preserved. Unknown allocated notes, malformed
bounds, note relocations and additional ABI tags are errors. ABI-tag bytes are
preserved.

The linker merges properties across all selected relocatable objects,
including extracted archive members. DSOs do not participate. On both
architectures, `FEATURE_1_AND` keeps only bits present in every object.
An absent property counts as zero.

On AArch64 each object may have one `GNU_PROPERTY_AARCH64_FEATURE_1_AND`
record with the BTI, PAC and GCS bits. Other properties and unknown bits
are errors. Keel's generated PLT stubs and TLSDESC resolvers count as
unmarked code, so a link that emits either omits the feature note.

On x86-64, `ISA_1_NEEDED` unions, and `ISA_1_USED`/`FEATURE_2_USED` union only when
present in every object. Only FEATURE_1 bits 0–1, ISA_1 bits 0–3 and
FEATURE_2_USED bits 0–11 are accepted; FEATURE_2_NEEDED and unknown bits are
rejected. When IBT survives the merge, as it does for objects from GCC with
`-fcf-protection`, the output keeps it and each 16-byte x86-64 PLT stub
starts with `ENDBR64`. SHSTK is accepted. Mandatory ISA requirements (such as the installed
CRT's `ISA_1_NEEDED=0xf`) are kept.

Nonempty results become one sorted `.note.gnu.property` with `PT_GNU_PROPERTY`
and an 8-byte-aligned `PT_NOTE`; an ABI tag gets its own 4-byte-aligned
`PT_NOTE`. References into consumed property sections are rejected, since their
offsets cannot be preserved. Fixtures and GNU reference provenance are in
`crates/keel-link/tests/fixtures/gnu-notes/README.md`.

`--build-id` adds a `.note.gnu.build-id` note (`NT_GNU_BUILD_ID`) with its
own 4-byte-aligned `PT_NOTE`. The SHA-1 style hashes the finished file while
the descriptor is still zero, as GNU ld does, so equal inputs and options give
equal IDs. Linker-script links reject `--build-id`.

## Runtime unwind scope

Accepted unwind records use DWARF32 lengths, CIE versions 1/3/4 (64-bit
addresses, no segments), empty or `z` augmentations with `P`, `L`, `R`, `S`,
and fixed-width absolute/PC-relative pointer encodings. Indirect
personality/LSDA pointers are kept; FDE code pointers must be direct. Frame
sections need `SHF_ALLOC` only, zero entry size and alignment of at least four.
Record bounds, CIE references, augmentation sizes, encodings, relocation fields
and FDE code ranges (inside executable sections, distinct starts) are checked.
FDEs of functions without code stay in `.eh_frame` but not in the search index.
Absolute 32/32S/64 and PC32/PC64 pointer relocations are applied; relocations
into CFI instructions or structural fields are unsupported. Input
`.eh_frame_hdr`, DWARF64, variable-width encodings and text/data/function-relative
or aligned pointers are unsupported. CFI instructions are copied verbatim.

### Bounded SFrame v3 metadata

The linker merges selected `.sframe` inputs into one read-only section
with one `PT_GNU_SFRAME`. Inputs require `SHT_GNU_SFRAME`, `SHF_ALLOC` only,
zero entry size/link/info and power-of-two alignment from 8 bytes to 1 MiB.
The output uses the largest input alignment. A complete 28-byte header with
zero functions is valid. A zero-byte section is invalid. When merging multiple
inputs the linker rejects symbols defined in the metadata because their
offsets and relocation addends could point to different records.

The accepted format follows binutils 2.47
[`sframe.h`](https://github.com/RTEMS/sourceware-mirror-binutils-gdb/blob/binutils-2_47/include/sframe.h)
and [`libsframe/sframe.c`](https://github.com/RTEMS/sourceware-mirror-binutils-gdb/blob/binutils-2_47/libsframe/sframe.c),
matching installed CRT objects: little-endian v3, AMD64 (arch 3), fixed FP=0,
RA=-8, no auxiliary header, PCREL flag and optional SORTED flag. The packed
28-byte header is followed by 16-byte indices (start fields at `0x1c + 16*i`,
deliberately unaligned), then independent FRE blocks that must partition the FRE
bytes exactly. DEFAULT and FLEX frames use incrementing PCs. Row PCs and
data words are 1, 2 or 4 bytes wide. A row with no data words marks the return
address (RA) as undefined. PCMASK, PAUTH, signal frames, reserved bits and
unknown frame types are errors.

DEFAULT rows carry one or two signed offsets. FLEX rows encode a control word
and a signed offset for the canonical frame address (CFA), then optional
pairs for the RA and frame pointer (FP). A single zero word replaces the RA
pair when only FP follows CFA. The CFA base must be an AMD64 general-purpose
register (DWARF 0–15). RA and FP may use a register or a memory location
relative to the CFA. The linker checks these rules and preserves their bytes
when merging or collecting records.

Every index start field needs exactly one `R_X86_64_PC64` relocation (other
than ignored `R_NONE`), targeting retained executable code with a complete
function range. After relocation each PC is decoded and checked against its
target; function ranges must be increasing and nonoverlapping. Input SORTED is
never trusted and is set only after that check. A single input without GC
keeps the original bytes except for relocated PCs and SORTED, and unordered
indices are rejected. With GC or multiple inputs the linker sorts retained
indices by final layout order, preserves each FRE block and recalculates
the offsets.

Each input and the combined table before GC must satisfy
`1024 * functions + 32 * rows + 4 * serialized_bytes <= 64 MiB` in addition to
format and image limits; this is a working-set estimate, not a process RSS
bound. Block row declarations are checked against the header total before any
rows are allocated.

SFrame support is bounded metadata lookup, not arbitrary CFI unwinding, PIE
or general CRT compatibility.

## Hosted C programs

A link is hosted when an input object defines `main`, no input defines
`_start`, and the link names no `crt1.o`, `Scrt1.o`, entry override, script,
`--static`, `-r` or `-nostdlib`. Hosted links are position-independent unless
`-no-pie` is given, like GCC configured with `--enable-default-pie`. The
sysroot, or `/` on a Linux host, supplies the inputs a GCC-compatible driver
adds:

- `Scrt1.o` (`crt1.o` with `-no-pie`), `crti.o` and `crtn.o` from the library
  search directories;
- `crtbeginS.o`, `crtendS.o` (`crtbegin.o`, `crtend.o` with `-no-pie`) and
  `libgcc.a` from the newest
  `usr/lib/gcc/<arch>-*linux*/<version>` directory that has them, when one
  exists;
- `-lc` unless `libc.so.6` is already an input, followed by the companions
  listed under [Static archives and shared libraries](#static-archives-and-shared-libraries).

The order is `Scrt1.o crti.o crtbeginS.o`, the user inputs, the C library,
`libgcc.a`, then `crtendS.o crtn.o`. `-nostartfiles` drops the objects and keeps
the C library. A cross link without `--sysroot` is an error.

Installed objects can also be listed explicitly, which disables the
automatic runtime. The tested programs (Clang `-O0` and `-O2`) cover
argc/argv and stdio, a signed 128-bit division runtime helper, `_DYNAMIC`,
out-of-line C++ construction/destruction, empty clone-table bounds with
optional ITM callbacks from a shared library, and C++ template COMDAT
selection. Outputs combine GNU property and ABI notes, SFrame, unwind data and
real CRT lifecycle code. Arbitrary C++ exceptions and drop-in
Clang-driver compatibility are out of scope. Explicit static GNU layout
scripts are covered separately above.

## Validation

The Rust tests cover deterministic images, symbol resolution, absolute
pointers, GOT entries, BSS alignment, alternate entry points, relocation
overflow, malformed inputs, GC, COMDAT, notes, SFrame and diagnostics. A CLI
test links with an empty `PATH`, checks end-of-options handling and that a
failed link preserves the destination, and on Linux executes the result.

Format references: [System V ELF ABI](https://gabi.xinuos.com/elf/) and
[x86-64 psABI](https://gitlab.com/x86-psABIs/x86-64-ABI).

## AArch64 Linux

The native linker produces fixed-address or position-independent ELF
executables with 64 KiB load alignment and a non-executable GNU stack. It uses `_start` by default and
accepts `-e` to select another entry symbol. The linker supports ABS64/32,
PREL64/32, branch and literal-load relocations, ADR, ADRP, ADD low-12,
load/store low-12 and GOT page/load references. It diagnoses overflow,
misalignment and unsupported relocations. Branch veneers are unavailable.

`--fix-cortex-a53-843419`, which many GCC builds and rustc always pass, works
around a processor erratum: an `adrp` in the last two words of a 4 KiB page can
spoil a nearby load or store. The linker moves each such load or store to
`.text_843419`, at the end of the code, and branches there and back.

Dynamic links use eager GOT/PLT binding and default to
`/lib/ld-linux-aarch64.so.1`. Dynamic initialization arrays and TLS use the
shared ELF metadata. [Hosted C programs](#hosted-c-programs) get the
installed AArch64 C runtime the same way as on x86-64. [Debug
information](#debug-information) is kept as on x86-64. The linker accepts
[GNU feature notes and Linux ABI tags](#bounded-gnu-note-metadata) from
AArch64 startup objects.

## Thread-local storage

Native TLS uses a contiguous, aligned initialized/zero-filled template and a
`PT_TLS` header. TLS symbols hold offsets within that template. The linker
supports local-exec, initial-exec, general-dynamic, local-dynamic and TLSDESC
accesses on x86-64 and AArch64. Different access models for one symbol receive
separate GOT records. Imported TLS uses loader relocations for TP offsets,
module IDs, module offsets and descriptors. GD and LD calls use the ordinary
`__tls_get_addr` definition or import; the linker does not provide that runtime.
Executable TLS definitions use module ID 1 and link-time offsets. Their
TLSDESC records call a generated resolver that returns the static TP offset.
Descriptor code for local-dynamic access refers to `_TLS_MODULE_BASE_`, which
the linker defines as the start of the template. Common TLS symbols are errors.
On x86-64, canonical padded GD LEA/call sequences relax to local-exec for
executable definitions and initial-exec for imports. The rewrite preserves
instruction sizes and removes the resolver call. Canonical x86-64 LD LEA/call
sequences relax to a thread-pointer load, with DTPOFF32/64 users converted to
TPOFF32/64. This conversion requires every LD sequence in the object to match.
The call may be direct or, as `-fno-plt` emits it, go through the GOT.
Other sequences and AArch64 accesses retain their resolver requirements.

x86-64 accepts TPOFF32/64, DTPOFF32/64, GOTTPOFF, TLSGD, TLSLD,
GOTPC32_TLSDESC and TLSDESC_CALL. AArch64 accepts TLS GD/LD/IE GOT-address
relocations, LD DTPREL fields, LE TPREL fields and TLSDESC fields and markers.
Instruction encodings, overflow and load/store alignment are checked.

The runtime must allocate per-thread storage and initialize the thread pointer.
Static syscall-only entry points must do this themselves. Native linking does
not add libc or CRT startup automatically. When the CLI receives a concrete
`libc.so.6` input for an executable dynamic link, it also supplies
`libgcc_s.so.1` and the dynamic loader, unless already supplied. It searches
`-L` and target sysroot directories for the exact runtime filenames, avoiding
GCC's `libgcc_s.so` linker script. The loader is opened under the sysroot at
the interpreter path, falling back to the library search directories. These
inputs add needed-library entries even if relaxation removes all TLS calls.
The CLI also appends `libc_nonshared.a` for a concrete `libc.so.6` input and
`libmvec.so.1` for a concrete `libm.so.6` input when those companions are
available in the library search directories. The archive supplies `atexit`,
`at_quick_exit` and `pthread_atfork` on glibc systems that keep these helpers
outside the DSO. Its members are selected only when referenced. The vector
library supplies compiler-generated vector math calls. An automatically added
vector library becomes `DT_NEEDED` even when no vector call is used. Explicit
companion inputs are not added again. Missing companions leave normal symbol
resolution to diagnose any required helpers.
The library API continues to use only the inputs provided by its caller.

The bounded static x86-64 script path supports TLS output sections and all
these x86-64 access models for executable definitions. Without `PHDRS`, it emits
`PT_TLS` automatically. Explicit `PHDRS` requires one `PT_TLS FLAGS(4)` header
and explicit TLS output assignments to it. Initialized and zero-filled TLS
require separate outputs. The template base must satisfy its maximum alignment;
non-TLS outputs cannot overlap its virtual range. The existing script limits
(static x86-64, no section GC) still apply.
