//! Integer load/store addressing, register lists and local exclusives.

use super::{Transfer, general_index, memory, reg, registers};

/// Byte displacement to apply to a base register. Only Pre and Post write it back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Index {
    /// Signed immediate byte offset.
    Offset(i16),
    /// Add a register shifted left by zero to three bits.
    Register { rm: u8, shift: u8 },
    /// Transfer at the updated address.
    Pre(i16),
    /// Transfer at the original address.
    Post(i16),
}

impl Index {
    // P:U:W encode pre/post indexing, sign and writeback (Arm DDI 0403E.e §A7.7).
    fn indexed(mode: u16, magnitude: i16) -> Option<Self> {
        let offset = if mode & 2 == 0 { -magnitude } else { magnitude };
        match mode & 5 {
            1 => Some(Self::Post(offset)),
            4 => Some(Self::Offset(offset)),
            5 => Some(Self::Pre(offset)),
            _ => None,
        }
    }

    fn assembly(self, base: u8) -> String {
        let rn = reg(base.into());
        match self {
            Self::Offset(offset) => memory(base.into(), offset.into()),
            Self::Register { rm, shift: 0 } => format!("[{rn}, {}]", reg(rm.into())),
            Self::Register { rm, shift } => format!("[{rn}, {}, lsl #{shift}]", reg(rm.into())),
            Self::Pre(offset) => format!("[{rn}, #{offset}]!"),
            Self::Post(offset) => format!("[{rn}], #{offset}"),
        }
    }
}

/// Wide integer memory instructions and narrow LDM/STM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// With Rn=15, the base is Align(PC+4, 4).
    Single {
        kind: Transfer,
        rt: u8,
        rn: u8,
        index: Index,
    },
    /// Access memory with unprivileged permissions, without writeback.
    Unprivileged {
        kind: Transfer,
        rt: u8,
        rn: u8,
        offset: u8,
    },
    /// Cache preload hint. The interpreter does not access memory.
    Preload {
        instruction: bool,
        rn: u8,
        index: Index,
    },
    /// The lower address holds Rt regardless of register numbers.
    Pair {
        load: bool,
        rt: u8,
        rt2: u8,
        rn: u8,
        index: Index,
    },
    /// Registers transfer in ascending order at ascending addresses.
    Multiple {
        load: bool,
        rn: u8,
        mask: u16,
        decrement: bool,
        writeback: bool,
        wide: bool,
    },
    /// Status is absent for loads and names the success register for stores.
    Exclusive {
        status: Option<u8>,
        rt: u8,
        rn: u8,
        offset: u16,
        bytes: u8,
    },
}

impl Access {
    /// PC loads may only occupy the final slot of an IT block.
    pub fn writes_pc(self) -> bool {
        match self {
            Self::Single { rt, .. } => rt == 15,
            Self::Multiple { mask, .. } => mask & 0x8000 != 0,
            Self::Pair { .. }
            | Self::Exclusive { .. }
            | Self::Preload { .. }
            | Self::Unprivileged { .. } => false,
        }
    }

    pub(super) fn assembly(self) -> String {
        let register = |i: u8| reg(i.into());
        match self {
            Self::Single {
                kind,
                rt,
                rn,
                index,
            } => {
                let width = match index {
                    Index::Register { .. } => ".w",
                    Index::Offset(n) if n >= 0 || rn == 15 => ".w",
                    _ => "",
                };
                format!(
                    "{}{width} {}, {}",
                    kind.mnemonic(),
                    register(rt),
                    index.assembly(rn)
                )
            }
            Self::Unprivileged {
                kind,
                rt,
                rn,
                offset,
            } => {
                let address = memory(rn.into(), offset.into());
                format!("{}t {}, {address}", kind.mnemonic(), register(rt))
            }
            Self::Preload {
                instruction,
                rn,
                index,
            } => {
                let name = if instruction { "pli" } else { "pld" };
                format!("{name} {}", index.assembly(rn))
            }
            Self::Pair {
                load,
                rt,
                rt2,
                rn,
                index,
            } => {
                let name = if load { "ldrd" } else { "strd" };
                format!(
                    "{name} {}, {}, {}",
                    register(rt),
                    register(rt2),
                    index.assembly(rn)
                )
            }
            Self::Multiple {
                load,
                rn,
                mask,
                decrement,
                writeback,
                wide,
            } => {
                let list = registers(mask);
                if rn == 13 && writeback && load != decrement {
                    return if load {
                        format!("pop.w {list}")
                    } else {
                        format!("push.w {list}")
                    };
                }
                let name = if load { "ldm" } else { "stm" };
                let mode = if decrement {
                    "db"
                } else if wide {
                    ".w"
                } else {
                    ""
                };
                let suffix = if writeback { "!" } else { "" };
                format!("{name}{mode} {}{suffix}, {list}", register(rn))
            }
            Self::Exclusive {
                status,
                rt,
                rn,
                offset,
                bytes,
            } => {
                let suffix = match bytes {
                    1 => "b",
                    2 => "h",
                    _ => "",
                };
                let address = memory(rn.into(), offset.into());
                let rt = register(rt);
                match status {
                    None => format!("ldrex{suffix} {rt}, {address}"),
                    Some(rd) => format!("strex{suffix} {}, {rt}, {address}", register(rd)),
                }
            }
        }
    }
}

pub(super) fn decode(first: u16, second: Option<u16>) -> Option<Access> {
    match (first, second) {
        (0xc000..=0xcfff, None) => {
            let load = first & 0x800 != 0;
            let rn = ((first >> 8) & 7) as u8;
            let mask = first & 255;
            let in_list = mask & (1 << rn) != 0;
            if mask == 0 || (!load && in_list && mask.trailing_zeros() != u32::from(rn)) {
                return None;
            }
            Some(Access::Multiple {
                load,
                rn,
                mask,
                decrement: false,
                writeback: !load || !in_list,
                wide: false,
            })
        }
        (0xe800..=0xe9ff, Some(second)) => multiple_or_exclusive(first, second),
        (0xf800..=0xf9ff, Some(second)) => single(first, second),
        _ => None,
    }
}

fn single(first: u16, second: u16) -> Option<Access> {
    let rn = (first & 15) as u8;
    let rt = (second >> 12) as u8;
    let op = first & 0xff70;
    let positive = first & 0x80 != 0;
    if rt == 15 && matches!(op, 0xf810 | 0xf910) {
        let index = if rn == 15 || positive {
            let offset = (second & 0xfff) as i16;
            Index::Offset(if positive { offset } else { -offset })
        } else if second & 0x0fc0 == 0 {
            Index::Register {
                rm: general_index(second & 15)?,
                shift: ((second >> 4) & 3) as u8,
            }
        } else if second & 0x0f00 == 0x0c00 {
            Index::Offset(-((second & 0xff) as i16))
        } else {
            return None;
        };
        return Some(Access::Preload {
            instruction: op == 0xf910,
            rn,
            index,
        });
    }
    let kind = match op {
        0xf800 => Transfer::Strb,
        0xf810 => Transfer::Ldrb,
        0xf820 => Transfer::Strh,
        0xf830 => Transfer::Ldrh,
        0xf840 if rt != 15 => Transfer::Str,
        0xf850 => Transfer::Ldr,
        0xf910 => Transfer::Ldrsb,
        0xf930 => Transfer::Ldrsh,
        _ => return None,
    };
    // Byte and halfword loads into PC share space with prefetch hints.
    if !matches!(kind, Transfer::Ldr | Transfer::Str) {
        general_index(rt.into())?;
    }
    let index = if rn == 15 || positive {
        if rn == 15 && first & 0x10 == 0 {
            return None;
        }
        let offset = (second & 0xfff) as i16;
        Index::Offset(if positive { offset } else { -offset })
    } else if second & 0x0fc0 == 0 {
        Index::Register {
            rm: general_index(second & 15)?,
            shift: ((second >> 4) & 3) as u8,
        }
    } else if second & 0x800 != 0 {
        let mode = (second >> 8) & 7;
        // P=1,U=1,W=0 selects the unprivileged forms in this encoding.
        if mode == 6 {
            return Some(Access::Unprivileged {
                kind,
                rt: general_index(rt.into())?,
                rn,
                offset: second as u8,
            });
        }
        if mode & 1 != 0 && rn == rt {
            return None;
        }
        Index::indexed(mode, (second & 0xff) as i16)?
    } else {
        return None;
    };
    Some(Access::Single {
        kind,
        rt,
        rn,
        index,
    })
}

fn multiple_or_exclusive(first: u16, second: u16) -> Option<Access> {
    let rn = (first & 15) as u8;
    let load = first & 0x10 != 0;
    let writeback = first & 0x20 != 0;
    if first & 0x40 == 0 {
        if rn == 15
            || !matches!(first & 0x180, 0x080 | 0x100)
            || second.count_ones() < 2
            || second & 0x2000 != 0
            || (second & 0x8000 != 0 && (!load || second & 0x4000 != 0))
            || (writeback && second & (1 << rn) != 0)
        {
            return None;
        }
        return Some(Access::Multiple {
            load,
            rn,
            mask: second,
            decrement: first & 0x100 != 0,
            writeback,
            wide: true,
        });
    }
    let rt = general_index(second >> 12)?;
    let t2 = (second >> 8) & 15;
    let offset = (second & 0xff) * 4;
    if first & 0x100 != 0 || writeback {
        let rt2 = general_index(t2)?;
        if (load && rt == rt2)
            || (writeback && (rn == rt || rn == rt2))
            || (rn == 15 && (!load || writeback))
        {
            return None;
        }
        // Bit 6 separates U and W in the LDRD and STRD encodings.
        let mode = ((first >> 6) & 6) | ((first >> 5) & 1);
        let index = Index::indexed(mode, offset as i16)?;
        return Some(Access::Pair {
            load,
            rt,
            rt2,
            rn,
            index,
        });
    }
    if rn == 15 {
        return None;
    }
    let (bytes, rd, offset) = if first & 0x80 == 0 {
        (4, t2, offset)
    } else {
        let bytes = match second & 0xff0 {
            0xf40 => 1,
            0xf50 => 2,
            _ => return None,
        };
        (bytes, second & 15, 0)
    };
    let status = if load {
        if rd != 15 {
            return None;
        }
        None
    } else {
        let rd = general_index(rd)?;
        if rd == rt || rd == rn {
            return None;
        }
        Some(rd)
    };
    Some(Access::Exclusive {
        status,
        rt,
        rn,
        offset,
        bytes,
    })
}
