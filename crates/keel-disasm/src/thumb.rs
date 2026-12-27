//! Little-endian ARMv7E-M Thumb disassembly, one instruction at a time.
//!
//! The caller identifies instruction boundaries. Use [`ItState`] for a sequence with
//! conditional execution. Formatting covers a subset of Thumb-2 and Cortex-M7 floating point.
//! [`Instruction::operation`] extracts operands for the smaller execution subset.

/// Integer data-processing operands.
pub mod alu;
mod control;
mod data;
mod float;
mod it;
mod narrow;
mod operation;
mod transfer;
mod wide;

pub use alu::Alu;
pub use float::{Float, FloatBinary, FloatReg, FloatUnary};
pub use it::ItState;
pub use operation::{Binary, Condition, Offset, Operation, Transfer};
pub use transfer::{Access, Index};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Encoding {
    Narrow([u8; 2]),
    Wide([u8; 4]),
}

/// One complete Thumb instruction, including unsupported encodings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Instruction {
    /// Address of the first halfword, without a Thumb state bit.
    pub address: u64,
    encoding: Encoding,
}

/// Read one instruction from the start of `bytes`, returning `None` only for incomplete input.
///
/// The top five bits of the first halfword determine the width even for an unknown opcode.
/// The caller must keep data and non-Thumb code out of the input.
pub fn decode(bytes: &[u8], address: u64) -> Option<Instruction> {
    let first = *bytes.first_chunk()?;
    let encoding = match u16::from_le_bytes(first) >> 11 {
        0b11101..=0b11111 => Encoding::Wide(*bytes.first_chunk()?),
        _ => Encoding::Narrow(first),
    };
    Some(Instruction { address, encoding })
}

impl Instruction {
    /// Original bytes in memory order.
    pub fn bytes(&self) -> &[u8] {
        match &self.encoding {
            Encoding::Narrow(bytes) => bytes,
            Encoding::Wide(bytes) => bytes,
        }
    }

    /// Instruction length in bytes, either two or four.
    pub fn len(&self) -> usize {
        self.bytes().len()
    }

    /// Always false because decoding requires a complete instruction.
    pub fn is_empty(&self) -> bool {
        false
    }

    fn pc(&self) -> u32 {
        (self.address as u32).wrapping_add(4)
    }

    /// Extract typed operands for the supported execution subset without allocating.
    ///
    /// Returns `None` for all other encodings, even if [`Self::assembly`] can format
    /// them. Consumers apply IT conditions and flag suppression when executing the result.
    pub fn operation(&self) -> Option<Operation> {
        match self.encoding {
            Encoding::Narrow(bytes) => {
                let op = u16::from_le_bytes(bytes);
                narrow::operation(op, self.pc())
                    .or_else(|| control::narrow(op, self.pc()))
                    .or_else(|| transfer::decode(op, None).map(Operation::Access))
            }
            Encoding::Wide([a, b, c, d]) => {
                let first = u16::from_le_bytes([a, b]);
                let second = u16::from_le_bytes([c, d]);
                wide::operation(first, second, self.pc())
                    .or_else(|| control::wide(first, second))
                    .or_else(|| transfer::decode(first, Some(second)).map(Operation::Access))
                    .or_else(|| float::decode(first, second).map(Operation::Float))
            }
        }
    }

    /// Format assembly or a lossless `.inst.n` or `.inst.w` directive.
    ///
    /// PC-relative targets use 32-bit address arithmetic. The first halfword
    /// occupies the high 16 bits in a wide directive.
    pub fn assembly(&self) -> String {
        if let Some(operation) = self.operation() {
            return operation.assembly(self.encoding);
        }
        let pc = self.pc();
        match self.encoding {
            Encoding::Narrow(bytes) => {
                let op = u16::from_le_bytes(bytes);
                narrow::other_assembly(op, pc).unwrap_or_else(|| format!(".inst.n 0x{op:04x}"))
            }
            Encoding::Wide([a, b, c, d]) => {
                let first = u16::from_le_bytes([a, b]);
                let second = u16::from_le_bytes([c, d]);
                wide::other_assembly(first, second, pc)
                    .unwrap_or_else(|| format!(".inst.w 0x{first:04x}{second:04x}"))
            }
        }
    }
}

fn reg(index: u16) -> &'static str {
    [
        "r0", "r1", "r2", "r3", "r4", "r5", "r6", "r7", "r8", "r9", "r10", "r11", "r12", "sp",
        "lr", "pc",
    ][usize::from(index)]
}

// Register fields that disallow both SP and PC still admit LR.
fn general_index(index: u16) -> Option<u8> {
    matches!(index, 0..=12 | 14).then_some(index as u8)
}

fn general(index: u16) -> Option<&'static str> {
    general_index(index).map(|i| reg(u16::from(i)))
}

fn registers(mask: u16) -> String {
    let names: Vec<_> = (0..16).filter(|i| mask & (1 << i) != 0).map(reg).collect();
    format!("{{{}}}", names.join(", "))
}

fn hint(index: u16) -> Option<&'static str> {
    ["nop", "yield", "wfe", "wfi", "sev"]
        .get(usize::from(index))
        .copied()
}

fn memory(base: u16, offset: i32) -> String {
    let base = reg(base);
    if offset == 0 {
        format!("[{base}]")
    } else {
        format!("[{base}, #{offset}]")
    }
}

fn target(pc: u32, displacement: u32, bits: u32) -> u32 {
    let signed = ((displacement << (32 - bits)) as i32) >> (32 - bits);
    pc.wrapping_add_signed(signed)
}
