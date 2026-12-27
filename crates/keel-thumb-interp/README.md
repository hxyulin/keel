# keel-thumb-interp

A bounded Rust interpreter for [typed Thumb operations](../keel-disasm/README.md#armv7e-m-thumb).
It runs integer and scalar floating-point instructions, memory transfers and
a subset of Cortex-M exception and event behavior without an external emulator.

`Cpu::new(entry)` accepts an odd Thumb address. `pc()` returns the even address
of the next instruction. `step(bytes)` executes one instruction and treats the
supplied bytes as read-only memory starting at that PC. `run(base, code, limit)`
maps a single readable, executable region. Both stop on BKPT or the first error.

SDIV and UDIV preserve NZCV. With the default `CCR.DIV_0_TRP=0`, a zero
divisor gives zero. Signed division truncates toward zero and returns
`0x80000000` for `INT_MIN / -1` (Arm DDI 0403E.e, pages A7-350 and A7-426).

## Memory and stack

`run_with_ram(base, code, ram_base, ram, limit)` adds caller-owned,
non-executable RAM. The two regions must be disjoint and fit the 32-bit
address space without wrapping. Use `set_sp` to initialize the word-aligned,
full-descending stack pointer. A stack starting at the end of RAM grows
toward lower addresses. SP defaults to zero.

Loads and stores are little-endian. Ordinary single-register transfers permit
unaligned accesses. An access must fit entirely within one region. Stores
require RAM. PUSH and POP validate the complete access before committing
any changes, including the Thumb state bit of a stacked return address.

## Conditional execution and stops

IT uses the conditions and advancement rules in Arm DDI 0403E.e §§A7.3.3
and A7.7.38. An instruction skipped by its predicate consumes one slot and
one step without accessing data. CMP can change the predicate for the next
slot. Narrow operations with implicit flag writes preserve NZCV inside IT.
The interpreter rejects nested IT, branches with their own condition inside
IT, and transfers to PC before the last slot. It requires a supported encoding
even in skipped slots. BKPT always stops, as specified by §A7.7.17.

The narrow `MOV PC, Rm` takes R0–R12 or LR as a target. It clears bit zero
and branches in Thumb state. Only an interworking branch or a PC load
can perform exception return (Arm DDI 0403E.e, ALUWritePC and BXWritePC).

A breakpoint leaves the PC at the instruction and counts toward the budget.
An instruction that faults leaves the PC and IT state at that instruction.
The FP access check can already have saved a context, cleared the live
FPSCR and activated FP state before a data transfer faults.
An out-of-region branch faults at the next fetch.
A caller can resume after a budget error by supplying another budget.

`Fault::Undefined` reports a deliberate UDF trap. `Fault::Unsupported` means
the interpreter has no execution semantics for the current instruction.

## Embedding a board

Use `Cpu::step_with_bus(bytes, bus)` with the instruction bytes starting at
`cpu.pc()`. Keep the fetch region separate from the data bus. The board
supplies reset vector words to `Cpu::new` and `set_sp`. It owns the address
map, device state, interrupt selection and instruction budget.

`Bus::read` and `Bus::write` operate on complete little-endian transfers.
Validate a whole slice before writing any byte. An instruction can read a
device and subsequently fault on the loaded value. Device read side effects
are the bus implementation's responsibility. The local exclusive monitor
checks the exact address and width. STREX consumes the reservation. CLREX,
interrupt entry and return clear it. There is no shared monitor or DMA snooping.
Barriers assume synchronous transactions and uncached instruction fetch.

`enter_irq` takes an external IRQ number (0 through 239) and an odd handler
address. It accepts requests only in Thread mode. For nesting, the board
selects an enabled, pending IRQ whose preemption priority outranks the
current handler, then calls `preempt_irq`. This also works in Thread mode.
`preempt_system_exception` accepts `SystemException::PendSv` and
`SystemException::SysTick` after the same priority check. Entry returns
false when PRIMASK blocks the request or that exception is already active.
The board keeps the request pending in either case.

`ipsr()` and guest `MRS Rd, IPSR` report zero for Thread mode, 14 for PendSV,
15 for SysTick and 16 plus the IRQ number for external interrupts.
`active_irq()` only identifies an executing external interrupt.
`irq_active(irq)` also covers interrupted external handlers.
See [ST PM0253 Rev 6 §§2.2, 2.4 and 3.12.6][pm0253].

MSP frames preserve R0–R3, R12, LR, PC and xPSR, including IT state,
APSR.NZCVQ and GE, stack alignment and the interrupted exception number.
BX, POP or LDR into PC can return from a handler. The core checks the frame
type, return mode and saved IPSR before restoring registers. PRIMASK
remains live across a return.
See [ST PM0253 rev. 6 §2.4.7, Table 20][pm0253].

| Interrupted context | Frame size before alignment | Return to Thread | Return to handler |
|---|---:|---|---|
| Integer | 32 bytes | `0xfffffff9` | `0xfffffff1` |
| FP active | 104 bytes | `0xffffffe9` | `0xffffffe1` |

The core assumes automatic lazy FP preservation (ASPEN and LSPEN set).
The FP access check sets `fp_context_active()` (CONTROL.FPCA).
Exception entry clears that flag. For an active FP context it reserves
space above xPSR. Until the first FP instruction in any nested handler,
`lazy_fp_address()` returns the reserved S0 address, 32 bytes above
the frame base. That instruction first saves S0–S15 and FPSCR.NZCV
in one 68-byte write. Return restores them from the stack, or skips
the transfer if the save never occurred. A completed save survives a
subsequent instruction fault. Software must preserve S16–S31.

### Exception conformance and limits

The [control tests](tests/control.rs) use Cortex-M7 instruction bytes
assembled with Clang. They check the following against the manuals.

- [Arm DDI 0403E.e §§B1.5.6–8][frames] specify the frame offsets,
  alignment and EXC_RETURN encodings. The test with initial MSP 508
  checks all eight core words at 400, S0–S15 at 432 and FPSCR at 496.
  It writes GE into the stacked xPSR and observes the bits through MRS
  after return and again on the next entry.
- [Arm §A7.7.236][vldr] and [B1.6.3][fpcheck] put ExecuteFPCheck
  before VLDR reads data. A failed save leaves the reservation pending.
  A failed load after that save leaves the FP context active in Keel.
- [ST PM0253 §§4.7.2–3][fpccr] describe the pending save address.
  Nested handlers follow the scenarios in [Arm AN298 §§2–3][an298].
  After a save Arm leaves live S0–S15 and FPSCR unspecified. Keel keeps
  the S-register bits and clears the live FPSCR flags following the
  STM32H7 lazy-save example in [ST PM0253 §4.7.7][fpscr].

The model assumes FPU access, eight-byte stack alignment and fixed
FPCCR settings. It exposes FPCA and the pending S0 address to the host.
It omits guest control of these registers, PSP, fault escalation, context
switching, late arrival and tail-chaining. It rejects returns that change
the saved frame type or skip the parent. A failed bus transfer reports
a host fault. The tests cannot validate hardware bus timing or side effects.

### Events

SEV latches one event. WFE consumes it or advances PC and sleeps. A new
event wakes the core and is consumed by the wait. Check `sleeping()` before
stepping again. Use `signal_event()` or deliver an interrupt to wake it.
Exception entry and exception return both set the event bit.

## Floating point and limits

FPv5-D16 uses round-to-nearest-even arithmetic and gradual underflow.
Conversions to integers and to 16- or 32-bit fixed point saturate.
Comparison flags reach the integer flags through VMRS. NaN payloads follow
host arithmetic. FPSCR exception status, traps and alternate control modes
are outside this model. Instruction counts do not represent cycle timing.

See the [C and assembly example](../../docs/targets/thumb/README.md) for
the CLI's fixed memory layout and stop conditions.

[pm0253]: https://www.st.com/resource/en/programming_manual/DM00237416.pdf#page=44
[an298]: https://documentation-service.arm.com/static/5f0352c0cafe527e86f5bc66#page=7
[frames]: https://documentation-service.arm.com/static/606dc36485368c4c2b1bf62f#page=531
[vldr]: https://documentation-service.arm.com/static/606dc36485368c4c2b1bf62f#page=474
[fpcheck]: https://documentation-service.arm.com/static/606dc36485368c4c2b1bf62f#page=565
[fpccr]: https://www.st.com/resource/en/programming_manual/DM00237416.pdf#page=234
[fpscr]: https://www.st.com/resource/en/programming_manual/DM00237416.pdf#page=239
