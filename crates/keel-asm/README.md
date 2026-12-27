# keel-asm

Keel assembles AArch64, Thumb and x86-64 source without external tools.
The AArch64 and x86-64 assemblers also accept a structured `keel_asm_ir::Program`.
`ObjectAssembler::finish_object` returns an owned linker/cache unit on AArch64 Darwin.
`ObjectAssembler::for_target` picks the assembler for a `Target`; `x86::Request` sets the x86 syntax,
features and binary inputs. The contracts are in the
[AArch64](../../docs/targets/aarch64/assembler.md) and
[x86-64](../../docs/targets/x86_64/assembler.md) assembler references.

## Thumb ELF32

`keel_asm::thumb::assemble(source)` reads a subset of unified Thumb syntax and
emits a little-endian Arm EABI5 relocatable object.

```asm
.syntax unified
.thumb
.text
.global increment
.thumb_func
increment:
    movw r1, #:lower16:counter
    movt r1, #:upper16:counter
    ldr r0, [r1]
    adds r0, #1
    str r0, [r1]
    bx lr

.bss
.balign 4
.type counter,%object
counter: .zero 4
```

Use `.global` or `.globl` for exported names. Global code labels and labels
marked with `.thumb_func` or `.type name,%function` carry the Thumb state bit.
Data labels denote objects and retain their byte offsets. Undefined symbols
keep their declared `.type` with a zero value. Source accepts
named labels, `@` or `//` comments and semicolons between statements.

- `.eabi_attribute 28, 1` sets `Tag_ABI_VFP_args` to request the VFP calling convention.
- In `.data`, use `.byte` or `.word` for integers. A four-byte-aligned
  `.word name` emits `R_ARM_ABS32`. Add a signed 32-bit byte offset with
  `.word name+4` or `.word name-8`. Use `.zero` or `.space` in `.data` and
  `.bss`. Expanded `.data` is limited to 16 MiB. BSS occupies no file payload.
- `.balign` and `.p2align` accept power-of-two alignments through 64 KiB.
  Alignment also applies to empty sections containing only marker labels.
  Padding uses NOPs in `.text` and zeros in writable sections.
- `movw` and `movt` accept a 16-bit immediate or the address forms shown above.
  The latter emit `R_ARM_THM_MOVW_ABS_NC` and `R_ARM_THM_MOVT_ABS` with zero
  addends. The symbols can resolve in another object.
- `movs`, `cmp`, `adds` and `subs` accept a low register (r0–r7) and an
  unsigned eight-bit immediate. Three-register `adds` and `subs` also use low
  registers. Two-register `add` and `mov` preserve flags and accept r0–r12 and lr.
- Low-register forms include `cmp`, `ands`, `orrs`, `eors`, `muls Rd, Rm, Rd`,
  register-count `lsls`, `lsrs`, `asrs`, and `sxtb`, `sxth`, `uxtb`, `uxth`.
- `sdiv Rd, Rn, Rm` and `udiv Rd, Rn, Rm` accept r0–r12 and lr.
- Use low registers for word, halfword and byte `ldr` and `str` operations with
  a register or scaled immediate offset. Word transfers also allow SP-relative
  immediates. PC-relative `ldr` requires at least four-byte section alignment
  to preserve the word-aligned PC base at link time. Keel sets this alignment
  automatically. Stack operations include
  `add Rd, sp, #imm`, `add sp, #imm`, `sub sp, #imm`, `push` and `pop`.
- Narrow `b` and conditional branches require a local target within range.
  Unresolved `bl` calls emit `R_ARM_THM_CALL`. Other forms include `bx lr`,
  `nop` and `bkpt #imm8`. Explicit IT blocks require matching condition
  suffixes, as in `ite eq; moveq r0, #1; movne r0, #0`. Branches must end the
  block. Labels and directives inside IT blocks are unsupported.
- `.inst.n` and `.inst.w` accept raw instructions, first halfword first.
  The assembler checks width only. Literal pools, macros, instruction
  relaxation and numeric local labels are unsupported.

## Module map

| Module | Owns |
| --- | --- |
| `lib.rs` | Public AArch64 API, `Assembly`, `Error`, `ObjectAssembler` |
| `parser.rs` | AArch64 layout passes and their per-pass arena |
| `parser/scanning.rs`, `storage.rs`, `text.rs` | Line and comment scanning |
| `parser/preprocess.rs` | Bounded macro and conditional expansion |
| `parser/arithmetic.rs`, `memory.rs`, `atomic.rs`, `float.rs`, `control.rs`, `system.rs` | A64 instruction families |
| `parser/vector/`, `scalable/` | Advanced SIMD, and opt-in SVE and SME forms |
| `parser/data.rs`, `relocate.rs`, `atoms.rs` | Data sections, symbol expressions, Darwin relocations and linker atoms |
| `parser/debug.rs`, `compact.rs`, `dwarf_line.rs` | DWARF line programs, CFI and compact unwind |
| `parser/elf.rs` | GNU AArch64 syntax for the shared ELF path |
| `parser/program.rs` | Structured `Program` input |
| `macho.rs` | Mach-O object writer |
| `unit.rs` | Semantic link units: atoms, normalized fixups and direct unwind ownership |
| `thumb.rs`, `thumb/` | Thumb instructions, IT blocks, sections, fixups and Arm ELF32 emission |
| `x86/mod.rs` | x86-64 ELF assembler, `Request`, layout loop |
| `x86/source.rs` | GNU statement scanning and numeric local labels |
| `x86/encode.rs`, `encode/tables.rs`, `encode/evex.rs` | Form matching and prefix, ModRM and EVEX emission |
| `x86/relax.rs`, `symbolic.rs` | Short-branch relaxation and symbolic instructions |
| `x86/sections.rs`, `metadata.rs`, `reloc.rs` | ELF sections, symbols and relocation kinds |
| `x86/dwarf.rs` | ELF line tables |
| `x86/arm.rs` | A64 instructions written through the shared ELF writer |
| `x86/inputs.rs`, `metrics.rs` | `.incbin` inputs and `asm-metrics` encoding reports |

## Generated files

| File | Generator | Input |
| --- | --- | --- |
| `src/generated.rs` | `crates/keel-asm/tools/generate.py` | `isa/a64.json` and the `isa/*.txt` selections |
| `src/x86/encode/mnemonics.rs` | `tools/x86-isa/generate.py` | the shared x86 tables |

Regenerate with `python3 crates/keel-asm/tools/generate.py` or
`python3 tools/x86-isa/generate.py`. `python3 tools/test.py generators` checks
that both are current. Every other file is hand-written.
