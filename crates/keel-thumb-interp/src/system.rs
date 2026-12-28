//! M-profile special register transfers (Arm DDI 0403E.e §B5.2).

use super::{Cpu, Flags, FpContext, SP};
use keel_disasm::thumb::SpecialRegister;
use keel_disasm::thumb::SpecialRegister::*;

impl Cpu {
    /// BASEPRI priority threshold, with zero meaning no threshold.
    pub fn basepri(&self) -> u8 {
        self.basepri
    }

    /// Configure the number of implemented NVIC/BASEPRI priority MSBs (1..=8; ARMv7-M DDI 0403E.e §B1.4.3).
    /// Unimplemented lower bits are RAZ/WI (e.g. 4 bits -> mask `0xf0` on STM32H7).
    pub fn set_priority_bits(&mut self, bits: u8) {
        let bits = bits.clamp(1, 8);
        self.priority_mask = (!0u8).wrapping_shl(u32::from(8 - bits));
        self.basepri &= self.priority_mask;
    }

    /// Whether FAULTMASK is set.
    pub fn faultmask(&self) -> bool {
        self.faultmask
    }

    /// CONTROL as seen by the current context, including FPCA.
    pub fn control(&self) -> u8 {
        u8::from(self.npriv)
            | (u8::from(self.spsel) << 1)
            | (u8::from(self.fp_context_active()) << 2)
    }

    pub(super) fn privileged(&self) -> bool {
        !self.npriv || !self.handlers.is_empty()
    }

    pub(super) fn select_stack(&mut self, process: bool) {
        if self.spsel != process {
            std::mem::swap(&mut self.regs[SP], &mut self.inactive_sp);
            self.spsel = process;
        }
    }

    fn stack_bank(&mut self, process: bool) -> &mut u32 {
        if self.spsel == process {
            &mut self.regs[SP]
        } else {
            &mut self.inactive_sp
        }
    }

    pub(super) fn read_special(&self, reg: SpecialRegister) -> u32 {
        match reg {
            Apsr | Eapsr => self.apsr(),
            Iapsr | Xpsr => self.apsr() | u32::from(self.ipsr()),
            Ipsr | Iepsr => u32::from(self.ipsr()),
            Epsr => 0,
            Control => u32::from(self.control()),
            _ if !self.privileged() => 0,
            Msp | Psp if self.spsel == (reg == Psp) => self.regs[SP],
            Msp | Psp => self.inactive_sp,
            Primask => u32::from(self.primask),
            Basepri | BasepriMax => u32::from(self.basepri),
            Faultmask => u32::from(self.faultmask),
        }
    }

    pub(super) fn write_special(
        &mut self,
        reg: SpecialRegister,
        mask: u8,
        value: u32,
        flags: &mut Flags,
    ) {
        match reg {
            Apsr | Iapsr | Eapsr | Xpsr => {
                if mask & 1 != 0 {
                    self.ge = ((value >> 16) & 15) as u8;
                }
                if mask & 2 != 0 {
                    *flags = Flags::from_apsr(value);
                    self.q = value & (1 << 27) != 0;
                }
            }
            _ if !self.privileged() => {}
            Ipsr | Epsr | Iepsr => {}
            Msp | Psp => *self.stack_bank(reg == Psp) = value & !3,
            Primask => self.primask = value & 1 != 0,
            Basepri => self.basepri = (value as u8) & self.priority_mask,
            BasepriMax => {
                // ARMv7-M DDI 0403E.e §B5.2.3 & verified on Cortex-M7 r1p2 silicon:
                // compare the raw low byte R[n]<7:0> before RAZ/WI masking unimplemented
                // low priority bits on store (so e.g. 0x01 < 0x40 stores 0x00).
                let raw = value as u8;
                if raw != 0 && (self.basepri == 0 || raw < self.basepri) {
                    self.basepri = raw & self.priority_mask;
                }
            }
            // All modeled exceptions have configurable priority. FAULTMASK itself
            // raises execution priority to -1. CPSIE f can clear it in that state.
            Faultmask if !self.faultmask => self.faultmask = value & 1 != 0,
            Faultmask => {}
            Control => {
                self.npriv = value & 1 != 0;
                if self.handlers.is_empty() {
                    self.select_stack(value & 2 != 0);
                }
                if !matches!(self.fp_context, FpContext::Lazy(_)) {
                    self.fp_context = if value & 4 != 0 {
                        FpContext::Active
                    } else {
                        FpContext::Inactive
                    };
                }
            }
        }
    }
}
