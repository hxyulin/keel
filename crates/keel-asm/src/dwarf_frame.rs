//! DWARF call-frame instructions independent of the object format.
use keel_util::leb128;

pub(crate) enum Target {
    Aarch64MachO,
    Aarch64Elf,
    X86Elf,
}

/// Append a CIE and return the slot for its optional personality relocation.
pub(crate) fn append_cie(
    bytes: &mut Vec<u8>,
    target: Target,
    personality: bool,
    lsda: bool,
) -> Option<usize> {
    let (return_register, cfa, address_encoding, alignment) = match target {
        Target::Aarch64MachO => (30, Rule::Cfa(31, 0), 0x10, 4),
        Target::Aarch64Elf => (30, Rule::Cfa(31, 0), 0x1b, 8),
        Target::X86Elf => (16, Rule::Cfa(7, 8), 0x1b, 8),
    };
    let start = bytes.len();
    bytes.extend([0; 8]);
    bytes.extend([1, b'z']);
    if personality {
        bytes.push(b'P');
    }
    if lsda {
        bytes.push(b'L');
    }
    bytes.extend([b'R', 0, 1, 0x78, return_register]);
    bytes.push(1 + u8::from(lsda) + if personality { 5 } else { 0 });
    let personality_slot = personality.then(|| {
        bytes.push(0x9b); // Indirect PC-relative signed 32-bit pointer.
        let slot = bytes.len();
        bytes.extend([0; 4]);
        slot
    });
    if lsda {
        bytes.push(address_encoding);
    }
    bytes.push(address_encoding);
    cfa.emit(bytes);
    if matches!(target, Target::X86Elf) {
        Rule::Save(16, 1).emit(bytes);
    }
    bytes.resize(bytes.len().next_multiple_of(alignment), 0);
    let len = (bytes.len() - start - 4) as u32;
    bytes[start..start + 4].copy_from_slice(&len.to_le_bytes());
    personality_slot
}

#[derive(Clone, Copy)]
pub(crate) enum Rule {
    CfaOffset(u128),
    CfaRegister(u8),
    Cfa(u8, u128),
    Save(u8, u128),
    Restore(u8),
    Undefined(u8),
    SameValue(u8),
}

impl Rule {
    pub(crate) fn emit(self, out: &mut impl Extend<u8>) {
        match self {
            Self::CfaOffset(offset) => {
                out.extend([0x0e]);
                leb128::unsigned(out, offset);
            }
            Self::CfaRegister(register) => register_operand(out, 0x0d, register),
            Self::Cfa(register, offset) => {
                register_operand(out, 0x0c, register);
                leb128::unsigned(out, offset);
            }
            Self::Save(register, factored_offset) => {
                register_rule(out, register, 0x80, 0x05);
                leb128::unsigned(out, factored_offset);
            }
            Self::Restore(register) => register_rule(out, register, 0xc0, 0x06),
            Self::Undefined(register) => register_operand(out, 0x07, register),
            Self::SameValue(register) => register_operand(out, 0x08, register),
        }
    }
}

fn register_operand(out: &mut impl Extend<u8>, opcode: u8, register: u8) {
    out.extend([opcode]);
    leb128::unsigned(out, register.into());
}

fn register_rule(out: &mut impl Extend<u8>, register: u8, primary: u8, extended: u8) {
    if register < 64 {
        out.extend([primary | register]);
    } else {
        register_operand(out, extended, register);
    }
}

/// With code alignment one, the CFI advance operand is a byte delta.
pub(crate) fn advance(delta: u64, out: &mut Vec<u8>) -> Result<(), &'static str> {
    let delta = u32::try_from(delta).map_err(|_| "CFI address advance exceeds 32 bits")?;
    match delta {
        0 => {}
        1..=63 => out.push(0x40 | delta as u8),
        64..=255 => out.extend_from_slice(&[0x02, delta as u8]),
        256..=65535 => {
            out.push(0x03);
            out.extend_from_slice(&(delta as u16).to_le_bytes());
        }
        _ => {
            out.push(0x04);
            out.extend_from_slice(&delta.to_le_bytes());
        }
    }
    Ok(())
}
