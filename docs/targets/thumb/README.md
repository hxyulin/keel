# Thumb C and ELF32

Keel compiles freestanding C for `thumbv7em-none-eabi`. It can assemble
unified Thumb source, link Arm ELF32 objects, disassemble the image and run it
to a breakpoint. The commands below use only the Keel binary.

## Run a C program

Save this entry point as `start.s`. It passes 6 in r0 and stops after the call.

```asm
.global _start
_start: movs r0, #6
        bl sum
        bkpt #0
```

Save the loop as `sum.c`. The pointer initializer references the second
element of an array in a different translation unit.

```c
extern unsigned table[2];
unsigned *bias = &table[1];
unsigned total;
unsigned add(unsigned, unsigned);

unsigned sum(unsigned n) {
    unsigned value = 3 + total;
    while (n) {
        value = add(value, n);
        n--;
    }
    total = value + *bias;
    return total;
}
```

Save the initial data and callee as `add.c`.

```c
unsigned table[2] = {99, 5};

unsigned add(unsigned a, unsigned b) {
    return a + b;
}
```

```sh
target=thumbv7em-none-eabi
keel asm --target "$target" start.s -o start.o
keel cc --target "$target" -c sum.c -o sum.o
keel cc --target "$target" -c add.c -o add.o
keel link --target "$target" start.o sum.o add.o -o sum.elf
keel disasm sum.elf
keel emulate sum.elf
```

Expect `bkpt #0`, `r0=0x0000001d` (3 + 21 + 5) and `sp=0x20010000`.
To inspect each stage, use `cc -E`, `cc --emit-ir` or `cc -S` with the same
target. Assembly is the default text output. Use `-c` or `--emit-object -o`
to assemble it directly. Compile one source file per invocation.

## C and calling convention

The frontend uses ILP32. Pointers, `long` and `int` are four bytes each.
Plain `char` is unsigned. `size_t` is `unsigned int` and `ptrdiff_t` is `int`.
Keel supplies freestanding headers including `stdint.h` and `stddef.h`.
It does not search a host SDK or provide a C runtime.

The [Thumb backend](../../../crates/keel-codegen/src/thumb.rs) implements a
subset of the [base AAPCS32](https://github.com/ARM-software/abi-aa/blob/main/aapcs32/aapcs32.rst).
By default (`-mfloat-abi=soft`), functions take up to eight integer or pointer
arguments, each at most 32 bits. The first four use r0–r3. Later arguments occupy consecutive words
at the caller's SP. The result uses r0 or is void. Narrow integer arguments
and results extend to 32 bits according to their signedness. SP stays
eight-byte aligned across calls.

Supported operations include integer arithmetic, division and remainder,
shifts, comparisons, conditional expressions, loops, direct calls, recursion,
local storage, pointer arithmetic and byte, halfword and word loads and
stores. Globals can include arrays and pointers to symbols with byte offsets.
The backend keeps values in stack slots across calls. Each function can use
up to 504 bytes for values, local storage, branch arguments and outgoing
arguments, plus eight bytes for saved registers. Branches must fit the
[assembler's supported encodings](../../../crates/keel-asm/README.md#thumb-elf32).

Use the default compilation mode or `-O0`. The Thumb backend rejects
unsupported operations, including double precision, vectors, wide integer
calls, indirect calls, variadic calls, aggregate arguments and inline
assembly. A successful preprocessor or IR dump alone does not establish that
the module can be emitted. The standalone `compile` and `opt` commands do
not accept the Thumb target.

## Single precision on Cortex-M7

Enable the AAPCS32 VFP variant for each translation unit that uses `float`.
For example, save this filter as `filter.c`.

```c
float step(float *previous, float input, float gain) {
    *previous += gain * (input - *previous);
    return *previous;
}
```

```sh
keel cc --target thumbv7em-none-eabi -mfloat-abi=hard -c filter.c -o filter.o
```

The Rust API selects the same mode with `thumb::compile_with_abi(module, FloatAbi::Hard)`.
`thumb::compile` keeps the base ABI. Soft mode has no floating-point runtime helpers.

- The first 16 float arguments use S0–S15. Integer and pointer arguments
  independently use r0–r3. Overflow arguments share consecutive stack words
  in source order. Float results use S0. Keel leaves S16–S31 untouched.
  The 504-byte frame limit includes spill slots and outgoing stack arguments.
- Use `f` suffixes on literals to avoid promotion to `double`. Keel supports
  f32 constants, memory operations, arithmetic, negation, comparisons, selection,
  `__builtin_fabsf` and `__builtin_sqrtf`. Multiply and add round separately.
  Unordered comparisons are false except for `!=` and the IR predicate `uno`.
  Conversions to signed or unsigned 32-bit integers truncate toward zero,
  saturate on overflow and give zero for NaN.
- Assembly uses annotated `.inst.w` encodings. Objects identify v7E-M,
  Thumb-2, FPv5-D16 and `Tag_ABI_VFP_args=1`. Use matching GCC options
  `-mcpu=cortex-m7 -mthumb -mfpu=fpv5-d16 -mfloat-abi=hard` and disable
  contraction with `-ffp-contract=off` for bitwise comparisons. Keel's
  linker does not check or merge ABI attributes. Use the GNU linker for
  GCC output containing literal pools.
- The target assumes FPU access, round-to-nearest-even and gradual underflow.
  Firmware startup must enable the FPU before executing FP instructions.

With `arm-none-eabi-gcc` on PATH, run the PID and mixed-call comparisons with
`cargo test -p keel --test thumb -- --ignored`.

## Linking and execution

The [linker](../../../crates/keel-link/README.md#thumb-elf32) places code at
`0x08000000` in input order. Use `-e name` to override `_start`. The entry
address carries the Thumb state bit. Calls use `R_ARM_THM_CALL`, code
references to globals use MOVW/MOVT relocations, and pointers in initialized
data use `R_ARM_ABS32`. The [disassembler](../../../crates/keel-disasm/README.md#armv7e-m-thumb)
uses mapping symbols to distinguish code from literal pools.

`emulate` loads one read-execute segment and an optional read-write segment
into a fixed execution environment. RAM spans `0x20000000` through
`0x2000ffff`. The loader copies initialized bytes from the writable segment
and clears the rest of RAM, including BSS. Static storage may occupy up to
56 KiB. The stack starts at the end of RAM and grows downward. The loader
leaves at least 8 KiB available at entry. Stack and globals share RAM, so
deep recursion can overwrite globals before reaching an unmapped address.

The [interpreter](../../../crates/keel-thumb-interp/README.md) starts at the
ELF entry. Each BKPT stops successfully and reports its immediate, PC, step
count, registers and flags. `--max-steps N` overrides the default budget of
100,000 instructions. A skipped IT slot consumes a step. Unsupported
instructions, invalid memory accesses and budget exhaustion are errors.
An explicit UDF trap and a WFE blocked without an event have distinct
diagnostics. A sleeping CPU does not fetch another instruction.
This environment does not model reset vectors, interrupts, peripherals or
hardware timing. Instruction counts cannot establish real-time deadlines.

For firmware tests, use the [interpreter bus API](../../../crates/keel-thumb-interp/README.md#embedding-a-board)
to supply the memory map, interrupts and device behavior. Its decoder accepts
more instructions than the C backend emits, including double precision.
