//! One immutable, executable region and one mutable, non-executable region.
//! Slice checks cover the whole access before a store or stack transfer begins.

use crate::Fault;

/// Data bus for one Thumb instruction. Addresses are bytes and words are little-endian.
/// Validate each complete transaction before changing memory or device state. The CPU
/// supplies one contiguous slice even for a multiple-register instruction. Instruction
/// fetch is separate to keep device registers non-executable.
pub trait Bus {
    /// Read exactly the requested bytes, or return a fault.
    fn read(&mut self, addr: u32, data: &mut [u8]) -> Result<(), Fault>;

    /// Write the entire slice, or return a fault before modifying the destination.
    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), Fault>;

    /// Read using unprivileged permissions. The default uses the same address map.
    fn read_unprivileged(&mut self, addr: u32, data: &mut [u8]) -> Result<(), Fault> {
        self.read(addr, data)
    }

    /// Write using unprivileged permissions. The default uses the same address map.
    fn write_unprivileged(&mut self, addr: u32, data: &[u8]) -> Result<(), Fault> {
        self.write(addr, data)
    }
}

pub(super) struct DataAccess<'a, B> {
    pub bus: &'a mut B,
    pub unprivileged: bool,
}

impl<B: Bus> Bus for DataAccess<'_, B> {
    fn read(&mut self, addr: u32, data: &mut [u8]) -> Result<(), Fault> {
        if self.unprivileged {
            self.bus.read_unprivileged(addr, data)
        } else {
            self.bus.read(addr, data)
        }
    }

    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), Fault> {
        if self.unprivileged {
            self.bus.write_unprivileged(addr, data)
        } else {
            self.bus.write(addr, data)
        }
    }
}

pub(super) struct Memory<'a> {
    pub base: u32,
    pub code: &'a [u8],
    pub ram_base: u32,
    pub ram: &'a mut [u8],
}

impl Memory<'_> {
    pub fn validate(&self) -> Result<(), Fault> {
        let end = |base: u32, len: usize| {
            u64::from(base)
                .checked_add(len as u64)
                .filter(|&end| end <= 1 << 32)
                .ok_or(Fault::InvalidMap)
        };
        let code_end = end(self.base, self.code.len())?;
        let ram_end = end(self.ram_base, self.ram.len())?;
        if !self.ram.is_empty()
            && !self.code.is_empty()
            && u64::from(self.base) < ram_end
            && u64::from(self.ram_base) < code_end
        {
            return Err(Fault::InvalidMap);
        }
        Ok(())
    }
}

impl Bus for Memory<'_> {
    fn read(&mut self, addr: u32, out: &mut [u8]) -> Result<(), Fault> {
        for (base, data) in [(self.ram_base, &*self.ram), (self.base, self.code)] {
            if let Some(bytes) = addr
                .checked_sub(base)
                .and_then(|offset| data.get(offset as usize..))
                .and_then(|tail| tail.get(..out.len()))
            {
                out.copy_from_slice(bytes);
                return Ok(());
            }
        }
        Err(Fault::Read(addr))
    }

    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), Fault> {
        addr.checked_sub(self.ram_base)
            .and_then(|offset| self.ram.get_mut(offset as usize..))
            .and_then(|tail| tail.get_mut(..data.len()))
            .ok_or(Fault::Write(addr))?
            .copy_from_slice(data);
        Ok(())
    }
}
