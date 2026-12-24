//! Indirect functions defined in the image. Static startup code or the loader
//! resolves each writable slot before the first call. Calls and function
//! pointers share its PLT entry.
use super::{Placed, Section, Unit, dynamic, put64, selected};
use crate::Result;
use object::elf;
use std::collections::BTreeMap;

pub(super) const START: &str = "__rela_iplt_start";
pub(super) const END: &str = "__rela_iplt_end";

pub(super) struct Plan {
    entries: BTreeMap<(usize, usize), u64>,
    pub plt: usize,
    got: usize,
    /// The `IRELATIVE` records static startup code walks. In dynamic output
    /// the loader finds them at the end of `.rela.dyn`.
    rela: Option<usize>,
    arm: bool,
    ibt: bool,
}

impl Plan {
    pub fn prepare(
        sections: &mut Vec<Section>,
        units: &[Unit],
        selected: &selected::Index<'_>,
        arm: bool,
        ibt: bool,
        dynamic: bool,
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
                // A preemptible definition binds through its import slot.
                if !symbol.ifunc() || target.import.is_some() {
                    continue;
                }
                // Unwind addresses describe the original code. Rebinding
                // them to a stub would give its bytes the resolver's range.
                if matches!(&*sections[r.section].name, ".eh_frame" | ".sframe") {
                    return Err(format!(
                        "unsupported IFUNC reference in {}",
                        sections[r.section].name
                    )
                    .into());
                }
                let supported = if arm {
                    super::aarch64::got(r.kind)
                        || matches!(r.kind, 257 | 258 | 260 | 261 | 274 | 275 | 277 | 282 | 283)
                } else {
                    matches!(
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
                    )
                };
                if !supported {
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
        if !dynamic && (!start || !end) {
            return Err(
                format!("static IFUNC requires startup references to {START} and {END}").into(),
            );
        }
        let mut add = |name: &'static str, kind, flags, stride| -> Result<usize> {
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
        // The import stubs of dynamic output already use the name `.plt`.
        Ok(Some(Self {
            plt: add(
                if dynamic { ".iplt" } else { ".plt" },
                elf::SHT_PROGBITS,
                6,
                stub_size(arm, ibt),
            )?,
            got: add(".got.plt", elf::SHT_PROGBITS, 3, 8)?,
            rela: (!dynamic)
                .then(|| {
                    add(
                        ".rela.plt",
                        elf::SHT_RELA,
                        u64::from(elf::SHF_ALLOC | elf::SHF_INFO_LINK),
                        24,
                    )
                })
                .transpose()?,
            entries,
            arm,
            ibt,
        }))
    }

    /// The number of `IRELATIVE` records in `.rela.dyn`.
    pub fn relocation_count(&self) -> usize {
        if self.rela.is_some() {
            0
        } else {
            self.entries.len()
        }
    }

    pub fn stub(&self, sections: &[Section], key: (usize, usize)) -> Result<u64> {
        let index = self.entries.get(&key).ok_or("missing IFUNC entry")?;
        Ok(sections[self.plt].offset + index * stub_size(self.arm, self.ibt))
    }

    pub fn contains(&self, key: (usize, usize)) -> bool {
        self.entries.contains_key(&key)
    }

    /// Writes the stubs and the static `IRELATIVE` records. Returns the
    /// records that belong in `.rela.dyn`.
    pub fn emit(
        &self,
        placed: &Placed<'_>,
        bytes: &mut [u8],
    ) -> Result<Vec<super::DynamicRelocation>> {
        let sections = placed.sections;
        let kind = if self.arm {
            elf::R_AARCH64_IRELATIVE
        } else {
            elf::R_X86_64_IRELATIVE
        };
        let mut relocations = Vec::new();
        for (&(ui, si), &index) in &self.entries {
            let resolver = placed.definition_address(ui, &placed.units[ui].symbols[&si])?;
            let slot = placed.base + sections[self.got].offset + index * 8;
            if let Some(rela) = self.rela {
                let at = (sections[rela].file_offset + index * 24) as usize;
                put64(bytes, at, slot);
                put64(bytes, at + 8, u64::from(kind));
                put64(bytes, at + 16, resolver);
            } else {
                relocations.push((slot, 0, kind, resolver as i64));
            }
            let stride = stub_size(self.arm, self.ibt);
            let stub_file = (sections[self.plt].file_offset + index * stride) as usize;
            let stub_vaddr = placed.base + sections[self.plt].offset + index * stride;
            if self.arm {
                dynamic::aarch64_stub(bytes, stub_file, stub_vaddr, slot)?;
            } else {
                super::x86_stub(bytes, stub_file, stub_vaddr, slot, self.ibt)?;
            }
        }
        Ok(relocations)
    }

    pub fn section_header(
        &self,
        index: usize,
        headers: &super::Headers,
    ) -> Option<(u32, u32, u32, u64)> {
        if Some(index) == self.rela {
            Some((elf::SHT_RELA, 0, headers.of[self.got] as u32, 24))
        } else if index == self.got {
            Some((elf::SHT_PROGBITS, 0, 0, 8))
        } else {
            None
        }
    }
}

fn stub_size(arm: bool, ibt: bool) -> u64 {
    if arm { 16 } else { super::x86_stub_size(ibt) }
}
