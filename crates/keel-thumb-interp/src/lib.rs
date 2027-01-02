//! Bounded Thumb execution with caller-provided code and a little-endian data bus.
//!
//! The caller supplies an ELF-style entry address. The stored PC points to the
//! instruction about to execute, without a Thumb state bit.
#![forbid(unsafe_code)]

mod alu;
mod exception;
mod float;
mod memory;
mod system;
mod transfer;

pub use exception::SystemException;
pub use memory::Bus;

use keel_disasm::thumb::{
    Access, Binary, Condition, ItState, Offset, Operation, SpecialRegister, decode,
};
use memory::{DataAccess, Memory};
use std::fmt;

const SP: usize = 13;
const LR: usize = 14;
const PC: usize = 15;

/// The arithmetic flags of the application program status register.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Flags {
    /// Negative.
    pub n: bool,
    /// Zero.
    pub z: bool,
    /// Carry on addition or absence of borrow on subtraction.
    pub c: bool,
    /// Signed overflow.
    pub v: bool,
}

impl Flags {
    fn bits(self) -> u32 {
        (u32::from(self.n) << 31)
            | (u32::from(self.z) << 30)
            | (u32::from(self.c) << 29)
            | (u32::from(self.v) << 28)
    }

    fn from_apsr(value: u32) -> Self {
        Self {
            n: value & (1 << 31) != 0,
            z: value & (1 << 30) != 0,
            c: value & (1 << 29) != 0,
            v: value & (1 << 28) != 0,
        }
    }

    fn nz(&mut self, value: u32) {
        self.n = (value as i32) < 0;
        self.z = value == 0;
    }

    fn add(&mut self, lhs: u32, rhs: u32) -> u32 {
        let (value, carry) = lhs.overflowing_add(rhs);
        self.nz(value);
        self.c = carry;
        self.v = (lhs as i32).overflowing_add(rhs as i32).1;
        value
    }

    fn sub(&mut self, lhs: u32, rhs: u32) -> u32 {
        let (value, borrow) = lhs.overflowing_sub(rhs);
        self.nz(value);
        self.c = !borrow;
        self.v = (lhs as i32).overflowing_sub(rhs as i32).1;
        value
    }

    fn binary(&mut self, kind: Binary, x: u32, y: u32) -> u32 {
        // DDI 0403E.e Shift_C. Register counts use the low byte. Shift by
        // zero keeps carry, and shifts by exactly 32 expose the last bit.
        let count = y & 255;
        let value = match kind {
            Binary::Mul => x.wrapping_mul(y),
            Binary::And => x & y,
            Binary::Eor => x ^ y,
            Binary::Orr => x | y,
            Binary::Lsl | Binary::Lsr | Binary::Asr if count == 0 => x,
            Binary::Lsl => {
                self.c = x.checked_shl(count - 1).unwrap_or(0) >> 31 != 0;
                x.checked_shl(count).unwrap_or(0)
            }
            Binary::Lsr => {
                self.c = x.checked_shr(count - 1).unwrap_or(0) & 1 != 0;
                x.checked_shr(count).unwrap_or(0)
            }
            Binary::Asr => {
                self.c = x >> (count - 1).min(31) & 1 != 0;
                ((x as i32) >> count.min(31)) as u32
            }
        };
        self.nz(value);
        value
    }

    // Arm DDI 0403E.e, ConditionPassed().
    fn passes(self, test: Condition) -> bool {
        match test {
            Condition::Eq => self.z,
            Condition::Ne => !self.z,
            Condition::Hs => self.c,
            Condition::Lo => !self.c,
            Condition::Mi => self.n,
            Condition::Pl => !self.n,
            Condition::Vs => self.v,
            Condition::Vc => !self.v,
            Condition::Hi => self.c && !self.z,
            Condition::Ls => !self.c || self.z,
            Condition::Ge => self.n == self.v,
            Condition::Lt => self.n != self.v,
            Condition::Gt => !self.z && self.n == self.v,
            Condition::Le => self.z || self.n != self.v,
            Condition::Al => true,
        }
    }
}

/// A failed fetch, unsupported operation or exhausted execution budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// An entry point or BX destination with the Thumb state bit clear.
    InvalidTarget(u32),
    /// The PC points outside the supplied code region.
    Unmapped(u32),
    /// The instruction at this PC extends past the supplied bytes.
    Truncated(u32),
    /// Execution semantics are unavailable for the instruction at this PC.
    Unsupported(u32),
    /// An explicit UDF trap, distinct from missing emulator support.
    Undefined(u32),
    /// A WFE has retired and no event has arrived.
    Sleeping(u32),
    /// The RAM or code region wraps or overlaps the other region.
    InvalidMap,
    /// An external interrupt number outside the Cortex-M7 NVIC range.
    InvalidIrq(u16),
    /// Invalid saved state in the exception frame at this address.
    InvalidFrame(u32),
    /// A stack pointer is not word aligned.
    InvalidSp(u32),
    /// Data at this address cannot be read in full.
    Read(u32),
    /// Data at this address cannot be written in full.
    Write(u32),
    /// An instruction at this PC is forbidden in its IT slot.
    InvalidIt(u32),
    /// The instruction budget ran out before executing this PC.
    Limit(u32),
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::InvalidTarget(addr) => write!(f, "invalid Thumb target {addr:#010x}"),
            Self::Unmapped(pc) => write!(f, "unmapped instruction at {pc:#010x}"),
            Self::Truncated(pc) => write!(f, "truncated instruction at {pc:#010x}"),
            Self::Unsupported(pc) => write!(f, "unsupported Thumb instruction at {pc:#010x}"),
            Self::Undefined(pc) => write!(f, "UDF trap at {pc:#010x}"),
            Self::Sleeping(pc) => write!(f, "waiting for an event at {pc:#010x}"),
            Self::InvalidMap => write!(f, "overlapping or wrapping Thumb memory regions"),
            Self::InvalidIrq(irq) => write!(f, "invalid external interrupt {irq}"),
            Self::InvalidFrame(sp) => write!(f, "invalid exception frame at {sp:#010x}"),
            Self::InvalidSp(sp) => write!(f, "unaligned stack pointer {sp:#010x}"),
            Self::Read(addr) => write!(f, "invalid data read at {addr:#010x}"),
            Self::Write(addr) => write!(f, "invalid data write at {addr:#010x}"),
            Self::InvalidIt(pc) => write!(f, "invalid IT block at {pc:#010x}"),
            Self::Limit(pc) => write!(f, "step limit reached at {pc:#010x}"),
        }
    }
}

impl std::error::Error for Fault {}

fn thumb_address(target: u32) -> Result<u32, Fault> {
    if target & 1 == 0 {
        Err(Fault::InvalidTarget(target))
    } else {
        Ok(target & !1)
    }
}

/// A simulated breakpoint. The PC stays on the BKPT instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Breakpoint {
    /// Immediate operand of BKPT.
    pub imm: u8,
    /// Instructions executed in this run, including BKPT.
    pub steps: u64,
}

// Arm DDI 0403E.e §B1.5. Only one deferred save can exist. The first FP
// instruction in any nested handler completes it before activating a new context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FpContext {
    Inactive,
    Active,
    Lazy(u32),
}

/// Thumb core, floating-point registers, event state and local exclusive monitor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cpu {
    regs: [u32; 16],
    flags: Flags,
    it: ItState,
    handlers: Vec<exception::Handler>,
    fp_context: FpContext,
    q: bool,
    ge: u8,
    primask: bool,
    basepri: u8,
    priority_mask: u8,
    faultmask: bool,
    npriv: bool,
    spsel: bool,
    inactive_sp: u32,
    event: bool,
    sleeping: bool,
    exclusive: Option<(u32, usize)>,
    fpu: float::Fpu,
}

impl Cpu {
    /// Clear registers and flags, then set PC from an odd Thumb entry address.
    ///
    /// # Errors
    /// Returns [`Fault::InvalidTarget`] if bit zero is clear.
    pub fn new(entry: u32) -> Result<Self, Fault> {
        let mut regs = [0; 16];
        regs[PC] = thumb_address(entry)?;
        Ok(Self {
            regs,
            flags: Flags::default(),
            it: ItState::default(),
            handlers: Vec::new(),
            fp_context: FpContext::Inactive,
            q: false,
            ge: 0,
            primask: false,
            basepri: 0,
            priority_mask: u8::MAX,
            faultmask: false,
            npriv: false,
            spsel: false,
            inactive_sp: 0,
            event: false,
            sleeping: false,
            exclusive: None,
            fpu: float::Fpu::default(),
        })
    }

    /// Whether PRIMASK currently blocks configurable exceptions.
    pub fn interrupts_masked(&self) -> bool {
        self.primask
    }

    /// Whether execution is blocked after a WFE.
    pub fn sleeping(&self) -> bool {
        self.sleeping
    }

    /// Signal a local event. A waiting core consumes the event immediately.
    pub fn signal_event(&mut self) {
        self.event = !self.sleeping;
        self.sleeping = false;
    }

    fn apsr(&self) -> u32 {
        self.flags.bits() | (u32::from(self.q) << 27) | (u32::from(self.ge) << 16)
    }

    /// General registers, SP, LR and PC in architectural register order.
    pub fn registers(&self) -> &[u32; 16] {
        &self.regs
    }

    /// Address of the next instruction.
    pub fn pc(&self) -> u32 {
        self.regs[PC]
    }

    /// Current APSR arithmetic flags.
    pub fn flags(&self) -> Flags {
        self.flags
    }

    /// Set the current full-descending stack pointer (MSP on reset).
    ///
    /// # Errors
    /// Returns [`Fault::InvalidSp`] if the address is not word aligned.
    pub fn set_sp(&mut self, sp: u32) -> Result<(), Fault> {
        if !sp.is_multiple_of(4) {
            return Err(Fault::InvalidSp(sp));
        }
        self.regs[SP] = sp;
        Ok(())
    }

    /// Execute one instruction from the bytes starting at PC. Only the supplied
    /// bytes are readable. BKPT returns its immediate without advancing the PC.
    ///
    /// # Errors
    /// An FP access can activate the context before its data transfer faults.
    pub fn step(&mut self, bytes: &[u8]) -> Result<Option<u8>, Fault> {
        let mut memory = Memory {
            base: self.pc(),
            code: bytes,
            ram_base: 0,
            ram: &mut [],
        };
        memory.validate()?;
        self.step_with_bus(bytes, &mut memory)
    }

    /// Execute the instruction fetched at PC, routing all data transfers through the bus.
    /// A breakpoint returns its immediate and leaves PC on the breakpoint.
    /// FP activation and a completed lazy save survive a subsequent FP transfer fault.
    ///
    /// # Errors
    /// Returns a decode, execution or bus fault, or [`Fault::Sleeping`] if still waiting.
    pub fn step_with_bus(&mut self, bytes: &[u8], bus: &mut impl Bus) -> Result<Option<u8>, Fault> {
        if self.sleeping {
            return Err(Fault::Sleeping(self.pc()));
        }
        let pc = self.pc();
        let inst = decode(bytes, pc.into()).ok_or(Fault::Truncated(pc))?;
        let op = inst.operation().ok_or(Fault::Unsupported(pc))?;
        self.step_operation(op, inst.len() as u32, bus)
    }

    fn step_operation(
        &mut self,
        op: Operation,
        len: u32,
        bus: &mut impl Bus,
    ) -> Result<Option<u8>, Fault> {
        let pc = self.pc();
        let mut next = pc.wrapping_add(len);
        let loads_pc = matches!(op, Operation::Bx { .. })
            || matches!(op, Operation::Access(access) if access.writes_pc())
            || matches!(op, Operation::Pop { mask } if mask & (1 << PC) != 0);
        let mut it = self.it;
        let condition = it.next();
        if let Some(test) = condition {
            // DDI 0403E.e §§A7.3.3 and A7.7.38. Check the IT slot even when
            // its predicate fails. Branches require the final slot.
            let branch = loads_pc
                || matches!(
                    op,
                    Operation::Branch { .. }
                        | Operation::Mov { rd: 15, .. }
                        | Operation::Bl { .. }
                        | Operation::Blx { .. }
                        | Operation::TableBranch { .. }
                );
            if matches!(
                op,
                Operation::It(_)
                    | Operation::Cps { .. }
                    | Operation::CpsFault { .. }
                    | Operation::CompareBranch { .. }
                    | Operation::Branch {
                        condition: Some(_),
                        ..
                    }
            ) || matches!(op, Operation::Float(fp) if !fp.allowed_in_it())
                || (branch && it != ItState::default())
            {
                return Err(Fault::InvalidIt(pc));
            }
            if !self.flags.passes(test) && !matches!(op, Operation::Bkpt { .. }) {
                self.regs[PC] = next;
                self.it = it;
                return Ok(None);
            }
        }
        // POP can change registers before a bad exception frame is detected.
        let saved = (loads_pc && !self.handlers.is_empty()).then_some(self.regs);
        let unprivileged =
            !self.privileged() || matches!(op, Operation::Access(Access::Unprivileged { .. }));
        let bus = &mut DataAccess { bus, unprivileged };
        let mut flags = self.flags;
        let r = &mut self.regs;
        match op {
            Operation::Movs { rd, imm } => {
                r[rd as usize] = imm.into();
                flags.nz(imm.into());
            }
            Operation::Adds { rd, imm } => {
                r[rd as usize] = flags.add(r[rd as usize], imm.into());
            }
            Operation::Subs { rd, imm } => {
                r[rd as usize] = flags.sub(r[rd as usize], imm.into());
            }
            Operation::Cmp { rn, imm } => {
                flags.sub(r[rn as usize], imm.into());
            }
            Operation::AddReg { rd, rn, rm } => {
                r[rd as usize] = flags.add(r[rn as usize], r[rm as usize]);
            }
            Operation::SubReg { rd, rn, rm } => {
                r[rd as usize] = flags.sub(r[rn as usize], r[rm as usize]);
            }
            // CCR.DIV_0_TRP is clear. SDIV also wraps INT_MIN / -1 to INT_MIN.
            Operation::Sdiv { rd, rn, rm } => {
                let x = r[rn as usize] as i32;
                let y = r[rm as usize] as i32;
                r[rd as usize] = if y == 0 { 0 } else { x.wrapping_div(y) as u32 };
            }
            Operation::Udiv { rd, rn, rm } => {
                r[rd as usize] = r[rn as usize].checked_div(r[rm as usize]).unwrap_or(0);
            }
            Operation::CmpReg { rn, rm } => {
                flags.sub(r[rn as usize], r[rm as usize]);
            }
            Operation::Binary { kind, rd, rm } => {
                r[rd as usize] = flags.binary(kind, r[rd as usize], r[rm as usize]);
            }
            Operation::Sxtb { rd, rm } => r[rd as usize] = r[rm as usize] as i8 as u32,
            Operation::Sxth { rd, rm } => r[rd as usize] = r[rm as usize] as i16 as u32,
            Operation::Uxtb { rd, rm } => r[rd as usize] = r[rm as usize] & 0xff,
            Operation::Uxth { rd, rm } => r[rd as usize] = r[rm as usize] & 0xffff,
            Operation::Add { rd, rm } => {
                r[rd as usize] = r[rd as usize].wrapping_add(r[rm as usize]);
            }
            // DDI 0403E.e, MOV (register) T1 uses ALUWritePC. A simple branch
            // discards bit zero and cannot perform exception return.
            Operation::Mov { rd: 15, rm } => next = r[rm as usize] & !1,
            Operation::Mov { rd, rm } => r[rd as usize] = r[rm as usize],
            Operation::Movw { rd, imm } => r[rd as usize] = imm.into(),
            Operation::Movt { rd, imm } => {
                let dest = &mut r[rd as usize];
                *dest = (*dest & 0xffff) | (u32::from(imm) << 16);
            }
            Operation::Transfer {
                kind,
                rt,
                rn,
                offset,
            } => {
                let base = if rn == 15 {
                    pc.wrapping_add(4) & !3
                } else {
                    r[rn as usize]
                };
                let addr = base.wrapping_add(match offset {
                    Offset::Immediate(imm) => imm.into(),
                    Offset::Register(rm) => r[rm as usize],
                });
                transfer::single(kind, addr, &mut r[rt as usize], bus)?;
            }
            Operation::Alu(op) => alu::execute(
                op,
                r,
                &mut flags,
                condition.is_some(),
                &mut self.q,
                &mut self.ge,
            )?,
            Operation::Access(op) => transfer::execute(op, r, &mut next, &mut self.exclusive, bus)?,
            Operation::Float(op) => {
                if let FpContext::Lazy(addr) = self.fp_context {
                    self.fpu.save_context(addr, bus)?;
                }
                // Arm DDI 0403E.e §B1.6.3. ExecuteFPCheck precedes the data transfer.
                self.fp_context = FpContext::Active;
                self.fpu.execute(op, r, &mut flags, bus)?;
            }
            Operation::AddSp { rd, imm } => r[rd as usize] = r[SP].wrapping_add(imm.into()),
            Operation::SubSp { imm } => r[SP] = r[SP].wrapping_sub(imm.into()),
            Operation::Adr { rd, target } => r[rd as usize] = target,
            Operation::Push { mask } => {
                let sp = r[SP].wrapping_sub(mask.count_ones() * 4);
                transfer::multiple(r, &mut next, sp, mask, false, bus)?;
                r[SP] = sp;
            }
            Operation::Pop { mask } => {
                transfer::multiple(r, &mut next, r[SP], mask, true, bus)?;
                r[SP] = r[SP].wrapping_add(mask.count_ones() * 4);
            }
            Operation::It(state) => it = state,
            Operation::Branch { condition, target } => {
                if condition.is_none_or(|test| self.flags.passes(test)) {
                    next = target;
                }
            }
            Operation::Bl { target } => {
                r[LR] = next | 1;
                next = target;
            }
            Operation::Bx { rm } => next = thumb_address(r[rm as usize])?,
            Operation::Blx { rm } => {
                let target = thumb_address(r[rm as usize])?;
                r[LR] = next | 1;
                next = target;
            }
            Operation::CompareBranch {
                rn,
                nonzero,
                target,
            } => {
                if (r[rn as usize] != 0) == nonzero {
                    next = target;
                }
            }
            Operation::TableBranch { rn, rm, halfword } => {
                let base = if rn == 15 { next } else { r[rn as usize] };
                let addr = base.wrapping_add(r[rm as usize] << u32::from(halfword));
                let mut entry = [0; 2];
                bus.read(addr, &mut entry[..1 + usize::from(halfword)])?;
                next = next.wrapping_add(2 * u32::from(u16::from_le_bytes(entry)));
            }
            Operation::Cps { disable } => {
                if self.privileged() {
                    self.primask = disable;
                }
            }
            Operation::CpsFault { disable, primask } => {
                if self.privileged() {
                    self.faultmask = disable;
                    if primask {
                        self.primask = disable;
                    }
                }
            }
            Operation::MrsIpsr { rd } => self.regs[rd as usize] = u32::from(self.ipsr()),
            Operation::Mrs { rd, primask } => {
                let reg = if primask {
                    SpecialRegister::Primask
                } else {
                    SpecialRegister::Apsr
                };
                self.regs[rd as usize] = self.read_special(reg);
            }
            Operation::MrsSpecial { rd, reg } => {
                self.regs[rd as usize] = self.read_special(reg);
            }
            Operation::Msr { rn, primask } => {
                let reg = if primask {
                    SpecialRegister::Primask
                } else {
                    SpecialRegister::Apsr
                };
                let value = r[rn as usize];
                self.write_special(reg, 2, value, &mut flags);
            }
            Operation::MsrSpecial { rn, reg, mask } => {
                let value = r[rn as usize];
                self.write_special(reg, mask, value, &mut flags);
            }
            Operation::Clrex => self.exclusive = None,
            Operation::Wfe => self.sleeping = !std::mem::take(&mut self.event),
            Operation::Sev => self.event = true,
            Operation::Udf { .. } => return Err(Fault::Undefined(pc)),
            Operation::Bkpt { imm } => return Ok(Some(imm)),
            // The bus completes synchronously and instructions are fetched one at a time.
            Operation::Nop | Operation::Dmb | Operation::Dsb | Operation::Isb => {}
        }
        if let Some(previous) = saved
            && next >= 0xf000_0000
        {
            if let Err(fault) = self.exception_return(next, bus) {
                self.regs = previous;
                return Err(fault);
            }
            return Ok(None);
        }
        // Narrow instructions with implicit flag writes preserve NZCV in IT.
        if condition.is_none()
            || matches!(
                op,
                Operation::Cmp { .. }
                    | Operation::CmpReg { .. }
                    | Operation::Float(_)
                    | Operation::Alu(_)
                    | Operation::Msr { .. }
                    | Operation::MsrSpecial { .. }
            )
        {
            self.flags = flags;
        }
        self.it = it;
        self.regs[PC] = next;
        Ok(None)
    }

    /// Fetch from the code region at `base` until BKPT or a fault.
    ///
    /// # Errors
    /// Returns the first step error, an unmapped fetch, or [`Fault::Limit`]
    /// after exactly `limit` instructions. The partial state remains observable.
    pub fn run(&mut self, base: u32, code: &[u8], limit: u64) -> Result<Breakpoint, Fault> {
        self.run_with_ram(base, code, 0, &mut [], limit)
    }

    /// Execute with one immutable code region and caller-owned, non-executable RAM.
    /// Both regions permit little-endian loads. Only RAM permits stores.
    ///
    /// # Errors
    /// Returns [`Fault::InvalidMap`] for overlapping or wrapping regions.
    /// Stops on the first fetch or execution error, or after `limit` instructions.
    /// FP activation and a completed lazy save survive a subsequent FP transfer fault.
    pub fn run_with_ram(
        &mut self,
        base: u32,
        code: &[u8],
        ram_base: u32,
        ram: &mut [u8],
        limit: u64,
    ) -> Result<Breakpoint, Fault> {
        let mut memory = Memory {
            base,
            code,
            ram_base,
            ram,
        };
        memory.validate()?;
        for steps in 1..=limit {
            let pc = self.pc();
            if self.sleeping {
                return Err(Fault::Sleeping(pc));
            }
            let bytes = pc
                .checked_sub(base)
                .and_then(|offset| code.get(offset as usize..))
                .filter(|bytes| !bytes.is_empty())
                .ok_or(Fault::Unmapped(pc))?;
            if let Some(imm) = self.step_with_bus(bytes, &mut memory)? {
                return Ok(Breakpoint { imm, steps });
            }
        }
        Err(Fault::Limit(self.pc()))
    }
}

#[cfg(kani)]
#[doc(hidden)]
pub mod kani_bridge {
    use super::*;
    use keel_disasm::thumb::{Alu, Binary, Condition, Float, ItState};

    /// Empty bus for non-memory instruction proofs.
    #[derive(Debug, Default)]
    pub struct NoBus;

    impl Bus for NoBus {
        fn read(&mut self, addr: u32, _data: &mut [u8]) -> Result<(), Fault> {
            Err(Fault::Read(addr))
        }

        fn write(&mut self, addr: u32, _data: &[u8]) -> Result<(), Fault> {
            Err(Fault::Write(addr))
        }
    }

    impl Cpu {
        pub fn kani_set_reg(&mut self, idx: usize, val: u32) {
            self.regs[idx] = val;
        }

        pub fn kani_set_flags(&mut self, flags: Flags) {
            self.flags = flags;
        }

        pub fn kani_set_apsr(&mut self, flags: Flags, q: bool, ge: u8) {
            self.flags = flags;
            self.q = q;
            self.ge = ge & 0x0f;
        }

        pub fn kani_apsr(&self) -> u32 {
            self.apsr()
        }

        pub fn kani_q(&self) -> bool {
            self.q
        }

        pub fn kani_ge(&self) -> u8 {
            self.ge
        }

        pub fn kani_it(&self) -> ItState {
            self.it
        }

        pub fn kani_set_it(&mut self, it: ItState) {
            self.it = it;
        }

        pub fn kani_exec_alu(&mut self, op: Alu, in_it: bool) -> Result<(), Fault> {
            alu::execute(
                op,
                &mut self.regs,
                &mut self.flags,
                in_it,
                &mut self.q,
                &mut self.ge,
            )
        }

        pub fn kani_exec_binary(&mut self, kind: Binary, x: u32, y: u32) -> u32 {
            self.flags.binary(kind, x, y)
        }

        pub fn kani_flags_passes(&self, cond: Condition) -> bool {
            self.flags.passes(cond)
        }

        pub fn kani_set_s(&mut self, s: u8, bits: u32) {
            self.fpu.kani_set_word(usize::from(s), bits);
        }

        pub fn kani_s(&self, s: u8) -> u32 {
            self.fpu.kani_word(usize::from(s))
        }

        pub fn kani_set_d(&mut self, d: u8, bits: u64) {
            let base = 2 * usize::from(d);
            self.fpu.kani_set_word(base, bits as u32);
            self.fpu.kani_set_word(base + 1, (bits >> 32) as u32);
        }

        pub fn kani_d(&self, d: u8) -> u64 {
            let base = 2 * usize::from(d);
            u64::from(self.fpu.kani_word(base)) | (u64::from(self.fpu.kani_word(base + 1)) << 32)
        }

        pub fn kani_set_fpscr_rmode(&mut self, rmode: u8) {
            self.fpu.kani_set_rmode(rmode & 3);
        }

        pub fn kani_exec_float(&mut self, op: Float) -> Result<(), Fault> {
            let mut bus = NoBus;
            self.fpu
                .execute(op, &mut self.regs, &mut self.flags, &mut bus)
        }

        /// Step one decoded `Operation` through the production `Cpu::step_operation`
        /// path (IT checks, condition evaluation, execution, and flag suppression).
        pub fn kani_step_operation(
            &mut self,
            op: Operation,
            len: u32,
        ) -> Result<Option<u8>, Fault> {
            let mut bus = NoBus;
            self.step_operation(op, len, &mut bus)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Condition, Flags};

    #[test]
    fn signed_and_unsigned_branches_follow_the_arithmetic_result() {
        // Check the predicates against integer comparisons, including signed overflow.
        for x in [0_u32, 1, 0x7fff_ffff, 0x8000_0000, u32::MAX] {
            for y in [0_u32, 1, 0x7fff_ffff, 0x8000_0000, u32::MAX] {
                let mut flags = Flags::default();
                assert_eq!(flags.sub(x, y), x.wrapping_sub(y));
                let (a, b) = (i64::from(x as i32), i64::from(y as i32));
                let overflow = i32::try_from(a - b).is_err();
                let negative = (x.wrapping_sub(y) as i32) < 0;
                let conditions = [
                    x == y,
                    x != y,
                    x >= y,
                    x < y,
                    negative,
                    !negative,
                    overflow,
                    !overflow,
                    x > y,
                    x <= y,
                    a >= b,
                    a < b,
                    a > b,
                    a <= b,
                ];
                let predicates = [
                    Condition::Eq,
                    Condition::Ne,
                    Condition::Hs,
                    Condition::Lo,
                    Condition::Mi,
                    Condition::Pl,
                    Condition::Vs,
                    Condition::Vc,
                    Condition::Hi,
                    Condition::Ls,
                    Condition::Ge,
                    Condition::Lt,
                    Condition::Gt,
                    Condition::Le,
                ];
                for (test, taken) in predicates.into_iter().zip(conditions) {
                    assert_eq!(flags.passes(test), taken, "x={x:#x} y={y:#x} {test:?}");
                }
            }
        }
    }
}
