//! M-profile control flow, interrupt masking and event instructions.

use super::{Operation, general_index};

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
        (0xf3ef, _) if second & 0xf0ff == 0x8005 => Operation::MrsIpsr {
            rd: general_index((second >> 8) & 15)?,
        },
        (0xf3ef, _) if second & 0xf0ef == 0x8000 => Operation::Mrs {
            rd: general_index((second >> 8) & 15)?,
            primask: second & 16 != 0,
        },
        (0xf380..=0xf38f, 0x8800 | 0x8810) => Operation::Msr {
            rn: general_index(first & 15)?,
            primask: second & 16 != 0,
        },
        (0xf3af, 0x8002) => Operation::Wfe,
        (0xf3af, 0x8004) => Operation::Sev,
        (0xf3bf, 0x8f2f) => Operation::Clrex,
        (0xf3bf, 0x8f4f) => Operation::Dsb,
        (0xf3bf, 0x8f5f) => Operation::Dmb,
        (0xf3bf, 0x8f6f) => Operation::Isb,
        _ => return None,
    })
}
