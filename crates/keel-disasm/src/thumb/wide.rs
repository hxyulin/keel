use super::{Condition, Operation, data, general, general_index, hint, target};

pub(super) fn operation(first: u16, second: u16, pc: u32) -> Option<Operation> {
    match first {
        0xea00..=0xebff if second & 0x8000 == 0 => data::shifted(first, second).map(Operation::Alu),
        0xf3af if second == 0x8000 => Some(Operation::Nop),
        0xf000..=0xf7ff if second & 0x8000 != 0 => branch(first, second, pc),
        _ if matches!(first & 0xfbf0, 0xf240 | 0xf2c0) => {
            let rd = general_index((second >> 8) & 15)?;
            let imm = ((first & 15) << 12) | data::imm12(first, second);
            Some(if first & 0x80 == 0 {
                Operation::Movw { rd, imm }
            } else {
                Operation::Movt { rd, imm }
            })
        }
        0xfb90..=0xfb9f | 0xfbb0..=0xfbbf if second & 0xf0f0 == 0xf0f0 => {
            let rd = general_index((second >> 8) & 15)?;
            let rn = general_index(first & 15)?;
            let rm = general_index(second & 15)?;
            Some(if first & 0x20 == 0 {
                Operation::Sdiv { rd, rn, rm }
            } else {
                Operation::Udiv { rd, rn, rm }
            })
        }
        0xf000..=0xf7ff => data::immediate(first, second, pc).map(Operation::Alu),
        0xfa00..=0xfaff if second & 0xf000 == 0xf000 => {
            data::register(first, second).map(Operation::Alu)
        }
        0xfb00..=0xfbff => data::multiply(first, second).map(Operation::Alu),
        _ => None,
    }
}

pub(super) fn other_assembly(first: u16, second: u16, _pc: u32) -> Option<String> {
    match first {
        0xf3ef if second & 0xf000 == 0x8000 => {
            let rd = general((second >> 8) & 15)?;
            Some(format!(
                "mrs {rd}, {}",
                special_register(second & 255, false)?
            ))
        }
        0xf380..=0xf38f if second & 0xff00 == 0x8800 => {
            let rn = general(first & 15)?;
            Some(format!(
                "msr {}, {rn}",
                special_register(second & 255, true)?
            ))
        }
        0xf3af if second & 0xfff0 == 0x8000 => Some(format!("{}.w", hint(second & 15)?)),
        0xf3bf if second & 0xff00 == 0x8f00 => barrier(second),
        _ => None,
    }
}

// Arm DDI 0403E.e §B5.2. Only the default MSR mask (0b10) is handled.
fn special_register(sysm: u16, write: bool) -> Option<&'static str> {
    Some(match sysm {
        0 if write => "apsr_nzcvq",
        0 => "apsr",
        1 if !write => "iapsr",
        2 if !write => "eapsr",
        3 if !write => "xpsr",
        5 if !write => "ipsr",
        6 if !write => "epsr",
        7 if !write => "iepsr",
        8 => "msp",
        9 => "psp",
        16 => "primask",
        17 => "basepri",
        18 => "basepri_max",
        19 => "faultmask",
        20 => "control",
        _ => return None,
    })
}

fn barrier(second: u16) -> Option<String> {
    let name = match second {
        0x8f2f => return Some("clrex".into()),
        0x8f40..=0x8f4f => "dsb",
        0x8f50..=0x8f5f => "dmb",
        0x8f6f => return Some("isb sy".into()),
        _ => return None,
    };
    let option = match second & 15 {
        2 => "oshst",
        3 => "osh",
        6 => "nshst",
        7 => "nsh",
        10 => "ishst",
        11 => "ish",
        14 => "st",
        15 => "sy",
        _ => return None,
    };
    Some(format!("{name} {option}"))
}

fn branch(first: u16, second: u16, pc: u32) -> Option<Operation> {
    let s = u32::from((first >> 10) & 1);
    let j1 = u32::from((second >> 13) & 1);
    let j2 = u32::from((second >> 11) & 1);
    let low = u32::from(second & 0x7ff) << 1;
    match second & 0xd000 {
        0x8000 => {
            // B<c>.W has a direct S:J2:J1:imm6:imm11:0 displacement.
            let condition = Condition::decode((first >> 6) & 15)?;
            let high = (s << 20) | (j2 << 19) | (j1 << 18);
            let offset = high | (u32::from(first & 0x3f) << 12) | low;
            Some(Operation::Branch {
                condition: Some(condition),
                target: target(pc, offset, 21),
            })
        }
        0x9000 | 0xd000 => {
            // B.W and BL instead encode I1 and I2 relative to the sign.
            let i1 = 1 ^ j1 ^ s;
            let i2 = 1 ^ j2 ^ s;
            let high = (s << 24) | (i1 << 23) | (i2 << 22);
            let offset = high | (u32::from(first & 0x3ff) << 12) | low;
            let target = target(pc, offset, 25);
            Some(if second & 0x4000 == 0 {
                Operation::Branch {
                    condition: None,
                    target,
                }
            } else {
                Operation::Bl { target }
            })
        }
        _ => None,
    }
}
