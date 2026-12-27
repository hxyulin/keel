//! Arm EABI5 ELF32 symbols, aligned sections and implicit-addend relocations.

use super::{Area, Assembly, BranchKind, Error, Label, Reference, identifier, magnitude, number};
use object::write::{Object, Relocation, StandardSection, Symbol, SymbolSection};
use object::{
    Architecture, BinaryFormat, Endianness, FileFlags, RelocationFlags, SymbolFlags, SymbolKind,
    SymbolScope, elf,
};
use std::collections::BTreeMap;

// Bound expansion even for directives with a tiny source representation.
const MAX_DATA_BYTES: usize = 16 * 1024 * 1024;

// AAELF32 REL stores an ABS32 addend in the word at the relocation site.
fn abs32(value: &str, line: usize) -> Result<(&str, u32), Error> {
    let Some(index) = value.find(['+', '-']) else {
        return Ok((value, 0));
    };
    let (name, suffix) = value.split_at(index);
    let negative = suffix.starts_with('-');
    let n = magnitude(
        suffix[1..].trim_start(),
        i32::MAX as u32 + u32::from(negative),
        line,
    )?;
    Ok((name.trim_end(), if negative { n.wrapping_neg() } else { n }))
}

impl Label {
    fn set_kind(&mut self, kind: SymbolKind, line: usize) -> Result<(), Error> {
        if self.kind.is_some_and(|old| old != kind)
            || self
                .location
                .is_some_and(|(area, _)| (area == Area::Text) != (kind == SymbolKind::Text))
        {
            return Err(Error::new(
                line,
                "symbol type conflicts with its definition",
            ));
        }
        self.kind = Some(kind);
        Ok(())
    }
}

impl<'a> Assembly<'a> {
    fn offset(&self, line: usize) -> Result<u32, Error> {
        let length = match self.area {
            Area::Text => self.text.len(),
            Area::Data => self.data.len(),
            Area::Bss => return Ok(self.bss),
        };
        u32::try_from(length).map_err(|_| Error::new(line, "section exceeds ELF32"))
    }

    pub(super) fn define(&mut self, name: &'a str, line: usize) -> Result<(), Error> {
        let offset = self.offset(line)?;
        let label = self.symbols.entry(identifier(name, line)?).or_default();
        if label.location.replace((self.area, offset)).is_some() {
            return Err(Error::new(line, format!("duplicate label `{name}`")));
        }
        if self.thumb_func.take().is_some() {
            label.set_kind(SymbolKind::Text, line)?;
        } else if let Some(kind) = label.kind {
            label.set_kind(kind, line)?;
        }
        Ok(())
    }

    pub(super) fn reference(
        &mut self,
        name: &'a str,
        r_type: u32,
        line: usize,
    ) -> Result<(), Error> {
        let name = identifier(name, line)?;
        self.symbols.entry(name).or_default();
        self.references.push(Reference {
            area: self.area,
            offset: self.offset(line)?,
            name,
            r_type,
        });
        Ok(())
    }

    fn pad(&mut self, count: u32, line: usize) -> Result<(), Error> {
        let end = self
            .offset(line)?
            .checked_add(count)
            .ok_or_else(|| Error::new(line, "section exceeds ELF32"))?;
        match self.area {
            Area::Text => {
                while self.text.len() < end as usize {
                    self.halfword(0xbf00);
                }
            }
            Area::Data => {
                if end as usize > MAX_DATA_BYTES {
                    return Err(Error::new(line, "expanded .data exceeds 16 MiB"));
                }
                self.data.resize(end as usize, 0);
            }
            Area::Bss => self.bss = end,
        }
        Ok(())
    }

    pub(super) fn directive(
        &mut self,
        op: &str,
        args: &[&'a str],
        line: usize,
    ) -> Result<(), Error> {
        match (op, args) {
            (".text", [""]) => self.area = Area::Text,
            (".thumb", [""]) => {}
            (".eabi_attribute", ["28", "1"]) => self.vfp_args = true,
            (".syntax", [mode]) if mode.eq_ignore_ascii_case("unified") => {}
            (".data" | ".bss", [""]) if self.thumb_func.is_none() => {
                self.area = if op == ".data" { Area::Data } else { Area::Bss };
            }
            (".globl" | ".global", names) => {
                for name in names {
                    self.symbols
                        .entry(identifier(name, line)?)
                        .or_default()
                        .global = true;
                }
            }
            (".type", [name, kind @ ("%function" | "%object")]) => {
                let kind = if *kind == "%function" {
                    SymbolKind::Text
                } else {
                    SymbolKind::Data
                };
                self.symbols
                    .entry(identifier(name, line)?)
                    .or_default()
                    .set_kind(kind, line)?;
            }
            (".thumb_func", [""]) if self.area == Area::Text && self.thumb_func.is_none() => {
                self.thumb_func = Some(line)
            }
            (".p2align" | ".balign", [arg]) => {
                let align = if op == ".p2align" {
                    1 << number(arg, 16, line)?
                } else {
                    number(arg, 65536, line)?
                };
                if !align.is_power_of_two() {
                    return Err(Error::new(line, "expected power-of-two alignment"));
                }
                let current = &mut self.align[self.area as usize];
                *current = (*current).max(align);
                self.pad(self.offset(line)?.wrapping_neg() & (align - 1), line)?;
            }
            (".zero" | ".space", [arg]) if self.area != Area::Text => {
                self.pad(number(arg, u32::MAX, line)?, line)?
            }
            (".word" | ".byte", values) if self.area == Area::Data => {
                let width = if op == ".word" { 4 } else { 1 };
                if values.len() > (MAX_DATA_BYTES - self.data.len()) / width {
                    return Err(Error::new(line, "expanded .data exceeds 16 MiB"));
                }
                let max = if width == 4 { u32::MAX } else { 255 };
                for value in values {
                    let bits = if let Some(mag) = value.strip_prefix('-') {
                        magnitude(mag, (max >> 1) + 1, line)?.wrapping_neg()
                    } else if width == 4
                        && value.starts_with(|c: char| {
                            c.is_ascii_alphabetic() || matches!(c, '_' | '.')
                        })
                    {
                        if !self.data.len().is_multiple_of(4) {
                            return Err(Error::new(
                                line,
                                "a relocated word must be four-byte aligned",
                            ));
                        }
                        self.align[Area::Data as usize] = self.align[Area::Data as usize].max(4);
                        let (name, addend) = abs32(value, line)?;
                        self.reference(name, elf::R_ARM_ABS32, line)?;
                        addend
                    } else {
                        number(value, max, line)?
                    };
                    self.data.extend_from_slice(&bits.to_le_bytes()[..width]);
                }
            }
            _ => {
                return Err(Error::new(
                    line,
                    format!("invalid or unsupported Thumb directive `{op}`"),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn finish(mut self) -> Result<Vec<u8>, Error> {
        self.it.finish()?;
        if let Some(line) = self.thumb_func {
            return Err(Error::new(line, "missing label after .thumb_func"));
        }
        for branch in self.branches {
            let label = self.symbols.entry(branch.target).or_default();
            let delta = match label.location {
                Some((Area::Text, target)) => i64::from(target) - branch.offset as i64 - 4,
                Some(_) => return Err(Error::new(branch.line, "branch target must be in .text")),
                None if matches!(branch.kind, BranchKind::Call) => {
                    if label.kind == Some(SymbolKind::Data) {
                        return Err(Error::new(branch.line, "call target is an object"));
                    }
                    self.references.push(Reference {
                        area: Area::Text,
                        offset: branch.offset as u32,
                        name: branch.target,
                        r_type: elf::R_ARM_THM_PC22,
                    });
                    // AAELF32, Addends and PC-bias compensation. REL carries -4 in the BL.
                    -4
                }
                None => {
                    return Err(Error::new(
                        branch.line,
                        format!("undefined branch label `{}`", branch.target),
                    ));
                }
            };
            branch.patch(&mut self.text[branch.offset..], delta)?;
        }
        let mut object = Object::new(BinaryFormat::Elf, Architecture::Arm, Endianness::Little);
        object.flags = FileFlags::Elf {
            os_abi: elf::ELFOSABI_NONE,
            abi_version: 0,
            e_flags: elf::EF_ARM_EABI_VER5,
        };
        if self.vfp_args {
            // Addenda32 §2.2. Tag_File in the aeabi vendor subsection.
            // Tag_CPU_arch=v7E-M, profile=M, Thumb-2, FPv5-D16, VFP arguments.
            // Omitting CPU_arch implies pre-v4 and conflicts with GCC Cortex-M7 objects.
            // Both little-endian lengths include their own headers.
            let section = object.add_section(
                Vec::new(),
                b".ARM.attributes".to_vec(),
                object::SectionKind::Elf(elf::SHT_ARM_ATTRIBUTES),
            );
            object.set_section_data(
                section,
                &b"A\x19\0\0\0aeabi\0\x01\x0f\0\0\0\x06\x0d\x07M\x09\x02\x0a\x08\x1c\x01"[..],
                1,
            );
        }
        let [text_align, data_align, bss_align] = self.align;
        if !self.text.is_empty() {
            self.symbols.insert(
                "$t",
                Label {
                    location: Some((Area::Text, 0)),
                    ..Label::default()
                },
            );
        }
        if !self.text.is_empty() || text_align != 0 {
            let section = object.section_id(StandardSection::Text);
            object.set_section_data(section, self.text, u64::from(text_align.max(2)));
        }
        if !self.data.is_empty() || data_align != 0 {
            let section = object.section_id(StandardSection::Data);
            object.set_section_data(section, self.data, u64::from(data_align.max(1)));
        }
        if self.bss > 0 || bss_align != 0 {
            let section = object.section_id(StandardSection::UninitializedData);
            object.append_section_bss(section, self.bss.into(), u64::from(bss_align.max(1)));
        }
        let mut ids = BTreeMap::new();
        for (name, label) in self.symbols {
            let (section, kind, value) = match label.location {
                Some((area, offset)) => {
                    let kind = match area {
                        Area::Text if label.global || label.kind == Some(SymbolKind::Text) => {
                            SymbolKind::Text
                        }
                        Area::Text => SymbolKind::Label,
                        Area::Data | Area::Bss => SymbolKind::Data,
                    };
                    let section = object.section_id(area.section());
                    (
                        SymbolSection::Section(section),
                        kind,
                        offset | u32::from(kind == SymbolKind::Text),
                    )
                }
                None => (
                    SymbolSection::Undefined,
                    label.kind.unwrap_or(SymbolKind::Unknown),
                    0,
                ),
            };
            let id = object.add_symbol(Symbol {
                name: name.as_bytes().to_vec(),
                value: value.into(),
                size: 0,
                kind,
                scope: if label.global || label.location.is_none() {
                    SymbolScope::Dynamic
                } else {
                    SymbolScope::Compilation
                },
                weak: false,
                section,
                // The object writer otherwise emits STT_NOTYPE for every import.
                flags: if label.location.is_none() {
                    let ty = match kind {
                        SymbolKind::Text => elf::STT_FUNC,
                        SymbolKind::Data => elf::STT_OBJECT,
                        _ => elf::STT_NOTYPE,
                    };
                    SymbolFlags::Elf {
                        st_info: (elf::STB_GLOBAL << 4) | ty,
                        st_other: elf::STV_DEFAULT,
                    }
                } else {
                    SymbolFlags::None
                },
            });
            ids.insert(name, id);
        }
        self.references.sort_by_key(|r| r.offset);
        for r in self.references {
            let symbol = *ids
                .get(r.name)
                .ok_or_else(|| Error::new(0, format!("missing symbol `{}`", r.name)))?;
            let section = object.section_id(r.area.section());
            object
                .add_relocation(
                    section,
                    Relocation {
                        offset: r.offset.into(),
                        symbol,
                        addend: 0,
                        flags: RelocationFlags::Elf { r_type: r.r_type },
                    },
                )
                .map_err(|err| Error::new(0, err.to_string()))?;
        }
        object.write().map_err(|err| Error::new(0, err.to_string()))
    }
}

impl Area {
    fn section(self) -> StandardSection {
        match self {
            Self::Text => StandardSection::Text,
            Self::Data => StandardSection::Data,
            Self::Bss => StandardSection::UninitializedData,
        }
    }
}
