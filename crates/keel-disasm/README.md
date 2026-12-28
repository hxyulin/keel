# Native disassembly

`cargo run -p keel -- disasm input.o` prints executable sections from
little-endian Thumb ELF32 files and AArch64 or x86-64 Mach-O and ELF files.
Each line includes the address, original bytes and assembly. Defined text
symbols appear as labels. Use `-o output.txt` to save the listing. The CLI
uses the Rust decoder directly.

## AArch64

The AArch64 `decode_word([u8; 4], address)` API returns
an `Instruction` with the original bytes and `Recognition::{Unknown, Unique,
Ambiguous}`. Unique matches expose the Arm inventory name and named bit fields.
`Instruction::assembly()` formats supported instructions and otherwise returns a
lossless `.inst 0x12345678` directive. Callers handle alignment and partial words;
the CLI prints trailing bytes as `.byte`.

The generated table contains all 1,674 records in `keel-asm/isa/a64.json`.
Regenerate it with `python3 crates/keel-asm/tools/generate.py`; use `--check` to
check freshness. Arm-derived data retains its BSD license in `LICENSE-ARM`.
All stored Boolean field predicates are evaluated. Feature predicates assume
all inventory features are available. Matches do not establish CPU support or
full architectural validity: the inventory omits constraints from architectural
decode pseudocode. The overlap test enumerates every relevant predicate-bit
assignment in each of the 81 intersecting mask pairs. Table order never selects
a winner; any unresolved matches remain `Ambiguous` and print as `.inst`.

Formatting covers scalar integer add/subtract, logic, move-wide, carry, divide,
variable shifts, selected unary operations, multiply, conditional select,
bitfield/extract, direct/conditional/register branches, ADR/ADRP, ordinary scalar
and FP/SIMD-register loads/stores and pairs, scalar FP arithmetic, NOP, BRK and
SVC. Familiar aliases include MOV, CMP, CMN, TST and MUL. Other instructions,
including vector arithmetic, SVE, SME, atomics and most system instructions,
print as `.inst` even when recognized. This is a bounded formatter, not a
complete ISA disassembler.

## Object handling

Addresses in relocatable objects are section-relative. Relocations are not
applied or symbolized. An unresolved call prints the target encoded in the
object. Mach-O universal binaries, archives and big-endian input are unsupported.

The AArch64 reader decodes text in four-byte units, including embedded data.
The Arm ELF32 reader uses local mapping symbols to identify Thumb code (`$t`),
A32 code (`$a`) and data (`$d`). It only decodes Thumb regions. A32 code,
literal pools, unmarked regions and trailing partial instructions print as
`.byte`. Keep the mapping symbols when linking or stripping firmware.

## ARMv7E-M Thumb

`thumb::decode(bytes: &[u8], address: u64) -> Option<thumb::Instruction>`
reads one little-endian instruction at a known Thumb boundary. Pass the address
of its first halfword with the Thumb state bit cleared. The caller separates
code from data and limits the slice to the current Thumb region.

`len()` returns two or four bytes according to the first halfword. `bytes()`
returns exactly those bytes in memory order. Only incomplete input returns
`None`. For unsupported encodings, `assembly()` emits a lossless `.inst.n` or
`.inst.w` directive with the first halfword first. For example, bytes
`00 e8 70 47` print as `.inst.w 0xe8004770`. Branch and ADR targets use
32-bit wrapping address arithmetic.

`Instruction::assembly()` formats the instruction in isolation. To include
conditions inside IT blocks, create a `thumb::ItState::default()` at each
new code region and call `state.assembly(&instruction)` in address order.

`Instruction::operation()` extracts a typed `thumb::Operation` without
allocating. Register numbers follow the architectural numbering. Immediate
memory offsets count bytes. The supported forms include the following.

- Integer arithmetic, shifted registers, modified immediates, comparisons,
  bit fields, packing, extensions, SDIV and UDIV. DSP coverage includes scalar
  saturation, 8- and 16-bit parallel arithmetic, byte selection and differences,
  and signed halfword, dual, long and high-word multiply forms.
- Narrow and wide branches, calls, register branches including MOV to PC,
  CBZ/CBNZ, TBB/TBH, breakpoints, UDF, full-system barriers, and WFE and SEV.
  MRS and MSR cover xPSR aliases, MSP, PSP, PRIMASK, BASEPRI, FAULTMASK and CONTROL.
- Single, paired, multiple, stack, unprivileged and exclusive transfers,
  and PLD and PLI hints. The typed operands preserve pre-indexing,
  post-indexing, writeback and PC loads.
- Scalar FPv5-D16 register transfers, arithmetic, comparisons, selection,
  fused accumulation, numeric min/max, directed rounding and conversions,
  and loads/stores. Registers S0–S31 overlap D0–D15.
- IT with up to four slots. `Operation::It` carries an `ItState` iterator
  over the conditions. Consume one slot per instruction including skips.
  The [interpreter](../keel-thumb-interp/README.md) applies flag suppression
  and checks control-flow restrictions.

Other encodings return `None` from `operation()`. YIELD, WFI, SVC and
non-default barrier options have formatting only. The decoder assumes the
relevant extensions are present. Architectural constraints and runtime
privilege can also affect whether a decoded instruction is valid.

## x86-64

`x86::decode(bytes, address)` uses the shared generated legacy/VEX forms in
`keel-asm-ir`. The assembler uses the same forms. Returned instructions include
original bytes, source form metadata and structured registers, immediates,
branch targets and memory operands. Decode reads at most 15 bytes. Unknown,
invalid and truncated input returns `None` without claiming a length.

The CLI stops decoding that section at the first unknown instruction and prints
its remaining bytes as `.byte` data. It does not assume that byte-by-byte
recovery finds instruction boundaries. The decoder reads the legacy, VEX, REX2
and EVEX (AVX-512F, VL, DQ, BW and CD) forms of the shared catalogue; MVEX, XOP,
3DNow and APX EVEX forms are outside the import. Recognition is an inventory match, not full architectural
validity, CPU feature detection or a runtime privilege check. Original bytes
preserve exact encodings even when assembly text chooses an alias or omits an
ignored prefix.

See [shared x86 tables](../../tools/x86-isa/README.md) for provenance,
regeneration, feature policy and the boundary with compiler semantics.
