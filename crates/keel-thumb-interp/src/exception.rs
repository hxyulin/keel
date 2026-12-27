//! Cortex-M7 MSP frames and lazy FP preservation. See ST PM0253 §2.4 and Arm DDI 0403E.e §B1.5.
//! The board chooses the next interrupt and obtains its handler from the vector table.

use super::{Bus, Cpu, Fault, Flags, FpContext, ItState, LR, PC, SP, thumb_address};

const RETURN_TO_HANDLER: u32 = 0xffff_fff1;
const RETURN_TO_THREAD: u32 = 0xffff_fff9;
const IPSR: u32 = 0x1ff;
const THUMB: u32 = 1 << 24;
const PADDING: u32 = 1 << 9;
const SAVED: [usize; 7] = [0, 1, 2, 3, 12, LR, PC];

fn exception_number(irq: Option<u16>) -> u32 {
    irq.map_or(0, |irq| 16 + u32::from(irq))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Handler {
    irq: u16,
    extended: bool,
}

impl Handler {
    fn frame_size(self) -> u32 {
        if self.extended { 104 } else { 32 }
    }

    fn return_address(self, parent: Option<u16>) -> u32 {
        let basic = if parent.is_some() {
            RETURN_TO_HANDLER
        } else {
            RETURN_TO_THREAD
        };
        if self.extended {
            basic & !(1 << 4)
        } else {
            basic
        }
    }
}

impl Cpu {
    /// The currently executing external interrupt, or None in Thread mode.
    pub fn active_irq(&self) -> Option<u16> {
        self.active_irqs.last().map(|h| h.irq)
    }

    /// True for the current handler and any handlers it has preempted.
    pub fn irq_active(&self, irq: u16) -> bool {
        self.active_irqs.iter().any(|h| h.irq == irq)
    }

    /// Whether the current context uses the FPU (CONTROL.FPCA).
    pub fn fp_context_active(&self) -> bool {
        self.fp_context == FpContext::Active
    }

    /// The reserved S0 address (FPCAR) while a lazy FP save is pending.
    pub fn lazy_fp_address(&self) -> Option<u32> {
        match self.fp_context {
            FpContext::Lazy(addr) => Some(addr),
            FpContext::Inactive | FpContext::Active => None,
        }
    }

    /// Stack an MSP frame and enter an external IRQ from Thread mode.
    /// Returns false if masked or in a handler. Keep the interrupt pending in that case.
    /// Use [`Self::preempt_irq`] after checking priority to support nesting.
    ///
    /// # Errors
    /// An invalid IRQ, invalid vector or inaccessible stack leaves the CPU unchanged.
    pub fn enter_irq(&mut self, irq: u16, handler: u32, bus: &mut impl Bus) -> Result<bool, Fault> {
        if self.active_irq().is_some() {
            return Ok(false);
        }
        self.preempt_irq(irq, handler, bus)
    }

    /// Enter an external IRQ from Thread or Handler mode on MSP.
    /// Active FP contexts reserve an extended frame with a deferred S0–S15 and FPSCR save.
    /// The caller must check the NVIC enable bit and preemption priority. Keep the
    /// request pending if PRIMASK or an already active IRQ prevents entry.
    ///
    /// # Errors
    /// An IRQ outside 0..240, invalid vector or inaccessible stack leaves the CPU unchanged.
    pub fn preempt_irq(
        &mut self,
        irq: u16,
        handler: u32,
        bus: &mut impl Bus,
    ) -> Result<bool, Fault> {
        if self.interrupts_masked() || self.irq_active(irq) {
            return Ok(false);
        }
        if irq >= 240 {
            return Err(Fault::InvalidIrq(irq));
        }
        let interrupted = self.active_irq();
        let pc = thumb_address(handler)?;
        let sp = self.regs[SP];
        let active = Handler {
            irq,
            extended: self.fp_context_active(),
        };
        let frame = sp.wrapping_sub(active.frame_size()) & !7;
        let it = u32::from(self.it.bits());
        let xpsr = self.apsr()
            | THUMB
            | exception_number(interrupted)
            | ((it & 3) << 25)
            | ((it & 0xfc) << 8)
            | if sp & 4 != 0 { PADDING } else { 0 };
        let mut bytes = [0; 32];
        for (word, index) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(SAVED) {
            *word = self.regs[index].to_le_bytes();
        }
        bytes[28..].copy_from_slice(&xpsr.to_le_bytes());
        bus.write(frame, &bytes)?;
        self.regs[SP] = frame;
        self.regs[PC] = pc;
        self.regs[LR] = active.return_address(interrupted);
        if active.extended {
            self.fp_context = FpContext::Lazy(frame.wrapping_add(32));
        }
        self.active_irqs.push(active);
        self.it = ItState::default();
        self.sleeping = false;
        self.event = true; // Armv7-M ExceptionTaken sets the local event register.
        self.exclusive = None;
        Ok(true)
    }

    pub(super) fn exception_return(&mut self, next: u32, bus: &mut impl Bus) -> Result<(), Fault> {
        // Only the directly interrupted context may resume. Reject forged EXC_RETURN
        // and stacked IPSR values before committing any restored state.
        let Some((&active, ancestors)) = self.active_irqs.split_last() else {
            return Err(Fault::InvalidTarget(next | 1));
        };
        let parent = ancestors.last().map(|h| h.irq);
        if next != active.return_address(parent) & !1 {
            return Err(Fault::InvalidTarget(next | 1));
        }
        let frame = self.regs[SP];
        let mut bytes = [0; 32];
        bus.read(frame, &mut bytes)?;
        let words = bytes.as_chunks::<4>().0;
        let xpsr = u32::from_le_bytes(words[7]);
        let pc = u32::from_le_bytes(words[6]);
        if xpsr & (THUMB | IPSR) != (THUMB | exception_number(parent)) || pc & 1 != 0 {
            return Err(Fault::InvalidFrame(frame));
        }
        let bits = ((xpsr >> 25) & 3) | ((xpsr >> 8) & 0xfc);
        let it = ItState::from_bits(bits as u8).ok_or(Fault::InvalidFrame(frame))?;
        if active.extended {
            let addr = frame.wrapping_add(32);
            match self.lazy_fp_address() {
                Some(saved) if saved != addr => return Err(Fault::InvalidFrame(frame)),
                Some(_) => {} // No handler touched the live registers.
                None => self.fpu.restore_context(addr, bus)?,
            }
            self.fp_context = FpContext::Active;
        } else if self.fp_context_active() {
            // A basic return must leave any older lazy save pending.
            self.fp_context = FpContext::Inactive;
        }
        for (index, word) in SAVED.into_iter().zip(words) {
            self.regs[index] = u32::from_le_bytes(*word);
        }
        let padding = if xpsr & PADDING != 0 { 4 } else { 0 };
        self.regs[SP] = frame.wrapping_add(active.frame_size()) | padding;
        self.flags = Flags::from_apsr(xpsr);
        self.q = xpsr & (1 << 27) != 0;
        self.ge = ((xpsr >> 16) & 15) as u8;
        self.it = it;
        self.active_irqs.pop();
        self.event = true;
        self.exclusive = None;
        Ok(())
    }
}
