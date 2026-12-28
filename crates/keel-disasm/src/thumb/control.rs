//! M-profile control flow, interrupt masking and event instructions.

use super::{Operation, general_index};

/// Special-purpose registers named by MRS and MSR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpecialRegister {
    Apsr,
    Iapsr,
    Eapsr,
    Xpsr,
    Ipsr,
    Epsr,
    Iepsr,
    Msp,
    Psp,
    Primask,
    Basepri,
    BasepriMax,
    Faultmask,
    Control,
}

impl SpecialRegister {
    fn decode(sysm: u8) -> Option<Self> {
        Some(match sysm {
            0 => Self::Apsr,
            1 => Self::Iapsr,
            2 => Self::Eapsr,
            3 => Self::Xpsr,
            5 => Self::Ipsr,
            6 => Self::Epsr,
            7 => Self::Iepsr,
            8 => Self::Msp,
            9 => Self::Psp,
            16 => Self::Primask,
            17 => Self::Basepri,
            18 => Self::BasepriMax,
            19 => Self::Faultmask,
            20 => Self::Control,
            _ => return None,
        })
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Apsr => "apsr",
            Self::Iapsr => "iapsr",
            Self::Eapsr => "eapsr",
            Self::Xpsr => "xpsr",
            Self::Ipsr => "ipsr",
            Self::Epsr => "epsr",
            Self::Iepsr => "iepsr",
            Self::Msp => "msp",
            Self::Psp => "psp",
            Self::Primask => "primask",
            Self::Basepri => "basepri",
            Self::BasepriMax => "basepri_max",
            Self::Faultmask => "faultmask",
            Self::Control => "control",
        }
    }

    /// Whether the register includes the writable APSR fields.
    pub fn includes_apsr(self) -> bool {
        matches!(self, Self::Apsr | Self::Iapsr | Self::Eapsr | Self::Xpsr)
    }
}

pub(super) fn narrow(op: u16, pc: u32) -> Option<Operation> {
    Some(match op {
        0x4780..=0x47ff if op & 7 == 0 => Operation::Blx {
            rm: general_index((op >> 3) & 15)?,
        },
        _ if op & 0xf500 == 0xb100 => {
            let offset = ((op >> 3) & 0x40) | ((op >> 2) & 0x3e);
            Operation::CompareBranch {
                rn: (op & 7) as u8,
                nonzero: op & 0x800 != 0,
                target: pc.wrapping_add(u32::from(offset)),
            }
        }
        0xb662 | 0xb672 => Operation::Cps {
            disable: op & 16 != 0,
        },
        0xb661 | 0xb663 | 0xb671 | 0xb673 => Operation::CpsFault {
            disable: op & 16 != 0,
            primask: op & 2 != 0,
        },
        0xbf20 => Operation::Wfe,
        0xbf40 => Operation::Sev,
        0xde00..=0xdeff => Operation::Udf { imm: op as u8 },
        _ => return None,
    })
}

pub(super) fn wide(first: u16, second: u16) -> Option<Operation> {
    Some(match (first, second) {
        (0xe8d0..=0xe8df, _) if first & 15 != 13 && second & 0xffe0 == 0xf000 => {
            Operation::TableBranch {
                rn: (first & 15) as u8,
                rm: general_index(second & 15)?,
                halfword: second & 16 != 0,
            }
        }
        (0xf3ef, _) if second & 0xf000 == 0x8000 => {
            let rd = general_index((second >> 8) & 15)?;
            match SpecialRegister::decode(second as u8)? {
                SpecialRegister::Ipsr => Operation::MrsIpsr { rd },
                reg @ (SpecialRegister::Apsr | SpecialRegister::Primask) => Operation::Mrs {
                    rd,
                    primask: reg == SpecialRegister::Primask,
                },
                reg => Operation::MrsSpecial { rd, reg },
            }
        }
        (0xf380..=0xf38f, _) if second & 0xf300 == 0x8000 => {
            let rn = general_index(first & 15)?;
            let reg = SpecialRegister::decode(second as u8)?;
            let mask = ((second >> 10) & 3) as u8;
            if mask == 0 || (mask != 2 && !reg.includes_apsr()) {
                return None;
            }
            if mask == 2 && matches!(reg, SpecialRegister::Apsr | SpecialRegister::Primask) {
                Operation::Msr {
                    rn,
                    primask: reg == SpecialRegister::Primask,
                }
            } else {
                Operation::MsrSpecial { rn, reg, mask }
            }
        }
        (0xf3af, 0x8002) => Operation::Wfe,
        (0xf3af, 0x8004) => Operation::Sev,
        (0xf3bf, 0x8f2f) => Operation::Clrex,
        (0xf3bf, 0x8f4f) => Operation::Dsb,
        (0xf3bf, 0x8f5f) => Operation::Dmb,
        (0xf3bf, 0x8f6f) => Operation::Isb,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_transfer_masks_are_reserved_outside_the_apsr_aliases() {
        for sysm in 0..=u8::MAX {
            let reg = SpecialRegister::decode(sysm);
            for mask in 0..=3 {
                let second = 0x8000 | (mask << 10) | u16::from(sysm);
                let decoded = wide(0xf38e, second);
                let legal = reg.is_some_and(|reg| mask == 2 || (mask != 0 && reg.includes_apsr()));
                assert_eq!(decoded.is_some(), legal, "{second:04x}");
            }
        }
    }
}
