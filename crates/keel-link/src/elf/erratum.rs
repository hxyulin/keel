//! Cortex-A53 erratum 843419: an `adrp` in the last two words of a 4 KiB page
//! can produce a wrong address for a load or store three or four instructions
//! on. As LLD does, the affected load or store moves to a patch section at the
//! end of the code, and a branch there and back takes its place.
use super::{Section, Unit, align, put32};
use crate::Result;

const PATCH_SIZE: u64 = 8;

/// The patch section and the affected loads and stores, as output sections
/// and offsets.
pub(super) struct Plan {
    section: usize,
    sites: Vec<(usize, u64)>,
}

impl Plan {
    pub fn new(sections: &mut Vec<Section>) -> Self {
        let section = sections.len();
        sections.push(Section {
            merge: None,
            name: ".text_843419".into(),
            flags: 6,
            kind: object::elf::SHT_PROGBITS,
            align: 4,
            size: 0,
            bss: false,
            data: Vec::new().into(),
            offset: 0,
            file_offset: 0,
        });
        Self {
            section,
            sites: Vec::new(),
        }
    }

    /// Finds the affected instructions of the current layout. Returns whether
    /// the patch section grew, which requires another layout.
    pub fn scan(&mut self, sections: &mut [Section], units: &[Unit]) -> Result<bool> {
        self.sites.clear();
        for unit in units {
            for r in unit.relocs.iter().filter(|r| page_relocation(r.kind)) {
                let section = &sections[r.section];
                if section.flags & u64::from(object::elf::SHF_EXECINSTR) == 0
                    || (section.offset + r.offset) & 0xfff < 0xff8
                {
                    continue;
                }
                if let Some(at) = affected(&section.data, r.offset as usize) {
                    self.sites.push((r.section, at as u64));
                }
            }
        }
        let size = align(self.sites.len() as u64 * PATCH_SIZE, 4)?;
        let patches = &mut sections[self.section];
        if size <= patches.size {
            return Ok(false);
        }
        patches.size = size;
        patches.data = vec![0; size as usize].into();
        Ok(true)
    }

    /// Moves the affected instructions, whose own relocations are applied.
    pub fn emit(&self, sections: &[Section], bytes: &mut [u8]) -> Result<()> {
        let patches = &sections[self.section];
        for (index, &(section, at)) in self.sites.iter().enumerate() {
            let step = index as u64 * PATCH_SIZE;
            let (site, patch) = (sections[section].offset + at, patches.offset + step);
            let site_file = (sections[section].file_offset + at) as usize;
            let patch_file = (patches.file_offset + step) as usize;
            bytes.copy_within(site_file..site_file + 4, patch_file);
            put32(bytes, site_file, branch(site, patch)?);
            put32(bytes, patch_file + 4, branch(patch + 4, site + 4)?);
        }
        Ok(())
    }
}

/// Relocations that an `adrp` carries.
fn page_relocation(kind: u32) -> bool {
    use object::elf::*;
    matches!(
        kind,
        R_AARCH64_ADR_PREL_PG_HI21
            | R_AARCH64_ADR_PREL_PG_HI21_NC
            | R_AARCH64_ADR_GOT_PAGE
            | R_AARCH64_TLSGD_ADR_PAGE21
            | R_AARCH64_TLSLD_ADR_PAGE21
            | R_AARCH64_TLSIE_ADR_GOTTPREL_PAGE21
            | R_AARCH64_TLSDESC_ADR_PAGE21
    )
}

/// The offset of the load or store that the `adrp` at `start` affects. The
/// sequence is `adrp xN`, any load or store, at most one instruction that is
/// not a branch, then a load or store with an unsigned offset from `xN`.
/// Accepting more second instructions than the erratum needs is harmless.
fn affected(code: &[u8], start: usize) -> Option<usize> {
    let word = |i: usize| {
        let bytes = code.get(start + i * 4..start + i * 4 + 4)?;
        Some(u32::from_le_bytes(bytes.try_into().unwrap()))
    };
    let first = word(0)?;
    if first & 0x9f00_0000 != 0x9000_0000 || word(1)? & 0x0a00_0000 != 0x0800_0000 {
        return None;
    }
    let uses_page = |w: u32| w & 0x3b00_0000 == 0x3900_0000 && (w >> 5) & 0x1f == first & 0x1f;
    let third = word(2)?;
    if uses_page(third) {
        return Some(start + 8);
    }
    (!ends_sequence(third) && uses_page(word(3)?)).then_some(start + 12)
}

/// Branches, `brk` and `udf`: what follows them need not be code.
fn ends_sequence(word: u32) -> bool {
    word & 0xfe00_0000 == 0x5400_0000
        || word & 0xfe00_0000 == 0xd600_0000
        || matches!(word & 0x7c00_0000, 0x1400_0000 | 0x3400_0000)
        || word & 0xffe0_0000 == 0xd420_0000
        || word >> 16 == 0
}

fn branch(from: u64, to: u64) -> Result<u32> {
    let distance = to as i64 - from as i64;
    if !(-(1 << 27)..1 << 27).contains(&distance) {
        return Err("Cortex-A53 erratum patch is out of branch range".into());
    }
    Ok(0x1400_0000 | (distance >> 2) as u32 & 0x03ff_ffff)
}
