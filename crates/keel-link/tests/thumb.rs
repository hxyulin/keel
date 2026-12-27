use keel_asm::thumb::assemble;
use keel_link::thumb::link;
use object::write::{Object, Relocation, StandardSection, Symbol, SymbolSection};
use object::{
    Architecture, BinaryFormat, Endianness, File, FileFlags, Object as _, ObjectKind,
    ObjectSection, ObjectSegment, ObjectSymbol, RelocationFlags, SectionKind, SegmentFlags,
    SymbolFlags, SymbolKind, SymbolScope, elf,
};

const BASE: u32 = 0x0800_0000;
const CALL: [u8; 4] = [0xff, 0xf7, 0xfe, 0xff]; // BL . (REL addend -4).
const RETURN: [u8; 2] = [0x70, 0x47];

fn function(name: &str, code: &[u8]) -> Object<'static> {
    let mut obj = Object::new(BinaryFormat::Elf, Architecture::Arm, Endianness::Little);
    obj.flags = FileFlags::Elf {
        os_abi: 0,
        abi_version: 0,
        e_flags: elf::EF_ARM_EABI_VER5,
    };
    let text = obj.section_id(StandardSection::Text);
    obj.append_section_data(text, code, 4);
    for (name, kind, scope, value) in [
        ("$t.0", SymbolKind::Label, SymbolScope::Compilation, 0),
        (name, SymbolKind::Text, SymbolScope::Linkage, 1),
    ] {
        obj.add_symbol(Symbol {
            name: name.as_bytes().to_vec(),
            value,
            size: 0,
            kind,
            scope,
            weak: false,
            section: SymbolSection::Section(text),
            flags: SymbolFlags::None,
        });
    }
    obj
}

fn caller(code: &[u8], offsets: &[u64], r_type: u32) -> Vec<u8> {
    let mut obj = function("_start", code);
    let symbol = obj.add_symbol(Symbol {
        name: b"f".to_vec(),
        value: 0,
        size: 0,
        kind: SymbolKind::Text,
        scope: SymbolScope::Unknown,
        weak: false,
        section: SymbolSection::Undefined,
        flags: SymbolFlags::None,
    });
    let text = obj.section_id(StandardSection::Text);
    for &offset in offsets {
        obj.add_relocation(
            text,
            Relocation {
                offset,
                symbol,
                addend: 0,
                flags: RelocationFlags::Elf { r_type },
            },
        )
        .unwrap();
    }
    obj.write().unwrap()
}

#[test]
fn calls_work_in_either_order_with_alignment_and_the_thumb_entry_bit() {
    let a = caller(&CALL, &[0], elf::R_ARM_THM_PC22);
    let b = function("f", &RETURN).write().unwrap();
    for (objects, entry, code) in [
        (
            [a.as_slice(), b.as_slice()],
            BASE + 1,
            &[0, 0xf0, 0, 0xf8, 0x70, 0x47][..],
        ),
        (
            [b.as_slice(), a.as_slice()],
            BASE + 5,
            &[0x70, 0x47, 0, 0xbf, 0xff, 0xf7, 0xfc, 0xff],
        ),
    ] {
        let image = link(&objects, "_start", BASE).unwrap();
        let file = File::parse(image.as_slice()).unwrap();
        assert_eq!(file.kind(), ObjectKind::Executable);
        assert_eq!(file.architecture(), Architecture::Arm);
        assert!(file.is_little_endian() && !file.is_64());
        assert_eq!(file.entry(), u64::from(entry));
        assert_eq!(file.segments().count(), 1);
        let segment = file.segments().next().unwrap();
        assert_eq!(segment.address(), u64::from(BASE));
        assert_eq!(segment.data().unwrap(), code);
        assert_eq!(
            segment.flags(),
            SegmentFlags::Elf {
                p_flags: elf::PF_R | elf::PF_X
            }
        );
        assert_eq!(file.section_by_name(".text").unwrap().data().unwrap(), code);
        assert_eq!(
            file.symbol_by_name("_start").unwrap().address(),
            u64::from(entry)
        );
        let mappings: Vec<_> = file
            .symbols()
            .filter(|s| s.name() == Ok("$t.0") && s.is_local())
            .map(|s| s.address())
            .collect();
        assert_eq!(mappings, [u64::from(BASE), u64::from(BASE + 4)]);
    }
}

#[test]
fn linking_preserves_literal_load_alignment_and_empty_section_markers() {
    let prefix = assemble("bx lr; .data; .byte 1; .bss; .space 1").unwrap();
    let load = assemble(".global _start; _start: ldr r0, [pc,#0]; bx lr; nop; nop").unwrap();
    let markers = assemble(
        ".text; .balign 32; code_end:; .data; .balign 32; data_end:; .bss; .balign 32; bss_end:",
    )
    .unwrap();
    let image = link(&[&prefix, &load, &markers], "_start", BASE).unwrap();
    let file = File::parse(&image[..]).unwrap();
    let text = file.section_by_name(".text").unwrap().data().unwrap();
    assert_eq!(&text[..6], &[0x70, 0x47, 0x00, 0xbf, 0x00, 0x48]);
    assert_eq!(file.entry(), u64::from(BASE + 5));
    for (name, address) in [
        ("code_end", BASE + 32),
        ("data_end", RAM + 32),
        ("bss_end", RAM + 64),
    ] {
        assert_eq!(
            file.symbol_by_name(name).unwrap().address(),
            u64::from(address),
            "{name}"
        );
    }
}

#[test]
fn unsupported_sections_bad_symbols_and_bad_layout_fail() {
    let f = function("f", &RETURN).write().unwrap();
    let a = caller(&CALL, &[0], elf::R_ARM_THM_PC22);
    let mut data = function("f", &RETURN);
    let section = data.add_section(vec![], b".other".to_vec(), SectionKind::Data);
    data.append_section_data(section, &[0; 4], 4);
    assert!(link(&[&data.write().unwrap()], "f", BASE).is_err());
    assert!(link(&[&a], "_start", BASE).unwrap_err().contains("f"));
    assert!(
        link(&[&f, &f], "f", BASE)
            .unwrap_err()
            .contains("duplicate")
    );
    assert!(link(&[&f], "_start", BASE).is_err());
    assert!(link(&[&f], "f", BASE + 1).is_err());
    assert!(link(&[&f, &a], "f", 0xffff_fffc).is_err());
    assert!(link(&[&f[..16]], "f", BASE).is_err());
}

#[test]
fn relocations_must_identify_one_whole_thumb_bl_instruction() {
    let f = function("f", &RETURN).write().unwrap();
    for a in [
        caller(&CALL, &[0, 0], elf::R_ARM_THM_PC22),
        caller(&CALL, &[2], elf::R_ARM_THM_PC22),
        caller(&CALL, &[0], elf::R_ARM_ABS32),
        caller(&[0, 0xf0, 0, 0xf8], &[0], elf::R_ARM_THM_PC22), // Noncanonical addend.
        caller(&[0x00, 0xbf, 0x00, 0xbf], &[0], elf::R_ARM_THM_PC22),
        caller(
            &[0x00, 0xf0, 0xff, 0xf7, 0xfe, 0xff, 0x00, 0],
            &[2],
            elf::R_ARM_THM_PC22,
        ),
    ] {
        assert!(link(&[&a, &f], "_start", BASE).is_err());
    }
}

#[test]
fn unsupported_relocation_sections_cannot_leave_a_bl_pointing_to_itself() {
    let mut call = caller(&CALL, &[0], elf::R_ARM_THM_PC22);
    let f = function("f", &RETURN).write().unwrap();
    let file = File::parse(&call[..]).unwrap();
    let i = file.section_by_name(".rel.text").unwrap().index().0;
    let table = u32::from_le_bytes(call[32..36].try_into().unwrap()) as usize;
    let ty = table + 40 * i + 4;
    // Clang's experimental CREL and an unknown future relocation encoding.
    for kind in [0x4000_0014_u32, 0x6000_0100] {
        call[ty..ty + 4].copy_from_slice(&kind.to_le_bytes());
        let err = link(&[&call, &f], "_start", BASE).unwrap_err();
        assert!(err.contains(&format!("{kind:#x}")), "{err}");
    }
}

#[test]
fn invalid_call_targets_never_resolve_to_the_first_instruction() {
    let f = function("f", &RETURN).write().unwrap();
    let a = caller(&CALL, &[0], elf::R_ARM_THM_PC22);
    let obj = File::parse(a.as_slice()).unwrap();
    let range = |name| obj.section_by_name(name).unwrap().file_range().unwrap().0 as usize;
    let rel = range(".rel.text");
    let symtab = range(".symtab");
    let mapping = obj.symbol_by_name("$t.0").unwrap().index().0;
    for index in [0, mapping, 0xffffff] {
        let mut broken = a.clone();
        broken[rel + 5..rel + 8].copy_from_slice(&index.to_le_bytes()[..3]);
        assert!(link(&[&broken, &f], "_start", BASE).is_err());
    }
    for name in ["f", "_start"] {
        let value = symtab + 16 * obj.symbol_by_name(name).unwrap().index().0 + 4;
        let mut broken = a.clone();
        broken[value..value + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(link(&[&broken, &f], "_start", BASE).is_err());
    }
}

#[test]
fn only_complete_thumb_code_with_a_mapping_can_be_loaded() {
    for code in [&[0x70][..], &[0xff, 0xf7], &[]] {
        let obj = function("f", code).write().unwrap();
        assert!(link(&[&obj], "f", BASE).is_err());
    }
    for label in ["$a.0", "$d.0", "mark"] {
        let mut obj = function("f", &RETURN).write().unwrap();
        let pos = obj.windows(5).position(|w| w == b"$t.0\0").unwrap();
        obj[pos..pos + 4].copy_from_slice(label.as_bytes());
        assert!(link(&[&obj], "f", BASE).is_err());
    }
}

const RAM: u32 = 0x2000_0000;

fn data_symbol(
    obj: &mut Object<'static>,
    name: &str,
    section: SymbolSection,
    value: u64,
) -> object::write::SymbolId {
    obj.add_symbol(Symbol {
        name: name.as_bytes().to_vec(),
        value,
        size: 0,
        kind: SymbolKind::Data,
        scope: if section == SymbolSection::Undefined {
            SymbolScope::Unknown
        } else {
            SymbolScope::Linkage
        },
        weak: false,
        section,
        flags: SymbolFlags::None,
    })
}

fn fixup(
    obj: &mut Object<'static>,
    section: object::write::SectionId,
    offset: u64,
    symbol: object::write::SymbolId,
    r_type: u32,
) {
    obj.add_relocation(
        section,
        Relocation {
            offset,
            symbol,
            addend: 0,
            flags: RelocationFlags::Elf { r_type },
        },
    )
    .unwrap();
}

#[test]
fn typed_imports_must_match_even_when_the_relocation_accepts_either_kind() {
    let code = assemble(".global f; f: bx lr").unwrap();
    let data = assemble(".global f; .data; f: .word 0").unwrap();
    for declaration in ["", ".type f,%function", ".type f,%object"] {
        let input = assemble(&format!(
            ".global _start; _start: bx lr; {declaration}; .data; .word f"
        ))
        .unwrap();
        for (definition, expected) in [(&code, ".type f,%function"), (&data, ".type f,%object")] {
            let result = link(&[&input, definition], "_start", BASE);
            if declaration.is_empty() || declaration == expected {
                result.unwrap();
            } else {
                let err = result.unwrap_err();
                assert!(err.contains("type") && err.contains("`f`"), "{err}");
            }
        }
    }
}

#[test]
fn data_only_objects_supply_addresses_and_bss_has_no_file_payload() {
    // MOVW r4, #0 and MOVT r4, #0.
    let mut code = function("f", &[0x40, 0xf2, 0, 4, 0xc0, 0xf2, 0, 4, 0x70, 0x47]);
    let text = code.section_id(StandardSection::Text);
    let ext = data_symbol(&mut code, "counter", SymbolSection::Undefined, 0);
    fixup(&mut code, text, 0, ext, elf::R_ARM_THM_MOVW_ABS_NC);
    fixup(&mut code, text, 4, ext, elf::R_ARM_THM_MOVT_ABS);
    let mut obj = Object::new(BinaryFormat::Elf, Architecture::Arm, Endianness::Little);
    obj.flags = code.flags;
    let data = obj.section_id(StandardSection::Data);
    obj.append_section_data(data, &[0, 0, 0, 0, 4, 0, 0, 0], 4);
    let bss = obj.section_id(StandardSection::UninitializedData);
    obj.append_section_bss(bss, 12, 16);
    let counter = data_symbol(&mut obj, "counter", SymbolSection::Section(bss), 4);
    fixup(&mut obj, data, 0, counter, elf::R_ARM_ABS32);
    let section = obj.section_symbol(data);
    fixup(&mut obj, data, 4, section, elf::R_ARM_ABS32);
    let code = code.write().unwrap();
    let obj = obj.write().unwrap();
    for objects in [
        [code.as_slice(), obj.as_slice()],
        [obj.as_slice(), code.as_slice()],
    ] {
        let image = link(&objects, "f", BASE).unwrap();
        let file = File::parse(&image[..]).unwrap();
        let mut segs = file.segments();
        let text = segs.next().unwrap();
        assert_eq!(
            text.data().unwrap(),
            [0x40, 0xf2, 0x14, 4, 0xc2, 0xf2, 0, 4, 0x70, 0x47]
        );
        let writable = segs.next().unwrap();
        assert!(segs.next().is_none());
        assert_eq!(writable.address(), u64::from(RAM));
        assert_eq!(writable.size(), 28);
        assert_eq!(
            writable.flags(),
            SegmentFlags::Elf {
                p_flags: elf::PF_R | elf::PF_W
            }
        );
        assert_eq!(writable.data().unwrap(), [0x14, 0, 0, 0x20, 4, 0, 0, 0x20]);
        let zero = file.section_by_name(".bss").unwrap();
        assert_eq!(zero.address(), u64::from(RAM + 16));
        assert_eq!(zero.size(), 12);
        assert!(zero.file_range().is_none());
        let symbol = file.symbol_by_name("counter").unwrap();
        assert_eq!(symbol.address(), u64::from(RAM + 20));
        assert_eq!(symbol.kind(), SymbolKind::Data);
        assert_eq!(symbol.section_index(), Some(zero.index()));
    }
}

#[test]
fn bss_without_data_is_a_zero_fill_segment_and_cannot_overlap_code() {
    let mut obj = function("f", &RETURN);
    let bss = obj.section_id(StandardSection::UninitializedData);
    obj.append_section_bss(bss, 4, 4);
    data_symbol(&mut obj, "space", SymbolSection::Section(bss), 0);
    let obj = obj.write().unwrap();
    let image = link(&[&obj], "f", BASE).unwrap();
    let file = File::parse(&image[..]).unwrap();
    let writable = file.segments().nth(1).unwrap();
    assert_eq!(writable.size(), 4);
    assert!(writable.data().unwrap().is_empty());
    assert!(link(&[&obj], "space", BASE).is_err());
    assert!(link(&[&obj], "f", RAM).is_err());
    assert!(link(&[&obj], "f", RAM - 4).is_ok());
}

#[test]
fn relocation_kinds_require_matching_instructions_and_valid_data_slots() {
    for (op, r_type) in [
        ([0x40, 0xf2, 0, 0], elf::R_ARM_THM_MOVT_ABS),
        ([0xc0, 0xf2, 0, 0], elf::R_ARM_THM_MOVW_ABS_NC),
        ([0x40, 0xf2, 0, 13], elf::R_ARM_THM_MOVW_ABS_NC),
        (CALL, elf::R_ARM_THM_MOVW_ABS_NC),
    ] {
        let obj = caller(&op, &[0], r_type);
        let f = function("f", &RETURN).write().unwrap();
        assert!(link(&[&obj, &f], "_start", BASE).is_err());
    }
    for offsets in [&[5][..], &[0, 1], &[0, 0]] {
        let mut obj = function("f", &RETURN);
        let data = obj.section_id(StandardSection::Data);
        obj.append_section_data(data, &[0; 8], 4);
        let symbol = obj.section_symbol(data);
        for &offset in offsets {
            fixup(&mut obj, data, offset, symbol, elf::R_ARM_ABS32);
        }
        assert!(link(&[&obj.write().unwrap()], "f", BASE).is_err());
    }
}

#[test]
fn movt_sign_extends_its_rel_addend_and_function_pointers_keep_the_thumb_bit() {
    // Clang's MOVW/MOVT pair for data - 1, then a pair for f.
    let mut obj = function(
        "f",
        &[
            0x4f, 0xf6, 0xff, 0x74, 0xcf, 0xf6, 0xff, 0x74, 0x40, 0xf2, 0, 5, 0xc0, 0xf2, 0, 5,
            0x70, 0x47,
        ],
    );
    let text = obj.section_id(StandardSection::Text);
    let data = obj.section_id(StandardSection::Data);
    obj.append_section_data(data, &[0; 4], 4);
    let local = obj.section_symbol(data);
    let f = obj.symbol_id(b"f").unwrap();
    for (at, target) in [(0, local), (8, f)] {
        fixup(&mut obj, text, at, target, elf::R_ARM_THM_MOVW_ABS_NC);
        fixup(&mut obj, text, at + 4, target, elf::R_ARM_THM_MOVT_ABS);
    }
    fixup(&mut obj, data, 0, f, elf::R_ARM_ABS32);
    let image = link(&[&obj.write().unwrap()], "f", BASE).unwrap();
    let file = File::parse(&image[..]).unwrap();
    let expected = [
        0xf64f_u16, 0x74ff, 0xf6c1, 0x74ff, // r4 = 0x1fff_ffff
        0xf240, 0x0501, 0xf6c0, 0x0500, // r5 = 0x0800_0001
        0x4770,
    ]
    .map(u16::to_le_bytes);
    assert_eq!(
        file.section_by_name(".text").unwrap().data().unwrap(),
        expected.as_flattened()
    );
    assert_eq!(
        file.section_by_name(".data").unwrap().data().unwrap(),
        (BASE + 1).to_le_bytes()
    );
}

#[test]
fn a_ram_definition_cannot_supply_a_callee_or_wrap_the_address_space() {
    let code = caller(&CALL, &[0], elf::R_ARM_THM_PC22);
    let mut obj = function("other", &RETURN);
    let bss = obj.section_id(StandardSection::UninitializedData);
    obj.append_section_bss(bss, 4, 4);
    data_symbol(&mut obj, "f", SymbolSection::Section(bss), 0);
    let mut bytes = obj.write().unwrap();
    assert!(link(&[&code, &bytes], "_start", BASE).is_err());
    // SH_NOBITS can have a huge sh_size even when the input file is small.
    let file = File::parse(&bytes[..]).unwrap();
    let i = file.section_by_name(".bss").unwrap().index().0;
    let table = u32::from_le_bytes(bytes[32..36].try_into().unwrap()) as usize;
    let size = table + 40 * i + 20;
    bytes[size..size + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(
        link(&[&bytes], "other", BASE)
            .unwrap_err()
            .contains("BSS end")
    );
}
