//! ELF64 RELA formulas and out-of-range branch stubs.
use super::{Target, Tls};
use object::elf::*;

pub(super) const MACHINE: keel_link::elf::Machine = keel_link::elf::Machine::X86_64;
pub(super) const RECORD: usize = 32;
const _: () = assert!(size_of::<Tls>() <= RECORD);

fn write<const N: usize>(field: &mut [u8], value: [u8; N]) -> Result<(), String> {
    field
        .get_mut(..N)
        .ok_or("relocation exceeds section")?
        .copy_from_slice(&value);
    Ok(())
}

pub(super) fn relocate(
    field: &mut [u8],
    place: usize,
    kind: u32,
    addend: i64,
    target: &Target,
    record: &mut [u8; RECORD],
    frame: bool,
) -> Result<(), String> {
    let aux = record.as_ptr() as usize;
    let s = if frame { target.body } else { target.address };
    let value = i128::from(s) + i128::from(addend);
    let relative = |address: usize| address as i128 + i128::from(addend) - place as i128;
    let result = match kind {
        R_X86_64_NONE => return Ok(()),
        R_X86_64_64 => return write(field, (value as u64).to_le_bytes()),
        R_X86_64_PC64 => return write(field, (relative(s as usize) as i64).to_le_bytes()),
        R_X86_64_32 => {
            return write(
                field,
                u32::try_from(value)
                    .map_err(|_| "unsigned ELF relocation overflow")?
                    .to_le_bytes(),
            );
        }
        R_X86_64_32S => value,
        R_X86_64_PC32 => relative(s as usize),
        R_X86_64_PLT32 => {
            let direct = relative(s as usize);
            if i32::try_from(direct).is_ok() {
                direct
            } else {
                // jmp qword ptr [rip+2], followed by the absolute destination.
                record[..6].copy_from_slice(&[0xff, 0x25, 2, 0, 0, 0]);
                record[8..16].copy_from_slice(&s.to_le_bytes());
                relative(aux)
            }
        }
        R_X86_64_GOTPCREL | R_X86_64_GOTPCRELX | R_X86_64_REX_GOTPCRELX => {
            record[..8].copy_from_slice(&s.to_le_bytes());
            relative(target.slot.map_or(aux, |slot| slot as usize))
        }
        R_X86_64_TLSGD | R_X86_64_TLSLD => {
            let mut tls = target.tls.ok_or("missing JIT TLS template")?;
            if kind == R_X86_64_TLSLD {
                tls.offset = 0;
            }
            // SAFETY: each auxiliary record is aligned and large enough for Tls.
            unsafe { record.as_mut_ptr().cast::<Tls>().write(tls) };
            relative(aux)
        }
        R_X86_64_DTPOFF32 => {
            target.tls.ok_or("missing TLS offset")?.offset as i128 + i128::from(addend)
        }
        _ => return Err(format!("unsupported x86-64 ELF relocation {kind}")),
    };
    write(
        field,
        i32::try_from(result)
            .map_err(|_| format!("ELF relocation {kind} out of range"))?
            .to_le_bytes(),
    )
}
