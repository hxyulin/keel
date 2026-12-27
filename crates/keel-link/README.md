# keel-link

Keel links arm64 Mach-O through `link`, x86-64 and AArch64 Linux ELF through
`elf::link`, and bare-metal Thumb ELF32 through `thumb::link`.
`link_objects` also consumes owned AArch64 Darwin linker/cache units from
keel-asm, moving their payloads without Mach-O encoding or parsing.
The driver reads inputs and installs the output. The linkers work on bytes.
The contracts are in the [Mach-O](../../docs/linking/macho.md),
[ELF](../../docs/linking/elf.md), [GNU script](../../docs/linking/gnu-scripts.md)
and [archive](../../docs/linking/archives.md) references.

## Thumb ELF32

`thumb::link(objects, entry, base)` links little-endian Arm EABI5 objects.
Each input can contribute one `.text`, `.data` and `.bss` section. Code starts
at `base`, which must satisfy the input code alignments. Every nonempty
`.text` starts with a `$t` mapping symbol. Alignment padding uses Thumb NOPs.
The entry names a global Thumb function. The linker retains mapping symbols,
local and global definitions, and the Thumb state bit in function pointers.
An explicitly typed import requires a definition of the same type. Untyped
imports can refer to either code or data.

The first load segment contains read-only executable code. A second, writable
segment is present when RAM is needed. Initialized data starts at
`thumb::RAM_BASE` (0x20000000). BSS follows at its required alignment.
The loader copies `p_filesz` bytes and zeros the remaining memory through
`p_memsz`. The segment never includes a stack. Alignments up to 64 KiB are
supported. The code and writable segments must be disjoint.

The supported [Arm ELF relocations](https://github.com/ARM-software/abi-aa/blob/main/aaelf32/aaelf32.rst)
use REL addends. Direct `BL` calls use `R_ARM_THM_CALL` with an implicit
addend of -4 and a signed 25-bit displacement. `R_ARM_THM_MOVW_ABS_NC` and
`R_ARM_THM_MOVT_ABS` patch the address halves in matching instructions.
`R_ARM_ABS32` resolves a word in `.data`.

The linker rejects unknown ELF section types, including experimental CREL,
to avoid skipping call relocations. Other relocations, weak symbols, literal
pools, A32 code, archives, unwind sections and linker scripts are unsupported.
The caller supplies compatible instruction sets and calling conventions. The
linker does not merge Arm attributes or generate a reset vector.

## Linux ELF phases

`elf::link_prepared` runs these phases in order, each a named function:

1. Parse the input units and resolve global and common symbols (`input.rs`,
   `groups.rs` for COMDAT groups).
2. Collect live sections and merge metadata such as notes and SFrame inputs
   (`gc.rs`, `notes.rs`, `sframe.rs`).
3. Optionally pool eligible merge records and exact strings (`elf/merge.rs`),
   then allocate commons, compute section boundary symbols (`bounds.rs`) and plan
   imports from shared libraries.
4. Fix the symbol selection (`selected.rs`) and plan the GOT and, for dynamic
   output, the dynamic tables (`dynamic.rs`, `lifecycle.rs`).
5. Prepare `.eh_frame_hdr` (`unwind.rs`) and the note sections, then lay out
   sections and segments.
6. Write the image, apply relocations (`reloc.rs`, `aarch64.rs`), and finish
   SFrame, dynamic, unwind and section tables.

GNU scripts take the `script.rs` and `script/layout.rs` path, and partial
links (`-r`) take `relocatable.rs`.

## Module map

| Module | Owns |
| --- | --- |
| `lib.rs` | Mach-O import queries, symbol resolution, layout and link entry points |
| `prepared.rs` | `PreparedObject` and `MachOInput` for repeated signed Mach-O links |
| `read.rs` | Mach-O object/archive reading and semantic unit adaptation |
| `extract.rs` | Fixed-point Mach-O archive member extraction |
| `gc.rs` | Mach-O dead-section collection |
| `symbols.rs` | Stable global IDs and ordered selected definitions |
| `parallel.rs` | Worker threads for independent work, with results in input order |
| `tbd.rs`, `tbd/yaml.rs` | Bounded TAPI v4 dylib interfaces and their YAML subset |
| `unwind.rs` | `__unwind_info` from compact unwind entries |
| `write.rs` | Mach-O image writing and relocation |
| `sign.rs` | Ad-hoc code signatures |
| `archive.rs` | Deterministic static archives for both formats |
| `elf.rs`, `elf/` | ELF linker, with the phases above |
| `elf_selection.rs` | Ordered archive selection for ELF |
| `thumb.rs` | Thumb ELF32 layout, call relocation and image writing |
