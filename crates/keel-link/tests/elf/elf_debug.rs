use super::object;
use keel_link::{Input, elf};
use object::{Object, ObjectSection, ObjectSymbol};

fn link(objects: &[Vec<u8>], options: elf::Options) -> elf::Executable {
    let inputs = objects
        .iter()
        .map(|bytes| Input {
            name: "debug.o",
            bytes,
        })
        .collect::<Vec<_>>();
    elf::link(&inputs, options).unwrap()
}

/// A unit whose `.debug_info` holds a function address, an offset into
/// `.debug_str` and an offset into its own `.debug_abbrev`.
fn unit(function: &str, string: &str, extra: &str) -> Vec<u8> {
    object(&format!(
        ".section .text.{function},\"ax\",@progbits\n.globl {function}\n{function}: nop\nret\n\
         .section .debug_abbrev,\"\",@progbits\n.Labbrev: .byte 1, 0\n\
         .section .debug_str,\"MS\",@progbits,1\n.Lshared: .asciz \"shared\"\n.Lown: .asciz \"{string}\"\n\
         .section .debug_info,\"\",@progbits\n.quad {function}\n.long .Lshared\n.long .Lown\n.long .Labbrev\n{extra}"
    ))
}

fn section<'a>(file: &'a object::File<'a>, name: &str) -> &'a [u8] {
    file.section_by_name(name).unwrap().data().unwrap()
}

fn read32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn read64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

fn string(strings: &[u8], at: u32) -> &str {
    let tail = &strings[at as usize..];
    std::str::from_utf8(&tail[..tail.iter().position(|&b| b == 0).unwrap()]).unwrap()
}

#[test]
fn debug_sections_are_concatenated_relocated_and_pooled() {
    let objects = [
        object(".text\n.globl _start\n_start: call first\ncall second\nret\n"),
        unit("first", "a", ""),
        unit("second", "b", ""),
    ];
    for gc_sections in [false, true] {
        let options = elf::Options {
            gc_sections,
            ..Default::default()
        };
        let exe = link(&objects, options);
        assert!(exe.warnings.is_empty(), "{:?}", exe.warnings);
        let file = object::File::parse(exe.bytes.as_slice()).unwrap();
        let info = section(&file, ".debug_info");
        let strings = section(&file, ".debug_str");
        assert_eq!(info.len(), 40);
        // Equal strings are stored once.
        assert_eq!(strings, b"shared\0a\0b\0");
        let header = file.section_by_name(".debug_str").unwrap();
        assert_eq!(header.address(), 0);
        let address = |name| {
            file.symbols()
                .find(|s| s.name() == Ok(name))
                .unwrap()
                .address()
        };
        for (record, (function, own)) in [("first", "a"), ("second", "b")].into_iter().enumerate() {
            let at = record * 20;
            assert_eq!(read64(info, at), address(function));
            assert_eq!(string(strings, read32(info, at + 8)), "shared");
            assert_eq!(string(strings, read32(info, at + 12)), own);
            // Each unit's abbreviations follow the previous unit's.
            assert_eq!(read32(info, at + 16), 2 * record as u32);
        }
    }
}

#[test]
fn fields_naming_collected_code_hold_tombstones() {
    let start = object(".text\n.globl _start\n_start: ret\n");
    let ranges = ".section .debug_ranges,\"\",@progbits\n.quad dead\n";
    let options = elf::Options {
        gc_sections: true,
        ..Default::default()
    };
    let exe = link(&[start, unit("dead", "a", ranges)], options);
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    assert!(file.symbols().all(|s| s.name() != Ok("dead")));
    assert_eq!(read64(section(&file, ".debug_info"), 0), 0);
    // Zero would end a range list, so collected code there reads as 1.
    assert_eq!(read64(section(&file, ".debug_ranges"), 0), 1);
}

#[test]
fn strip_debug_and_unsupported_relocations_omit_debug_sections() {
    let start = object(".text\n.globl _start\n_start: call first\nret\n");
    let objects = [start, unit("first", "a", "")];
    let stripped = link(
        &objects,
        elf::Options {
            strip_debug: true,
            ..Default::default()
        },
    );
    assert!(stripped.warnings.is_empty());
    let file = object::File::parse(stripped.bytes.as_slice()).unwrap();
    assert!(
        file.sections()
            .all(|s| !s.name().unwrap().starts_with(".debug"))
    );

    let relative = object(&format!(
        "{}.section .debug_line,\"\",@progbits\n.long _start - .\n",
        ".text\n.globl _start\n_start: ret\n"
    ));
    let exe = link(&[relative], Default::default());
    assert_eq!(
        exe.warnings,
        ["debug.o: omitted debug sections: .debug_line has unsupported relocation 2"]
    );
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    assert!(file.section_by_name(".debug_line").is_none());
}

#[test]
fn thread_local_debug_locations_are_module_offsets() {
    let exe = link(
        &[object(
            ".text\n.globl _start\n_start: ret\n\
             .section .tbss,\"awT\",@nobits\n.zero 16\ncounter: .zero 8\n\
             .section .debug_info,\"\",@progbits\n.quad counter@dtpoff\n",
        )],
        Default::default(),
    );
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    assert_eq!(read64(section(&file, ".debug_info"), 0), 16);
}

#[test]
fn stripping_and_discarding_remove_the_requested_symbols() {
    let input = super::object(
        ".text\n.globl _start\n_start:\nlea rax, [rip+.Ltable]\nret\nhelper: ret\n\
         .data\n.type .Ltable,@object\n.Ltable: .quad .Ltable\n\
         .section .debug_info,\"\",@progbits\n.long 1\n",
    );
    let names = |options: elf::Options| {
        let bytes = super::link_with("strip.o", std::slice::from_ref(&input), options)
            .unwrap()
            .bytes;
        let file = object::File::parse(bytes.as_slice()).unwrap();
        (
            file.symbols()
                .map(|s| s.name().unwrap().to_owned())
                .filter(|n| !n.is_empty())
                .collect::<Vec<_>>(),
            file.section_by_name(".symtab").is_some(),
            file.section_by_name(".debug_info").is_some(),
        )
    };
    let discard = |discard| elf::Options {
        discard,
        ..Default::default()
    };
    assert!(names(elf::Options::default()).0.contains(&"helper".into()));
    let (temporaries, _, debug) = names(discard(elf::Discard::Temporaries));
    assert_eq!(temporaries, ["helper", "_start"]);
    assert!(debug);
    assert_eq!(names(discard(elf::Discard::All)).0, ["_start"]);
    let strip_all = elf::Options {
        strip_all: true,
        ..Default::default()
    };
    assert_eq!(names(strip_all), (vec![], false, false));
}

#[test]
fn nonallocated_metadata_survives_stripping_but_tool_notes_do_not() {
    let input = object(
        ".text\n.globl _start\n_start: ret\n.section .rustc,\"\",@progbits\n.ascii \"metadata\"\n\
         .section .comment,\"\",@progbits\n.asciz \"producer\"\n",
    );
    for strip_all in [false, true] {
        let options = elf::Options {
            strip_debug: true,
            strip_all,
            gc_sections: true,
            ..Default::default()
        };
        let exe = link(std::slice::from_ref(&input), options);
        let file = object::File::parse(exe.bytes.as_slice()).unwrap();
        assert_eq!(section(&file, ".rustc"), b"metadata");
        assert!(file.section_by_name(".comment").is_none());
    }
}

/// Compress the debug sections of an object as `-gz` does. `header` changes
/// the compression header and stream of each.
fn compress(mut bytes: Vec<u8>, header: impl Fn(&mut Vec<u8>)) -> Vec<u8> {
    let table = read64(&bytes, 40) as usize;
    let sections: Vec<_> = object::File::parse(bytes.as_slice())
        .unwrap()
        .sections()
        .filter(|s| s.name().unwrap().starts_with(".debug_"))
        .map(|s| (s.index().0, s.data().unwrap().to_vec(), s.align()))
        .collect();
    assert!(!sections.is_empty());
    for (index, data, align) in sections {
        let mut contents = u64::from(object::elf::ELFCOMPRESS_ZLIB)
            .to_le_bytes()
            .to_vec();
        contents.extend((data.len() as u64).to_le_bytes());
        contents.extend(align.to_le_bytes());
        contents.extend(miniz_oxide::deflate::compress_to_vec_zlib(&data, 6));
        header(&mut contents);
        let at = table + index * 64;
        let flags = read64(&bytes, at + 8) | u64::from(object::elf::SHF_COMPRESSED);
        let offset = bytes.len().next_multiple_of(8);
        bytes.resize(offset, 0);
        bytes[at + 8..at + 16].copy_from_slice(&flags.to_le_bytes());
        bytes[at + 24..at + 32].copy_from_slice(&(offset as u64).to_le_bytes());
        bytes[at + 32..at + 40].copy_from_slice(&(contents.len() as u64).to_le_bytes());
        bytes[at + 48..at + 56].copy_from_slice(&8u64.to_le_bytes());
        bytes.extend(contents);
    }
    bytes
}

#[test]
fn compressed_debug_sections_link_like_plain_ones() {
    let start = object(".text\n.globl _start\n_start: call first\ncall second\nret\n");
    let units = [unit("first", "a", ".zero 5000\n"), unit("second", "b", "")];
    let plain = [&[start.clone()][..], &units].concat();
    let plain = link(&plain, elf::Options::default());
    let mixed = [
        start.clone(),
        compress(units[0].clone(), |_| {}),
        units[1].clone(),
    ];
    let mixed = link(&mixed, elf::Options::default());
    assert!(mixed.warnings.is_empty(), "{:?}", mixed.warnings);
    assert_eq!(mixed.bytes, plain.bytes);

    type Damage = fn(&mut Vec<u8>);
    let damage: [(&str, Damage); 5] = [
        ("compressed with zstd", |b| b[0] = 2),
        ("unknown compression type 9", |b| b[0] = 9),
        ("no compression header", |b| b.truncate(23)),
        ("invalid uncompressed size", |b| b[8 + 5] = 1),
        ("invalid compressed contents", |b| {
            *b.last_mut().unwrap() ^= 1
        }),
    ];
    for (reason, damage) in damage {
        let objects = [
            start.clone(),
            compress(units[0].clone(), damage),
            units[1].clone(),
        ];
        let exe = link(&objects, elf::Options::default());
        assert_eq!(exe.warnings.len(), 1);
        assert!(exe.warnings[0].contains(reason), "{:?}", exe.warnings);
        let file = object::File::parse(exe.bytes.as_slice()).unwrap();
        // Only the second unit is left.
        assert_eq!(section(&file, ".debug_info").len(), 20);
    }
}
