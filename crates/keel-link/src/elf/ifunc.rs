//! Static x86-64 indirect functions. Startup resolves each writable slot
//! before the first call. Calls and function pointers share its PLT entry.
use super::{Placed, Section, Unit, put64, selected};
use crate::Result;
use object::elf;
use std::collections::BTreeMap;

pub(super) const START: &str = "__rela_iplt_start";
pub(super) const END: &str = "__rela_iplt_end";

pub(super) struct Plan {
    entries: BTreeMap<(usize, usize), u64>,
    plt: usize,
    got: usize,
    rela: usize,
    ibt: bool,
}

impl Plan {
    pub fn prepare(
        sections: &mut Vec<Section>,
        units: &[Unit],
        selected: &selected::Index<'_>,
        ibt: bool,
    ) -> Result<Option<Self>> {
        let mut entries = BTreeMap::new();
        let mut start = false;
        let mut end = false;
        for (ui, unit) in units.iter().enumerate() {
            for r in &unit.relocs {
                let target = selected.get(ui, r.symbol)?;
                let symbol = target.definition;
                if symbol.global() && symbol.section == object::SymbolSection::Undefined {
                    start |= symbol.name == START;
                    end |= symbol.name == END;
                }
                if !symbol.ifunc() {
                    continue;
                }
                // Unwind addresses describe the original code. Rebinding
                // them to a stub would give its bytes the resolver's range.
                if matches!(sections[r.section].name.as_str(), ".eh_frame" | ".sframe") {
                    return Err(format!(
                        "unsupported IFUNC reference in {}",
                        sections[r.section].name
                    )
                    .into());
                }
                if !matches!(
                    r.kind,
                    elf::R_X86_64_64
                        | elf::R_X86_64_32
                        | elf::R_X86_64_32S
                        | elf::R_X86_64_PC32
                        | elf::R_X86_64_PC64
                        | elf::R_X86_64_PLT32
                        | elf::R_X86_64_GOTPCREL
                        | elf::R_X86_64_GOTPCRELX
                        | elf::R_X86_64_REX_GOTPCRELX
                ) {
                    return Err(format!(
                        "unsupported relocation {} against IFUNC `{}`",
                        r.kind, symbol.name
                    )
                    .into());
                }
                let index = entries.len() as u64;
                entries.entry(target.key).or_insert(index);
            }
        }
        if entries.is_empty() {
            return Ok(None);
        }
        if !start || !end {
            return Err(
                format!("static IFUNC requires startup references to {START} and {END}").into(),
            );
        }
        let mut add = |name: &str, kind, flags, stride| -> Result<usize> {
            if sections.iter().any(|s| s.name == name) {
                return Err(
                    format!("input section {name} conflicts with static IFUNC layout").into(),
                );
            }
            let index = sections.len();
            sections.push(Section {
                name: name.into(),
                kind,
                flags,
                align: 8,
                size: super::end(0, entries.len() as u64 * stride)?,
                merge: None,
                bss: false,
                data: Default::default(),
                offset: 0,
                file_offset: 0,
            });
            Ok(index)
        };
        Ok(Some(Self {
            plt: add(".plt", elf::SHT_PROGBITS, 6, super::x86_stub_size(ibt))?,
            got: add(".got.plt", elf::SHT_PROGBITS, 3, 8)?,
            rela: add(
                ".rela.plt",
                elf::SHT_RELA,
                u64::from(elf::SHF_ALLOC | elf::SHF_INFO_LINK),
                24,
            )?,
            entries,
            ibt,
        }))
    }

    pub fn stub(&self, sections: &[Section], key: (usize, usize)) -> Result<u64> {
        let index = self.entries.get(&key).ok_or("missing static IFUNC entry")?;
        Ok(sections[self.plt].offset + index * super::x86_stub_size(self.ibt))
    }

    pub fn emit(&self, placed: &Placed<'_>, bytes: &mut [u8]) -> Result<()> {
        let sections = placed.sections;
        for (&(ui, si), &index) in &self.entries {
            let resolver = placed.definition_address(ui, &placed.units[ui].symbols[&si])?;
            let slot = placed.base + sections[self.got].offset + index * 8;
            let at = (sections[self.rela].file_offset + index * 24) as usize;
            put64(bytes, at, slot);
            put64(bytes, at + 8, u64::from(elf::R_X86_64_IRELATIVE));
            put64(bytes, at + 16, resolver);
            let stride = super::x86_stub_size(self.ibt);
            let stub_file = (sections[self.plt].file_offset + index * stride) as usize;
            let stub_vaddr = placed.base + sections[self.plt].offset + index * stride;
            super::x86_stub(bytes, stub_file, stub_vaddr, slot, self.ibt)?;
        }
        Ok(())
    }

    pub fn section_header(
        &self,
        index: usize,
        headers: &super::Headers,
    ) -> Option<(u32, u32, u32, u64)> {
        if index == self.rela {
            Some((elf::SHT_RELA, 0, headers.of[self.got] as u32, 24))
        } else if index == self.got {
            Some((elf::SHT_PROGBITS, 0, 0, 8))
        } else {
            None
        }
    }
}
