//! Integer memory transfers. Commit writeback only after the entire access succeeds.

use crate::{Bus, Fault, PC, SP, thumb_address};
use keel_disasm::thumb::{Access, Index, Transfer};

fn address(r: &[u32; 16], rn: u8, index: Index) -> (u32, Option<u32>) {
    let base = if rn == 15 {
        r[PC].wrapping_add(4) & !3
    } else {
        r[rn as usize]
    };
    match index {
        Index::Offset(n) => (base.wrapping_add_signed(n.into()), None),
        Index::Register { rm, shift } => (base.wrapping_add(r[rm as usize] << shift), None),
        Index::Pre(n) => {
            let addr = base.wrapping_add_signed(n.into());
            (addr, Some(addr))
        }
        Index::Post(n) => (base, Some(base.wrapping_add_signed(n.into()))),
    }
}

fn put(r: &mut [u32; 16], reg: u8, value: u32) {
    // The architectural SP always reads zero in bits [1:0].
    r[reg as usize] = if reg as usize == SP {
        value & !3
    } else {
        value
    };
}

pub(super) fn execute(
    op: Access,
    r: &mut [u32; 16],
    next: &mut u32,
    exclusive: &mut Option<(u32, usize)>,
    bus: &mut impl Bus,
) -> Result<(), Fault> {
    match op {
        Access::Single {
            kind,
            rt,
            rn,
            index,
        } => {
            let (addr, update) = address(r, rn, index);
            if rt == 15 {
                aligned(addr, 4, true)?;
            }
            let mut value = r[rt as usize];
            single(kind, addr, &mut value, bus)?;
            if rt == 15 {
                *next = thumb_address(value)?;
            } else {
                put(r, rt, value);
            }
            if let Some(base) = update {
                put(r, rn, base);
            }
        }
        Access::Preload { .. } => {}
        Access::Unprivileged {
            kind,
            rt,
            rn,
            offset,
        } => {
            let addr = r[rn as usize].wrapping_add(u32::from(offset));
            single(kind, addr, &mut r[rt as usize], bus)?;
        }
        Access::Pair {
            load,
            rt,
            rt2,
            rn,
            index,
        } => {
            let (addr, update) = address(r, rn, index);
            aligned(addr, 4, load)?;
            let (a, b) = (rt as usize, rt2 as usize);
            if load {
                let pair = u64::from_le_bytes(read(bus, addr)?);
                r[a] = pair as u32;
                r[b] = (pair >> 32) as u32;
            } else {
                let pair = u64::from(r[a]) | (u64::from(r[b]) << 32);
                bus.write(addr, &pair.to_le_bytes())?;
            }
            if let Some(base) = update {
                put(r, rn, base);
            }
        }
        Access::Multiple {
            load,
            rn,
            mask,
            decrement,
            writeback,
            ..
        } => {
            let len = mask.count_ones() * 4;
            let base = r[rn as usize];
            let (addr, updated) = if decrement {
                let start = base.wrapping_sub(len);
                (start, start)
            } else {
                (base, base.wrapping_add(len))
            };
            multiple(r, next, addr, mask, load, bus)?;
            if writeback {
                put(r, rn, updated);
            }
        }
        Access::Exclusive {
            status,
            rt,
            rn,
            offset,
            bytes,
        } => {
            let addr = r[rn as usize].wrapping_add(offset.into());
            let key = (addr, bytes as usize);
            if let Some(rd) = status {
                let success = exclusive.take() == Some(key);
                aligned(addr, bytes.into(), false)?;
                if success {
                    bus.write(addr, &r[rt as usize].to_le_bytes()[..bytes as usize])?;
                }
                r[rd as usize] = u32::from(!success);
            } else {
                aligned(addr, bytes.into(), true)?;
                let mut word = [0; 4];
                bus.read(addr, &mut word[..bytes as usize])?;
                r[rt as usize] = u32::from_le_bytes(word);
                *exclusive = Some(key);
            }
        }
    }
    Ok(())
}

// STM32 PM0253 §3.3.5 and §3.4. Regular single transfers can access unaligned
// normal memory. Exclusive, multiple, doubleword and PC loads require alignment.
fn aligned(addr: u32, bytes: u32, load: bool) -> Result<(), Fault> {
    if addr.is_multiple_of(bytes) {
        Ok(())
    } else if load {
        Err(Fault::Read(addr))
    } else {
        Err(Fault::Write(addr))
    }
}

fn read<const N: usize>(bus: &mut impl Bus, addr: u32) -> Result<[u8; N], Fault> {
    let mut bytes = [0; N];
    bus.read(addr, &mut bytes)?;
    Ok(bytes)
}

pub(super) fn single(
    kind: Transfer,
    addr: u32,
    value: &mut u32,
    bus: &mut impl Bus,
) -> Result<(), Fault> {
    match kind {
        Transfer::Ldr => *value = u32::from_le_bytes(read(bus, addr)?),
        Transfer::Ldrh => *value = u16::from_le_bytes(read(bus, addr)?).into(),
        Transfer::Ldrb => *value = u8::from_le_bytes(read(bus, addr)?).into(),
        Transfer::Ldrsh => *value = i16::from_le_bytes(read(bus, addr)?) as u32,
        Transfer::Ldrsb => *value = i8::from_le_bytes(read(bus, addr)?) as u32,
        Transfer::Str => bus.write(addr, &value.to_le_bytes())?,
        Transfer::Strh => bus.write(addr, &(*value as u16).to_le_bytes())?,
        Transfer::Strb => bus.write(addr, &[*value as u8])?,
    }
    Ok(())
}

pub(super) fn multiple(
    r: &mut [u32; 16],
    next: &mut u32,
    addr: u32,
    mask: u16,
    load: bool,
    bus: &mut impl Bus,
) -> Result<(), Fault> {
    aligned(addr, 4, load)?;
    let mut buffer = [0; 64];
    let data = &mut buffer[..4 * mask.count_ones() as usize];
    let regs = (0..PC).filter(|reg| mask & (1 << reg) != 0);
    if load {
        bus.read(addr, data)?;
        let words = data.as_chunks::<4>().0;
        if mask & (1 << PC) != 0 {
            let target = words.last().ok_or(Fault::Read(addr))?;
            *next = thumb_address(u32::from_le_bytes(*target))?;
        }
        for (reg, word) in regs.zip(words) {
            r[reg] = u32::from_le_bytes(*word);
        }
    } else {
        for (reg, word) in regs.zip(data.as_chunks_mut::<4>().0) {
            *word = r[reg].to_le_bytes();
        }
        bus.write(addr, data)?;
    }
    Ok(())
}
