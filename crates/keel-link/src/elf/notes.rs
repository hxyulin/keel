//! Bounded Linux and GNU notes. Output has one sorted, unique property note.
use super::{Machine, Section, put32};
use crate::Result;
use object::elf::GNU_PROPERTY_AARCH64_FEATURE_1_AND as ARM_FEATURE_1_AND;
use std::collections::BTreeMap;

const FEATURE_1_AND: u32 = 0xc0000002;
const ISA_1_NEEDED: u32 = 0xc0008002;
const FEATURE_2_USED: u32 = 0xc0010001;
const ISA_1_USED: u32 = 0xc0010002;
pub(super) type Properties = BTreeMap<u32, u32>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Property,
    Abi,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn validate(
    name: &str,
    kind: u32,
    flags: u64,
    alignment: u64,
    entsize: u64,
    link: u32,
    info: u32,
) -> Result<Option<Kind>> {
    if name == ".note.Linux" {
        if kind != object::elf::SHT_NOTE
            || flags != u64::from(object::elf::SHF_ALLOC)
            || alignment != 4
            || entsize != 0
            || link != 0
            || info != 0
        {
            return Err(".note.Linux requires SHT_NOTE, SHF_ALLOC only, alignment 4, and zero entsize/link/info".into());
        }
        // Linux records retain their bytes, symbols and section identity.
        // The caller must validate the payload with linux before retaining it.
        return Ok(None);
    }
    let note = match name {
        ".note.gnu.property" => Kind::Property,
        ".note.ABI-tag" => Kind::Abi,
        _ => {
            if flags & 2 != 0 && (kind == object::elf::SHT_NOTE || name.starts_with(".note.")) {
                return Err(format!("unsupported allocated note {name}").into());
            }
            return Ok(None);
        }
    };
    let expected_alignment = if note == Kind::Property { 8 } else { 4 };
    // The linker consumes property notes and writes its own, so an input note
    // need not be loadable. rustc's `symbols.o` omits SHF_ALLOC.
    let unallocated = note == Kind::Property && flags == 0;
    if kind != object::elf::SHT_NOTE
        || flags != 2 && !unallocated
        || alignment != expected_alignment
        || entsize != 0
        || link != 0
        || info != 0
    {
        return Err(format!(
            "{name} requires SHT_NOTE, no flags except SHF_ALLOC, alignment {expected_alignment}, and zero entsize/link/info"
        ).into());
    }
    Ok(Some(note))
}

fn word(data: &[u8], at: usize) -> Result<u32> {
    let end = at.checked_add(4).ok_or("note offset overflow")?;
    let bytes = data
        .get(at..end)
        .ok_or("truncated note header or payload")?;
    Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
}

/// Validate opaque Linux records without assigning meaning to their types or data.
/// Linux's include/linux/elfnote.h defines 4-byte name/descriptor padding and
/// places no constraints on descriptor contents, including for unknown types.
pub(super) fn linux(data: &[u8]) -> Result<()> {
    let mut at: usize = 0;
    while at < data.len() {
        let header_end = at.checked_add(12).ok_or("Linux note offset overflow")?;
        let header = data
            .get(at..header_end)
            .ok_or("truncated Linux note header")?;
        let namesz = word(header, 0)?;
        let descsz = word(header, 4)? as usize;
        if namesz != 6 {
            return Err(".note.Linux requires owner Linux and namesz=6".into());
        }
        // Linux\0 occupies six bytes plus two padding bytes. Both name and
        // descriptor padding belong to the record and must be present.
        let desc = header_end
            .checked_add(8)
            .ok_or("Linux note offset overflow")?;
        let name = data
            .get(header_end..desc)
            .ok_or("truncated Linux note owner or padding")?;
        if &name[..6] != b"Linux\0" {
            return Err(".note.Linux requires owner Linux and namesz=6".into());
        }
        let padded = descsz
            .checked_add(3)
            .ok_or("Linux note descriptor overflow")?
            & !3;
        let end = desc
            .checked_add(padded)
            .ok_or("Linux note descriptor overflow")?;
        data.get(desc..end)
            .ok_or("truncated Linux note descriptor or padding")?;
        at = end;
    }
    Ok(())
}

pub(super) fn properties(data: &[u8], out: &mut Properties, machine: Machine) -> Result<()> {
    if data.is_empty() {
        return Err("empty .note.gnu.property".into());
    }
    let mut at: usize = 0;
    while at < data.len() {
        let namesz = word(data, at)?;
        let descsz = word(data, at.checked_add(4).ok_or("note offset overflow")?)? as usize;
        let kind = word(data, at.checked_add(8).ok_or("note offset overflow")?)?;
        let desc = at.checked_add(16).ok_or("note offset overflow")?;
        if namesz != 4 || kind != 5 || data.get(at + 12..desc) != Some(b"GNU\0") {
            return Err(".note.gnu.property requires owner GNU, namesz=4 and type=5".into());
        }
        if descsz == 0 || !descsz.is_multiple_of(8) {
            return Err("GNU property descriptor must be nonempty and 8-byte aligned".into());
        }
        let end = desc.checked_add(descsz).ok_or("note descriptor overflow")?;
        let descriptor = data
            .get(desc..end)
            .ok_or("truncated GNU property descriptor or padding")?;
        let mut p: usize = 0;
        while p < descriptor.len() {
            let id = word(descriptor, p)?;
            let size = word(descriptor, p + 4)?;
            let mask = match (machine, id) {
                (Machine::Aarch64, ARM_FEATURE_1_AND) => 7, // BTI, PAC, GCS
                (Machine::X86_64, FEATURE_1_AND) => 3,
                (Machine::X86_64, ISA_1_NEEDED | ISA_1_USED) => 0xf,
                (Machine::X86_64, FEATURE_2_USED) => 0xfff,
                (Machine::X86_64, 0xc0008001) => {
                    return Err("GNU FEATURE_2_NEEDED is unsupported".into());
                }
                _ => return Err(format!("unsupported GNU property {id:#x}").into()),
            };
            if size != 4 {
                return Err(format!("GNU property {id:#x} requires a 4-byte payload").into());
            }
            let value = word(descriptor, p + 8)?;
            if value & !mask != 0 {
                return Err(format!("unsupported bits {value:#x} in GNU property {id:#x}").into());
            }
            // A known u32 property occupies 16 bytes including four padding bytes.
            let next = p.checked_add(16).ok_or("GNU property offset overflow")?;
            if next > descriptor.len() {
                return Err("truncated GNU property padding".into());
            }
            if machine == Machine::Aarch64 && out.contains_key(&id) {
                return Err("duplicate AArch64 GNU feature property".into());
            }
            *out.entry(id).or_default() |= value;
            p = next;
        }
        at = end;
    }
    Ok(())
}

pub(super) fn abi(data: &[u8]) -> Result<()> {
    if data.len() != 32
        || word(data, 0)? != 4
        || word(data, 4)? != 16
        || word(data, 8)? != 1
        || data.get(12..16) != Some(b"GNU\0")
    {
        return Err(".note.ABI-tag requires exactly one 32-byte GNU ABI note".into());
    }
    if word(data, 16)? != 0 {
        return Err(".note.ABI-tag supports only the Linux OS contract".into());
    }
    Ok(())
}

/// Whether every object marks indirect branch tracking, so generated stubs
/// must start with `ENDBR64`.
pub(super) fn ibt(objects: &[Properties]) -> bool {
    merge(objects, false)
        .get(&FEATURE_1_AND)
        .is_some_and(|v| v & 1 != 0)
}

fn merge(objects: &[Properties], generated_code: bool) -> Properties {
    let mut result = Properties::new();
    let Some((first, rest)) = objects.split_first() else {
        return result;
    };
    for id in [FEATURE_1_AND, ARM_FEATURE_1_AND] {
        // The AArch64 PLT and TLSDESC resolver are unmarked contributions.
        if id == ARM_FEATURE_1_AND && generated_code {
            continue;
        }
        let Some(&mask) = first.get(&id) else {
            continue;
        };
        let features = rest
            .iter()
            .fold(mask, |v, p| v & p.get(&id).copied().unwrap_or(0));
        if features != 0 {
            result.insert(id, features);
        }
    }
    let needed = objects
        .iter()
        .fold(0, |v, p| v | p.get(&ISA_1_NEEDED).copied().unwrap_or(0));
    if needed != 0 {
        result.insert(ISA_1_NEEDED, needed);
    }
    for id in [FEATURE_2_USED, ISA_1_USED] {
        if objects.iter().all(|p| p.contains_key(&id)) {
            let mut used = objects.iter().fold(0, |v, p| v | p[&id]);
            // Emitted FEATURE_2_USED always includes basic x86. Only actual
            // synthesized code adds baseline ISA usage to a complete ISA map.
            if id == FEATURE_2_USED || generated_code {
                used |= 1;
            }
            result.insert(id, used);
        }
    }
    result
}

#[derive(Default)]
pub(super) struct Plan {
    pub property: Option<usize>,
    pub abi: Option<usize>,
    linux: Vec<usize>,
    /// The `.note.gnu.build-id` section.
    pub build_id: Option<usize>,
}
impl Plan {
    pub fn prepare(
        &mut self,
        sections: &mut Vec<Section>,
        objects: &[Properties],
        generated_code: bool,
        build_id: &super::BuildId,
    ) -> Result<()> {
        self.linux.clear();
        self.build_id = None;
        let id_size = match build_id {
            super::BuildId::None => 0,
            super::BuildId::Sha1 => 20,
            super::BuildId::Bytes(bytes) => bytes.len(),
        };
        if id_size != 0 {
            let mut data = vec![0; 16 + id_size.next_multiple_of(4)];
            put32(&mut data, 0, 4);
            put32(&mut data, 4, id_size as u32);
            put32(&mut data, 8, object::elf::NT_GNU_BUILD_ID);
            data[12..16].copy_from_slice(b"GNU\0");
            if let super::BuildId::Bytes(bytes) = build_id {
                data[16..16 + id_size].copy_from_slice(bytes);
            }
            self.build_id = Some(sections.len());
            sections.push(Section {
                merge: None,
                name: ".note.gnu.build-id".into(),
                flags: 2,
                kind: 7,
                align: 4,
                size: data.len() as u64,
                bss: false,
                data: data.into(),
                offset: 0,
                file_offset: 0,
            });
        }
        for (i, section) in sections.iter().enumerate() {
            if section.name == ".note.Linux" {
                linux(&section.data)?;
                if section.size != 0 {
                    self.linux.push(i);
                }
            }
        }
        let properties = merge(objects, generated_code);
        if properties.is_empty() {
            return Ok(());
        }
        let mut data = vec![0; 16 + 16 * properties.len()];
        put32(&mut data, 0, 4);
        put32(&mut data, 4, (16 * properties.len()) as u32);
        put32(&mut data, 8, 5);
        data[12..16].copy_from_slice(b"GNU\0");
        for (i, (id, value)) in properties.into_iter().enumerate() {
            put32(&mut data, 16 + 16 * i, id);
            put32(&mut data, 20 + 16 * i, 4);
            put32(&mut data, 24 + 16 * i, value);
        }
        self.property = Some(sections.len());
        sections.push(Section {
            merge: None,
            name: ".note.gnu.property".into(),
            flags: 2,
            kind: 7,
            align: 8,
            size: data.len() as u64,
            bss: false,
            data: data.into(),
            offset: 0,
            file_offset: 0,
        });
        Ok(())
    }
    pub fn header_count(&self) -> usize {
        2 * usize::from(self.property.is_some())
            + usize::from(self.abi.is_some())
            + usize::from(self.build_id.is_some())
            + self.linux.len()
    }
    pub fn headers(&self, sections: &[Section]) -> Vec<(u32, u32, u64, u64, u64, u64)> {
        let mut headers = Vec::new();
        if let Some(i) = self.property {
            let s = &sections[i];
            for kind in [object::elf::PT_GNU_PROPERTY, object::elf::PT_NOTE] {
                headers.push((kind, 4, s.offset, s.size, s.size, 8));
            }
        }
        if let Some(i) = self.abi {
            let s = &sections[i];
            headers.push((object::elf::PT_NOTE, 4, s.offset, s.size, s.size, 4));
        }
        for &i in self.build_id.iter().chain(&self.linux) {
            let s = &sections[i];
            headers.push((object::elf::PT_NOTE, 4, s.offset, s.size, s.size, 4));
        }
        headers
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINUX: &[u8] =
        include_bytes!("../../tests/fixtures/linux-notes/aggregate.note.Linux.bin");

    fn linux_record(kind: u32, descriptor: &[u8]) -> Vec<u8> {
        let mut data = Vec::new();
        for word in [6, descriptor.len() as u32, kind] {
            data.extend_from_slice(&word.to_le_bytes());
        }
        data.extend_from_slice(b"Linux\0\0\0");
        data.extend_from_slice(descriptor);
        data.resize((data.len() + 3) & !3, 0);
        data
    }

    #[test]
    fn linux_aggregate_matches_literal_and_gnu_ld_oracle() {
        let mut literal = linux_record(0x100, &[0]);
        literal.extend(linux_record(0x101, &[0; 4]));
        assert_eq!(LINUX, literal);
        assert_eq!(
            LINUX,
            include_bytes!("../../tests/fixtures/linux-notes/gnu-ld.note.Linux.bin")
        );
        linux(LINUX).unwrap();
    }

    #[test]
    fn linux_unknown_types_descriptors_and_padding_are_opaque() {
        for kind in [0, 0x100, 0x101, u32::MAX] {
            for size in [0, 1, 2, 3, 4, 5, 256, 4097] {
                let mut data = linux_record(kind, &vec![0xff; size]);
                data[18..20].fill(0xa5);
                data[20 + size..].fill(0xa5);
                data.extend(linux_record(kind, &[]));
                linux(&data).unwrap();
            }
        }
        linux(&[]).unwrap();
    }

    #[test]
    fn linux_rejects_incomplete_headers_owners_descriptors_and_padding() {
        for size in 1..LINUX.len() {
            if size != 24 {
                assert!(linux(&LINUX[..size]).is_err(), "truncation at {size}");
            }
        }
        for (offset, value) in [(0, 0), (0, 5), (0, 7), (0, u32::MAX), (4, u32::MAX)] {
            let mut data = LINUX.to_vec();
            put32(&mut data, offset, value);
            assert!(linux(&data).is_err(), "offset {offset}, value {value}");
        }
        for offset in 12..18 {
            let mut data = LINUX.to_vec();
            data[offset] ^= 0xff;
            assert!(linux(&data).is_err(), "owner byte {offset}");
        }
        let mut data = LINUX.to_vec();
        data.push(0);
        assert!(linux(&data).is_err(), "trailing partial record");
    }

    #[test]
    fn linux_section_fields_are_validated_without_consuming_the_section() {
        assert!(validate(".note.Linux", 7, 2, 4, 0, 0, 0).unwrap().is_none());
        for fields in [
            (1, 2, 4, 0, 0, 0),
            (7, 0, 4, 0, 0, 0),
            (7, 3, 4, 0, 0, 0),
            (7, 6, 4, 0, 0, 0),
            (7, 2, 1, 0, 0, 0),
            (7, 2, 8, 0, 0, 0),
            (7, 2, 4, 1, 0, 0),
            (7, 2, 4, 0, 1, 0),
            (7, 2, 4, 0, 0, 1),
        ] {
            let (kind, flags, alignment, entsize, link, info) = fields;
            assert!(
                validate(".note.Linux", kind, flags, alignment, entsize, link, info).is_err(),
                "fields {fields:?}"
            );
        }
        assert!(validate(".note.other", 7, 2, 4, 0, 0, 0).is_err());
        assert!(validate(".note.gnu.property", 7, 2, 4, 0, 0, 0).is_err());
    }

    fn linux_section(data: &[u8], offset: u64) -> Section<'static> {
        Section {
            merge: None,
            name: ".note.Linux".into(),
            flags: 2,
            kind: 7,
            align: 4,
            size: data.len() as u64,
            bss: false,
            data: data.to_vec().into(),
            offset,
            file_offset: offset,
        }
    }

    #[test]
    fn linux_plan_preserves_multiple_sections_and_emits_exact_note_ranges() {
        let unknown = linux_record(u32::MAX, &[1, 2, 3]);
        let mut sections = vec![
            linux_section(LINUX, 0x1000),
            linux_section(&[], 0x1030),
            linux_section(&unknown, 0x1030),
        ];
        let mut plan = Plan::default();
        plan.prepare(&mut sections, &[], false, &crate::elf::BuildId::None)
            .unwrap();
        assert_eq!(sections.len(), 3);
        assert_eq!(sections[0].data, LINUX);
        assert_eq!(sections[2].data, unknown);
        assert_eq!(plan.header_count(), 2);
        assert_eq!(
            plan.headers(&sections),
            vec![(4, 4, 0x1000, 48, 48, 4), (4, 4, 0x1030, 24, 24, 4)]
        );
        sections[0].data.to_mut().pop();
        assert!(
            plan.prepare(&mut sections, &[], false, &crate::elf::BuildId::None)
                .is_err()
        );
    }

    #[test]
    fn retained_gnu_split_oracle_before_ibt_policy() {
        let mut split = Properties::new();
        properties(
            include_bytes!("../../tests/fixtures/gnu-notes/split.o.note.gnu.property.bin"),
            &mut split,
            Machine::X86_64,
        )
        .unwrap();
        let mut all = Properties::new();
        properties(
            include_bytes!("../../tests/fixtures/gnu-notes/allprops.o.note.gnu.property.bin"),
            &mut all,
            Machine::X86_64,
        )
        .unwrap();
        for (objects, oracle) in [
            (
                vec![split.clone()],
                include_bytes!("../../tests/fixtures/gnu-notes/split-alone.note.gnu.property.bin")
                    .as_slice(),
            ),
            (
                vec![split, all],
                include_bytes!("../../tests/fixtures/gnu-notes/split-all.note.gnu.property.bin")
                    .as_slice(),
            ),
        ] {
            let mut expected = Properties::new();
            properties(oracle, &mut expected, Machine::X86_64).unwrap();
            assert_eq!(merge(&objects, false), expected);
            assert!(ibt(&objects));
            let mut plan = Plan::default();
            plan.prepare(&mut Vec::new(), &objects, false, &crate::elf::BuildId::None)
                .unwrap();
        }
    }
}
