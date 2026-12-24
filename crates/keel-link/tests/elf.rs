#[path = "elf/aarch64_elf.rs"]
mod aarch64_elf;
#[path = "elf/elf_comdat.rs"]
mod elf_comdat;
#[path = "elf/elf_crt_symbols.rs"]
mod elf_crt_symbols;
#[path = "elf/elf_debug.rs"]
mod elf_debug;
#[path = "elf/elf_debugger.rs"]
mod elf_debugger;
#[path = "elf/elf_gc.rs"]
mod elf_gc;
#[path = "elf/elf_lifecycle.rs"]
mod elf_lifecycle;
#[path = "elf/elf_map.rs"]
mod elf_map;
#[path = "elf/elf_merge.rs"]
mod elf_merge;
#[path = "elf/elf_notes.rs"]
mod elf_notes;
#[path = "elf/elf_pie.rs"]
mod elf_pie;
#[path = "elf/elf_rel8.rs"]
mod elf_rel8;
#[path = "elf/elf_relax.rs"]
mod elf_relax;
#[path = "elf/elf_relocatable.rs"]
mod elf_relocatable;
#[path = "elf/elf_script.rs"]
mod elf_script;
#[path = "elf/elf_selection.rs"]
mod elf_selection;
#[path = "elf/elf_sframe.rs"]
mod elf_sframe;
#[path = "elf/elf_shared.rs"]
mod elf_shared;
#[path = "elf/elf_tls.rs"]
mod elf_tls;
#[path = "elf/elf_unwind.rs"]
mod elf_unwind;
use keel_link::{Input, elf};
use object::{Object, ObjectSection, ObjectSymbol};
fn object(source: &str) -> Vec<u8> {
    keel_asm::x86::assemble_object(source).unwrap()
}
fn link(objects: &[Vec<u8>]) -> Result<elf::Executable, keel_link::Error> {
    link_with("fixture.o", objects, elf::Options::default())
}
/// Links like `link` with `-E`, exporting every visible definition.
fn export_link(objects: &[Vec<u8>]) -> Result<elf::Executable, keel_link::Error> {
    link_with(
        "fixture.o",
        objects,
        elf::Options {
            export_dynamic: true,
            ..Default::default()
        },
    )
}
/// Links `objects`, each named `name` in diagnostics.
fn link_with(
    name: &str,
    objects: &[Vec<u8>],
    options: elf::Options,
) -> Result<elf::Executable, keel_link::Error> {
    elf::link(
        &objects
            .iter()
            .map(|bytes| Input { name, bytes })
            .collect::<Vec<_>>(),
        options,
    )
}
fn value(file: &object::File<'_>, name: &str) -> u64 {
    file.symbols()
        .find(|s| s.name().unwrap() == name)
        .unwrap()
        .address()
}
/// The file offset of `address` in an executable, through its LOAD headers.
fn file_at(bytes: &[u8], address: u64) -> usize {
    let read = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
    let phoff = read(32) as usize;
    let phnum = u16::from_le_bytes(bytes[56..58].try_into().unwrap()) as usize;
    (0..phnum)
        .map(|i| phoff + i * 56)
        .filter(|&h| u32::from_le_bytes(bytes[h..h + 4].try_into().unwrap()) == 1)
        .find_map(|h| {
            let (offset, vaddr, memsz) = (read(h + 8), read(h + 16), read(h + 40));
            (vaddr..vaddr + memsz)
                .contains(&address)
                .then(|| (offset + address - vaddr) as usize)
        })
        .unwrap_or_else(|| panic!("{address:#x} is outside every LOAD"))
}
fn word(bytes: &[u8], address: u64) -> u64 {
    let at = file_at(bytes, address);
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}
const START: &str = ".text\n.globl _start\n_start:\nmov eax,60\nmov edi,42\nsyscall\n";
#[test]
fn layout_relocations_got_bss_and_determinism() {
    let start = object(
        ".text\n.globl _start\n_start:\ncall answer\nmov edi,eax\nmov eax,60\nsyscall\n.data\n.globl ptr\nptr:\n.quad answer+3\n.quad missing\n.weak missing\n.bss\n.p2align 5\n.globl zero\nzero:\n.zero 96\n",
    );
    let answer = object(
        ".text\n.globl answer\nanswer:\nmov eax,42\nret\n.globl got_load\ngot_load:\nmov rax, qword ptr [rip+answer@GOTPCREL]\nret\n",
    );
    let inputs = [start, answer];
    let options = || elf::Options {
        relax_got: false,
        ..Default::default()
    };
    let exe = link_with("fixture.o", &inputs, options()).unwrap();
    let again = link_with("fixture.o", &inputs, options()).unwrap();
    assert_eq!(exe.bytes, again.bytes);
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    assert_eq!(file.kind(), object::ObjectKind::Executable);
    assert_eq!(file.entry(), value(&file, "_start"));
    assert_eq!(
        word(&exe.bytes, value(&file, "ptr")),
        value(&file, "answer") + 3
    );
    assert_eq!(word(&exe.bytes, value(&file, "ptr") + 8), 0);
    assert_eq!(value(&file, "zero") % 32, 0);
    let got = file.section_by_name(".got").unwrap();
    assert_eq!(word(&exe.bytes, got.address()), value(&file, "answer"));
    assert_eq!(file.section_by_name(".bss").unwrap().size(), 96);
}
#[test]
fn empty_writable_sections_keep_addresses_without_a_trailing_load() {
    let exe = link(&[object(&format!("{START}.data\n.globl empty\nempty:\n"))]).unwrap();
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    let text = file.section_by_name(".text").unwrap();
    let (offset, size) = text.file_range().unwrap();
    let next_page = (text.address() + text.size()).next_multiple_of(4096);
    assert_eq!(value(&file, "empty"), next_page);
    assert!((exe.bytes.len() as u64) < (offset + size).next_multiple_of(4096));
    for name in [".data", ".got.tls"] {
        let section = file.section_by_name(name).unwrap();
        assert_eq!(section.address(), next_page, "{name}");
        assert_eq!(section.file_range(), Some((offset + size, 0)), "{name}");
        assert!(section.data().unwrap().is_empty(), "{name}");
    }
}
#[test]
fn alignment_above_the_image_base_applies_to_addresses() {
    let exe = link(&[object(&format!(
        "{START}.data\n.byte 1\n.p2align 23\n.globl big\nbig: .quad 1\n.bss\n.p2align 25\n.globl zero\nzero: .zero 64\n.comm shared,8,16777216\n"
    ))])
    .unwrap();
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    assert_eq!(value(&file, "big") % (1 << 23), 0);
    assert_eq!(value(&file, "zero") % (1 << 25), 0);
    assert_eq!(value(&file, "shared") % (1 << 24), 0);
}
#[test]
fn common_merges_and_strong_overrides_weak_in_both_orders() {
    let a = object(".comm shared,16,16\n.text\n.weak answer\nanswer:\nret\n");
    let b = object(".comm shared,64,32\n.text\n.globl answer\nanswer:\nmov eax,42\nret\n");
    for rest in [[a.clone(), b.clone()], [b, a]] {
        let exe = link(&[object(START), rest[0].clone(), rest[1].clone()]).unwrap();
        let file = object::File::parse(exe.bytes.as_slice()).unwrap();
        assert_eq!(value(&file, "shared") % 32, 0);
        assert_eq!(
            file.symbols()
                .find(|s| s.name().unwrap() == "shared")
                .unwrap()
                .size(),
            64
        );
        let at = file_at(&exe.bytes, value(&file, "answer"));
        assert_eq!(&exe.bytes[at..at + 5], &[0xb8, 42, 0, 0, 0]);
        assert_eq!(file.section_by_name(".bss").unwrap().size(), 64);
    }
}

#[test]
fn selected_symbol_emission_agrees_with_repeated_relocations_after_gc_and_layout() {
    let a = object(
        ".text\n.globl _start\n_start: ret\n\
         .comm shared,16,16\n.comm overridden,16,16\n\
         .section .data.a,\"awR\"\n.weak choice\nchoice: .quad 11\n\
         local: .quad 17\n.globl pointers_a\npointers_a:\n\
         .quad choice,choice+1,shared,shared+8,overridden,overridden+1,local,local+1\n",
    );
    let b = object(
        ".comm shared,64,32\n\
         .section .data.b,\"awR\"\n.globl choice\nchoice: .quad 29\n\
         .globl overridden\noverridden: .quad 31\n\
         local: .quad 37\n.globl pointers_b\npointers_b:\n\
         .quad choice,choice+1,shared,shared+8,overridden,overridden+1,local,local+1\n",
    );
    for objects in [[a.clone(), b.clone()], [b, a]] {
        for gc_sections in [false, true] {
            let inputs: Vec<_> = objects
                .iter()
                .map(|bytes| Input {
                    name: "selected.o",
                    bytes,
                })
                .collect();
            let options = || elf::Options {
                gc_sections,
                ..Default::default()
            };
            let exe = elf::link(&inputs, options()).unwrap();
            assert_eq!(exe.bytes, elf::link(&inputs, options()).unwrap().bytes);
            let file = object::File::parse(exe.bytes.as_slice()).unwrap();
            assert_eq!(word(&exe.bytes, value(&file, "choice")), 29);
            assert_eq!(word(&exe.bytes, value(&file, "overridden")), 31);
            assert_eq!(value(&file, "shared") % 32, 0);
            let locals: Vec<_> = file
                .symbols()
                .filter(|s| s.name().unwrap() == "local")
                .map(|s| s.address())
                .collect();
            assert_eq!(locals.len(), 2);
            assert_ne!(locals[0], locals[1]);
            for (pointer, payload) in [("pointers_a", 17), ("pointers_b", 37)] {
                let base = value(&file, pointer);
                for (i, (name, addend)) in [
                    ("choice", 0),
                    ("choice", 1),
                    ("shared", 0),
                    ("shared", 8),
                    ("overridden", 0),
                    ("overridden", 1),
                ]
                .into_iter()
                .enumerate()
                {
                    assert_eq!(
                        word(&exe.bytes, base + i as u64 * 8),
                        value(&file, name) + addend
                    );
                }
                let local = word(&exe.bytes, base + 48);
                assert!(locals.contains(&local));
                assert_eq!(word(&exe.bytes, local), payload);
                assert_eq!(word(&exe.bytes, base + 56), local + 1);
            }
        }
    }
}

#[test]
fn repeated_absolute_address_keeps_addends_and_later_overflow_diagnostics() {
    let absolute = object(".globl absolute\n.set absolute,0xffffffffffffffff\n");
    let refs = object(&format!(
        "{START}.data\n.globl pointers\npointers: .quad absolute,absolute-1,absolute+1\n"
    ));
    let exe = link(&[refs, absolute.clone()]).unwrap();
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    assert_eq!(value(&file, "absolute"), u64::MAX);
    let base = value(&file, "pointers");
    assert_eq!(word(&exe.bytes, base), u64::MAX);
    assert_eq!(word(&exe.bytes, base + 8), u64::MAX - 1);
    assert_eq!(word(&exe.bytes, base + 16), 0);
    let refs = object(&format!(
        "{START}.data\n.quad absolute,absolute\n.long absolute\n"
    ));
    assert_eq!(
        link(&[refs, absolute]).unwrap_err(),
        "fixture.o: relocation 10 overflow for `absolute`"
    );
}

#[test]
fn relocation_encoding_preserves_signed_wraps_boundaries_and_adjacent_bytes() {
    // Patch a real RELA record so every field kind exercises the linker,
    // independently of which relocation the assembler chooses for an opcode.
    let template = object(&format!(
        "{START}.data\n.byte 90\n.globl field\nfield: .quad external\n.byte 165\n"
    ));
    let file = object::File::parse(template.as_slice()).unwrap();
    let rela = file
        .section_by_name(".rela.data")
        .unwrap()
        .file_range()
        .unwrap()
        .0 as usize;
    let data = file
        .section_by_name(".data")
        .unwrap()
        .file_range()
        .unwrap()
        .0 as usize;
    let provider = |v: u64| object(&format!(".globl external\n.set external,{v:#x}\n"));
    let probe = link(&[template.clone(), provider(0)]).unwrap();
    let file = object::File::parse(probe.bytes.as_slice()).unwrap();
    let p = value(&file, "field");
    let mut cases = vec![
        (1u32, u64::MAX, 1, Some(0u64.to_le_bytes().to_vec())),
        (1, 0, -1, Some(u64::MAX.to_le_bytes().to_vec())),
        (
            10,
            u32::MAX as u64,
            0,
            Some(u32::MAX.to_le_bytes().to_vec()),
        ),
        (10, u32::MAX as u64, 1, None),
        (10, 0, -1, None),
        (11, u64::MAX, 1, Some(0i32.to_le_bytes().to_vec())),
        (11, 0, -1, Some((-1i32).to_le_bytes().to_vec())),
        (
            11,
            i32::MIN as u64,
            0,
            Some(i32::MIN.to_le_bytes().to_vec()),
        ),
        (
            11,
            i32::MAX as u64,
            0,
            Some(i32::MAX.to_le_bytes().to_vec()),
        ),
        (11, i32::MIN as u64, -1, None),
        (11, i32::MAX as u64, 1, None),
    ];
    for kind in [2, 4] {
        for delta in [i32::MIN as i64, -1, i32::MAX as i64] {
            cases.push((kind, p, delta, Some((delta as i32).to_le_bytes().to_vec())));
        }
        cases.push((kind, p, i32::MIN as i64 - 1, None));
        cases.push((kind, p, i32::MAX as i64 + 1, None));
    }
    for delta in [-128i64, -1, 127] {
        cases.push((15, p, delta, Some(vec![delta as u8])));
    }
    cases.push((15, p, -129, None));
    cases.push((15, p, 128, None));
    for delta in [i64::MIN, -1, i64::MAX] {
        cases.push((24, p, delta, Some(delta.to_le_bytes().to_vec())));
    }
    // ELF64 address arithmetic wraps before a PC-relative field is narrowed.
    cases.push((24, p + 1, i64::MAX, Some(i64::MIN.to_le_bytes().to_vec())));
    cases.push((24, p - 1, i64::MIN, Some(i64::MAX.to_le_bytes().to_vec())));
    // Low text reaching the top of the address space, and across the
    // canonical-address gap, uses the wrapped distance.
    let top = u64::MAX - 0xfff;
    let gap = 0xffff_8000_0000_0000u64;
    for (kind, target) in [(2u32, top), (4, top), (24, top), (24, gap)] {
        let distance = target.wrapping_sub(p).to_le_bytes();
        let width = if kind == 24 { 8 } else { 4 };
        cases.push((kind, target, 0, Some(distance[..width].to_vec())));
    }
    cases.push((2, gap, 0, None));
    for (kind, target, addend, expected) in cases {
        let mut input = template.clone();
        input[rela + 8..rela + 12].copy_from_slice(&kind.to_le_bytes());
        input[rela + 16..rela + 24].copy_from_slice(&addend.to_le_bytes());
        input[data + 1..data + 9].fill(0xa5);
        let result = link(&[input, provider(target)]);
        if let Some(expected) = expected {
            let exe = result.unwrap();
            let file = object::File::parse(exe.bytes.as_slice()).unwrap();
            assert_eq!(value(&file, "field"), p);
            let mut bytes = vec![0x5a];
            bytes.extend_from_slice(&expected);
            bytes.resize(10, 0xa5);
            assert_eq!(
                file.section_by_name(".data").unwrap().data().unwrap(),
                bytes,
                "kind={kind}, target={target:#x}, addend={addend}"
            );
        } else {
            assert_eq!(
                result.unwrap_err(),
                format!("fixture.o: relocation {kind} overflow for `external`")
            );
        }
    }
}
#[test]
fn diagnostics_for_undefined_duplicate_missing_entry_and_overflow() {
    let start = object(START);
    assert!(
        link(&[start.clone(), start])
            .unwrap_err()
            .contains("duplicate")
    );
    assert!(
        link(&[object(".text\n.globl _start\n_start:\ncall missing\n")])
            .unwrap_err()
            .contains("undefined symbol `missing`")
    );
    assert!(
        link(&[object(".text\n.globl answer\nanswer:\nret\n")])
            .unwrap_err()
            .contains("missing entry")
    );
    let huge = object(".text\n.globl _start\n_start:\nmov eax, far\n");
    assert!(
        link(&[huge, object(".globl far\n.set far,0x100000000\n")])
            .unwrap_err()
            .contains("overflow")
    );
}
#[test]
fn local_names_do_not_collide_and_custom_entry_is_supported() {
    let a = object(
        ".text\n.globl begin\nbegin:\nret\n.data\nlocal:\n.quad 17\n.globl pointer_a\npointer_a:\n.quad local\n",
    );
    let b = object(".data\nlocal:\n.quad 29\n.globl pointer_b\npointer_b:\n.quad local\n");
    let exe = elf::link(
        &[
            Input {
                name: "a",
                bytes: &a,
            },
            Input {
                name: "b",
                bytes: &b,
            },
        ],
        elf::Options {
            entry: "begin".into(),
            ..elf::Options::default()
        },
    )
    .unwrap();
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    assert_eq!(
        word(&exe.bytes, word(&exe.bytes, value(&file, "pointer_a"))),
        17
    );
    assert_eq!(
        word(&exe.bytes, word(&exe.bytes, value(&file, "pointer_b"))),
        29
    );
}
#[test]
fn malformed_truncated_and_foreign_inputs_are_errors() {
    for n in 0..128 {
        assert!(link(&[vec![0; n]]).is_err());
    }
    let valid = object(START);
    for n in 0..valid.len() {
        assert!(link(&[valid[..n].to_vec()]).is_err(), "truncation {n}");
    }
    let mut wrong = valid.clone();
    wrong[18] = 183;
    assert!(link(&[wrong]).unwrap_err().contains("x86-64"));
    let mut shared = valid;
    shared[16] = 3;
    assert!(link(&[shared]).unwrap_err().contains("dynamic table"));
    assert!(elf::link(&[], elf::Options::default()).is_err());
}
#[test]
fn unsupported_tls_and_relocations_are_diagnostics() {
    let relocation = object(".text\n.globl _start\n_start:\nret\n.data\n.short _start\n");
    assert!(
        link(&[relocation])
            .unwrap_err()
            .contains("unsupported x86-64 relocation")
    );
}

#[test]
fn malformed_relocation_tables_and_fields_are_rejected() {
    let valid = object(".text\n.globl _start\n_start:\ncall target\n");
    let target = object(".text\n.globl target\ntarget:\nret\n");
    let file = object::File::parse(valid.as_slice()).unwrap();
    let rela = file.section_by_name(".rela.text").unwrap();
    let (offset, _) = rela.file_range().unwrap();
    let shoff = u64::from_le_bytes(valid[40..48].try_into().unwrap()) as usize;
    let header = shoff + rela.index().0 * 64;
    for (at, data) in [
        (header + 56, 23u64.to_le_bytes().to_vec()),
        (header + 32, 23u64.to_le_bytes().to_vec()),
        (offset as usize, u64::MAX.to_le_bytes().to_vec()),
        (offset as usize + 12, 999999u32.to_le_bytes().to_vec()),
    ] {
        let mut bad = valid.clone();
        bad[at..at + data.len()].copy_from_slice(&data);
        assert!(link(&[bad, target.clone()]).is_err());
    }
}

fn archive(members: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut bytes = b"!<arch>\n".to_vec();
    for (name, data) in members {
        bytes.extend_from_slice(
            format!(
                "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                format!("{name}/"),
                0,
                0,
                0,
                "100644",
                data.len()
            )
            .as_bytes(),
        );
        bytes.extend_from_slice(data);
        if !bytes.len().is_multiple_of(2) {
            bytes.push(b'\n');
        }
    }
    bytes
}
#[test]
fn archives_extract_transitively_skip_unused_duplicates_and_respect_order() {
    let main = object(".text\n.globl _start\n_start:\ncall answer\n");
    let a = object(".text\n.globl answer\nanswer:\ncall helper\nret\n");
    let b = object(".text\n.globl helper\nhelper:\nret\n");
    let ar = archive(&[("b.o", b), ("unused.o", object(START)), ("a.o", a)]);
    assert!(link(&[main.clone(), ar]).is_ok());
    let order_archive = archive(&[("answer.o", object(".text\n.globl answer\nanswer:\nret\n"))]);
    assert!(
        link(&[order_archive, main])
            .unwrap_err()
            .contains("undefined symbol `answer`")
    );
    assert!(link(&[archive(&[("entry.o", object(START))])]).is_ok());
}
#[test]
fn weak_undefined_does_not_pull_archive_member() {
    let main =
        object(".text\n.globl _start\n_start:\nret\n.data\n.quad optional\n.weak optional\n");
    let ar = archive(&[(
        "optional.o",
        object(".text\n.globl optional\noptional:\ncall missing\n"),
    )]);
    assert!(link(&[main, ar]).is_ok());
    assert!(
        link(&[b"!<thin>\n".to_vec()])
            .unwrap_err()
            .contains("thin archive")
    );
}
// A portable shared-interface fixture: promote an existing image's symbol
// table to DYNSYM and its explicit dynamic table to SHT_DYNAMIC. Runtime
// validation separately uses shared libraries produced by the Linux toolchain.
fn shared_interface() -> Vec<u8> {
    let obj = object(
        ".text\n.globl _start\n_start:\nret\n.globl answer\n.type answer,@function\nanswer:\nret\n.data\n.globl value\n.type value,@object\nvalue:\n.quad 42\n.size value,8\n.section .dynamic,\"aw\",@progbits\n.quad 0\n.quad 0\n",
    );
    let mut image = link(&[obj]).unwrap().bytes;
    let file = object::File::parse(image.as_slice()).unwrap();
    let dynamic = file.section_by_name(".dynamic").unwrap().index().0;
    let symbols = file.section_by_name(".symtab").unwrap().index().0;
    let strings = file.section_by_name(".strtab").unwrap().index().0;
    let shoff = u64::from_le_bytes(image[40..48].try_into().unwrap()) as usize;
    image[16..18].copy_from_slice(&3u16.to_le_bytes());
    image[shoff + symbols * 64 + 4..shoff + symbols * 64 + 8].copy_from_slice(&11u32.to_le_bytes());
    image[shoff + dynamic * 64 + 4..shoff + dynamic * 64 + 8].copy_from_slice(&6u32.to_le_bytes());
    image[shoff + dynamic * 64 + 40..shoff + dynamic * 64 + 44]
        .copy_from_slice(&(strings as u32).to_le_bytes());
    image[shoff + dynamic * 64 + 56..shoff + dynamic * 64 + 64]
        .copy_from_slice(&16u64.to_le_bytes());
    image
}
#[test]
fn dynamic_metadata_imports_exports_and_writable_pointer_relocations() {
    let main = object(
        ".text\n.globl _start\n_start:\ncall answer\nmov rax,qword ptr [rip+value@GOTPCREL]\nret\n.data\n.globl pointer\npointer:\n.quad answer+1\n",
    );
    let shared = shared_interface();
    let exe = export_link(&[main, shared]).unwrap();
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    assert_eq!(
        file.dynamic_symbols().filter(|s| s.is_undefined()).count(),
        2
    );
    assert!(
        file.dynamic_symbols()
            .any(|s| s.name().unwrap() == "pointer" && !s.is_undefined())
    );
    assert_eq!(file.section_by_name(".rela.dyn").unwrap().size(), 72);
    assert_eq!(
        file.section_by_name(".interp").unwrap().data().unwrap(),
        b"/lib64/ld-linux-x86-64.so.2\0"
    );
    assert_eq!(file.section_by_name(".plt").unwrap().size(), 8);
}
#[test]
fn executables_export_what_libraries_reference_unless_exporting_all() {
    // The GNU-built library has an undefined reference to `prop`.
    let library = include_bytes!("fixtures/gnu-notes/libundefined.so").to_vec();
    let main = object(&format!(
        "{START}.globl prop, internal\nprop: ret\ninternal: ret\n"
    ));
    let exported = |options: elf::Options| {
        let exe = link_with("fixture.o", &[main.clone(), library.clone()], options).unwrap();
        let file = object::File::parse(exe.bytes.as_slice()).unwrap();
        let mut names = file
            .dynamic_symbols()
            .filter(|s| !s.is_undefined())
            .map(|s| s.name().unwrap().to_owned())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    assert_eq!(exported(elf::Options::default()), ["prop"]);
    assert_eq!(
        exported(elf::Options {
            export_dynamic: true,
            ..Default::default()
        }),
        ["_start", "internal", "prop"]
    );
}
#[test]
fn symtab_localizes_hidden_definitions_and_drops_merge_temporaries() {
    let input = object(&format!(
        "{START}lea rax, [rip + .LC0]\n.globl shown, concealed\n.hidden concealed\nshown: ret\nconcealed: ret\n\
         .section .rodata.str1.1,\"aMS\",@progbits,1\n.LC0: .asciz \"text\"\n"
    ));
    // Like GAS, the assembler keeps the temporary because it is in a
    // mergeable section.
    let symbols = object::File::parse(input.as_slice()).unwrap();
    assert!(symbols.symbols().any(|s| s.name().unwrap() == ".LC0"));
    let exe = link(&[input]).unwrap();
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    let find = |name: &str| file.symbols().find(|s| s.name().unwrap() == name);
    assert!(find(".LC0").is_none());
    assert!(find("shown").unwrap().is_global());
    let concealed = find("concealed").unwrap();
    assert!(concealed.is_local());
    // Every local record precedes sh_info, the first global.
    let symtab = file.section_by_name(".symtab").unwrap();
    let shoff = u64::from_le_bytes(exe.bytes[40..48].try_into().unwrap()) as usize;
    let header = shoff + symtab.index().0 * 64;
    let first_global = u32::from_le_bytes(exe.bytes[header + 44..header + 48].try_into().unwrap());
    assert!(
        file.symbols()
            .all(|s| s.is_local() == (s.index().0 < first_global as usize))
    );
}
#[test]
fn relro_covers_dynamic_tables_and_loads_share_file_pages() {
    let main = object(
        ".text\n.globl _start\n_start:\ncall answer\nmov rax,qword ptr [rip+value@GOTPCREL]\nret\n.section .data.rel.ro,\"aw\"\nfixed: .quad answer\n.data\nmutable: .quad 1\n",
    );
    let exe = link(&[main, shared_interface()]).unwrap();
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    let phnum = u16::from_le_bytes(exe.bytes[56..58].try_into().unwrap()) as usize;
    let headers = exe.bytes[64..64 + 56 * phnum].as_chunks::<56>().0;
    let field = |h: &[u8; 56], at: usize| u64::from_le_bytes(h[at..at + 8].try_into().unwrap());
    let kind = |h: &[u8; 56]| u32::from_le_bytes(h[..4].try_into().unwrap());
    let relro = headers.iter().find(|h| kind(h) == 0x6474_e552).unwrap();
    let (start, end) = (field(relro, 16), field(relro, 16) + field(relro, 40));
    assert_eq!(end % 4096, 0);
    // The local GOT holds link-time constants and stays read-only, so the
    // writable tables are the dynamic section, import slots and relocated data.
    let writable = file
        .sections()
        .filter(
            |s| matches!(s.flags(), object::SectionFlags::Elf { sh_flags } if sh_flags & 1 != 0),
        )
        .map(|s| s.name().unwrap().to_owned())
        .collect::<Vec<_>>();
    for name in [".dynamic", ".got.imports", ".data.rel.ro"] {
        assert!(writable.iter().any(|w| w == name), "{name}");
        let s = file.section_by_name(name).unwrap();
        assert!(
            start <= s.address() && s.address() + s.size() <= end,
            "{name}"
        );
    }
    let data = file.section_by_name(".data").unwrap();
    assert!(data.address() >= end);
    // Each load maps from a file offset congruent to its address, while
    // segments other than code continue the file instead of padding to a page.
    let loads = headers.iter().filter(|h| kind(h) == 1).collect::<Vec<_>>();
    assert_eq!(loads.len(), 4);
    for h in &loads {
        assert_eq!(field(h, 8) % 4096, field(h, 16) % 4096);
    }
    assert!(exe.bytes.len() < 4 * 4096, "{}", exe.bytes.len());
}

#[test]
fn relro_aligns_to_target_page_is_covered_by_load_and_sets_bind_now() {
    for (machine, max_page_size, expected_page) in [
        (elf::Machine::X86_64, None, 4096u64),
        (elf::Machine::X86_64, Some(16384), 16384),
        (elf::Machine::Aarch64, None, 65536),
    ] {
        let mut main = object(
            ".text\n.globl _start\n_start: ret\n.section .data.rel.ro,\"aw\"\nfixed: .quad 1\n.data\nmutable: .quad 2\n",
        );
        if machine == elf::Machine::Aarch64 {
            main[18..20].copy_from_slice(&183u16.to_le_bytes());
        }
        let exe = link_with(
            "relro.o",
            &[main],
            elf::Options {
                machine,
                pie: true,
                max_page_size,
                ..Default::default()
            },
        )
        .unwrap();
        let file = object::File::parse(exe.bytes.as_slice()).unwrap();
        let phnum = u16::from_le_bytes(exe.bytes[56..58].try_into().unwrap()) as usize;
        let headers = exe.bytes[64..64 + 56 * phnum].as_chunks::<56>().0;
        let field = |h: &[u8; 56], at: usize| u64::from_le_bytes(h[at..at + 8].try_into().unwrap());
        let kind = |h: &[u8; 56]| u32::from_le_bytes(h[..4].try_into().unwrap());
        let relro = headers
            .iter()
            .find(|h| kind(h) == object::elf::PT_GNU_RELRO)
            .unwrap();
        let (r_off, r_vaddr, r_filesz, r_memsz) = (
            field(relro, 8),
            field(relro, 16),
            field(relro, 32),
            field(relro, 40),
        );
        assert_eq!((r_vaddr + r_memsz) % expected_page, 0);
        let load = headers
            .iter()
            .find(|h| {
                kind(h) == object::elf::PT_LOAD
                    && field(h, 16) <= r_vaddr
                    && r_vaddr + r_memsz <= field(h, 16) + field(h, 40)
            })
            .expect("enclosing PT_LOAD must cover PT_GNU_RELRO p_memsz");
        assert!(
            field(load, 8) <= r_off && r_off + r_filesz <= field(load, 8) + field(load, 32),
            "enclosing PT_LOAD must cover PT_GNU_RELRO p_filesz"
        );
        let dyn_bytes = file.section_by_name(".dynamic").unwrap().data().unwrap();
        let dt_flags = dyn_bytes
            .as_chunks::<16>()
            .0
            .iter()
            .find_map(|entry| {
                let tag = u64::from_le_bytes(entry[..8].try_into().unwrap());
                (tag == u64::from(object::elf::DT_FLAGS))
                    .then(|| u64::from_le_bytes(entry[8..16].try_into().unwrap()))
            })
            .expect("DT_FLAGS missing");
        assert_ne!(dt_flags & u64::from(object::elf::DF_BIND_NOW), 0);
    }
}
#[test]
fn direct_references_to_imported_data_use_a_copy_relocation() {
    let main = object(
        ".text\n.globl _start\n_start:\nmov eax,dword ptr [rip+value]\nmov rax,qword ptr [rip+value@GOTPCREL]\nret\n.section .rodata\n.globl table\ntable:\n.quad value+4\n",
    );
    let exe = link(&[main, shared_interface()]).unwrap();
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    let dynbss = file.section_by_name(".dynbss").unwrap();
    assert_eq!(dynbss.size(), 8);
    let value = file
        .dynamic_symbols()
        .find(|s| s.name().unwrap() == "value")
        .unwrap();
    assert!(!value.is_undefined());
    assert_eq!((value.address(), value.size()), (dynbss.address(), 8));
    // The library binds to the copy, so `.gnu.hash` must find it.
    let gnu_hash = file.section_by_name(".gnu.hash").unwrap().data().unwrap();
    assert!(value.index().0 >= u32::from_le_bytes(gnu_hash[4..8].try_into().unwrap()) as usize);
    // The COPY relocation comes after the GLOB_DAT for the slot.
    let rela = file.section_by_name(".rela.dyn").unwrap();
    let records = rela.data().unwrap().as_chunks::<24>().0.to_vec();
    let copies = records
        .iter()
        .filter(|r| u64::from_le_bytes(r[8..16].try_into().unwrap()) as u32 == 5)
        .map(|r| u64::from_le_bytes(r[..8].try_into().unwrap()))
        .collect::<Vec<_>>();
    assert_eq!(copies, [dynbss.address()]);
    // The PC-relative load and the read-only pointer both reach the copy.
    let text = file.section_by_name(".text").unwrap();
    let code = text.data().unwrap();
    let load = text.address() + 6 + u64::from(u32::from_le_bytes(code[2..6].try_into().unwrap()));
    assert_eq!(load, dynbss.address());
    let rodata = file.section_by_name(".rodata").unwrap().data().unwrap();
    assert_eq!(
        u64::from_le_bytes(rodata[..8].try_into().unwrap()),
        dynbss.address() + 4
    );
}
#[test]
fn direct_references_to_imported_functions_make_the_stub_their_address() {
    let main = object(
        ".text\n.globl _start\n_start:\nlea rax,[rip+answer]\nmov ecx, offset answer\nmov rdx,qword ptr [rip+answer@GOTPCREL]\nret\n\
         .section .rodata\n.globl table\ntable: .quad answer\n.data\n.globl pointer\npointer: .quad answer\n",
    );
    let bytes = link(&[main.clone(), shared_interface()]).unwrap().bytes;
    let file = object::File::parse(bytes.as_slice()).unwrap();
    let stub = file.section_by_name(".plt").unwrap().address();
    let text = file.section_by_name(".text").unwrap();
    let code = text.data().unwrap();
    let field = |at: usize| u32::from_le_bytes(code[at..at + 4].try_into().unwrap());
    assert_eq!(text.address() + 7 + u64::from(field(3)), stub);
    assert_eq!(u64::from(field(8)), stub);
    assert_eq!(word(&bytes, value(&file, "table")), stub);
    // An undefined symbol with a value gives other modules the same address,
    // so `.gnu.hash` must find it.
    let symbol = file
        .dynamic_symbols()
        .find(|s| s.name() == Ok("answer"))
        .unwrap();
    assert!(symbol.is_undefined());
    assert_eq!(symbol.address(), stub);
    let gnu_hash = file.section_by_name(".gnu.hash").unwrap().data().unwrap();
    assert!(symbol.index().0 >= u32::from_le_bytes(gnu_hash[4..8].try_into().unwrap()) as usize);
    // The stub jumps through a slot that holds the target. The GOT load has a
    // slot of its own, which holds the shared address.
    let relocations = file.section_by_name(".rela.dyn").unwrap().data().unwrap();
    let mut records: Vec<_> = relocations
        .as_chunks::<24>()
        .0
        .iter()
        .map(|r| {
            let info = u64::from_le_bytes(r[8..16].try_into().unwrap());
            (info as u32, u64::from_le_bytes(r[..8].try_into().unwrap()))
        })
        .collect();
    records.sort();
    let slot = file.section_by_name(".got.imports").unwrap().address();
    let load = text.address() + 19 + u64::from(field(15));
    assert_eq!(load, slot + 8);
    use object::elf::{R_X86_64_64, R_X86_64_GLOB_DAT, R_X86_64_JUMP_SLOT};
    assert_eq!(
        records,
        [
            (R_X86_64_64, value(&file, "pointer")),
            (R_X86_64_GLOB_DAT, load),
            (R_X86_64_JUMP_SLOT, slot),
        ]
    );
    let jump = word(&bytes, stub);
    assert_eq!(jump & 0xffff, 0x25ff);
    assert_eq!(stub + 6 + (jump >> 16 & 0xffff_ffff), slot);
    // The loader cannot relocate absolute fields in code or read-only data.
    let pie = elf::Options {
        pie: true,
        ..Default::default()
    };
    let error = link_with("main.o", &[main, shared_interface()], pie).unwrap_err();
    assert!(error.contains("-fPIC"), "{error}");
}
#[test]
fn dynamic_hash_tables_find_every_symbol() {
    let functions: String = (0..100)
        .map(|i| format!(".globl f{i}\nf{i}: ret\n"))
        .collect();
    let inputs = [
        object(&format!("{START}call answer\n{functions}")),
        shared_interface(),
    ];
    let link_style = |hash_style| {
        link_with(
            "fixture.o",
            &inputs,
            elf::Options {
                export_dynamic: true,
                hash_style,
                ..Default::default()
            },
        )
        .unwrap()
    };
    let words = |data: &[u8]| -> Vec<u32> {
        data.as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_le_bytes(*word))
            .collect()
    };
    let sysv = link_style(elf::HashStyle::Sysv);
    let file = object::File::parse(sysv.bytes.as_slice()).unwrap();
    assert!(file.section_by_name(".gnu.hash").is_none());
    let table = words(file.section_by_name(".hash").unwrap().data().unwrap());
    let buckets = table[0] as usize;
    assert!(buckets > 50);
    for symbol in file.dynamic_symbols() {
        let hash = symbol.name_bytes().unwrap().iter().fold(0u32, |h, &b| {
            let h = (h << 4) + u32::from(b);
            (h ^ (h >> 28 << 4)) & 0x0fff_ffff
        });
        let mut at = table[2 + hash as usize % buckets] as usize;
        while at != symbol.index().0 {
            assert_ne!(at, 0, "{}", symbol.name().unwrap());
            at = table[2 + buckets + at] as usize;
        }
    }
    // The GNU table hashes only definitions, which follow the imports in
    // bucket order. A loader rejects names the Bloom filter misses.
    let both = link_style(elf::HashStyle::Both);
    let file = object::File::parse(both.bytes.as_slice()).unwrap();
    assert!(file.section_by_name(".hash").is_some());
    let gnu = link_style(elf::HashStyle::default());
    let file = object::File::parse(gnu.bytes.as_slice()).unwrap();
    assert!(file.section_by_name(".hash").is_none());
    let data = file.section_by_name(".gnu.hash").unwrap().data().unwrap();
    let header = words(&data[..16]);
    let (buckets, first, bloom_words, shift) = (
        header[0] as usize,
        header[1] as usize,
        header[2] as usize,
        header[3],
    );
    let bloom = data[16..16 + 8 * bloom_words]
        .as_chunks::<8>()
        .0
        .iter()
        .map(|w| u64::from_le_bytes(*w))
        .collect::<Vec<_>>();
    let rest = words(&data[16 + 8 * bloom_words..]);
    let (heads, chains) = rest.split_at(buckets);
    let undefined = file.dynamic_symbols().filter(|s| s.is_undefined()).count();
    assert_eq!(first, undefined + 1);
    let mut defined = 0;
    for symbol in file.dynamic_symbols().filter(|s| !s.is_undefined()) {
        defined += 1;
        let hash = symbol.name_bytes().unwrap().iter().fold(5381u32, |h, &b| {
            h.wrapping_mul(33).wrapping_add(u32::from(b))
        });
        let word = bloom[(hash / 64) as usize % bloom_words];
        assert_ne!(word & 1 << (hash % 64), 0);
        assert_ne!(word & 1 << ((hash >> shift) % 64), 0);
        let mut at = heads[hash as usize % buckets] as usize;
        assert!(at >= first);
        loop {
            let entry = chains[at - first];
            if entry | 1 == hash | 1 && at == symbol.index().0 {
                break;
            }
            assert_eq!(entry & 1, 0, "{}", symbol.name().unwrap());
            at += 1;
        }
    }
    assert_eq!(defined, 101);
    assert_eq!(chains.len(), defined);
}
#[test]
fn the_most_constraining_visibility_of_a_name_applies() {
    let shared = shared_interface();
    let main = |visibility: &str| {
        object(&format!(
            "{START}{visibility} value\nmov eax, dword ptr [rip+value]\n"
        ))
    };
    let definition = object(".data\n.globl value\nvalue: .quad 4\n");
    for (visibility, exported) in [(".globl", true), (".hidden", false)] {
        let exe = export_link(&[main(visibility), definition.clone(), shared.clone()]).unwrap();
        let file = object::File::parse(exe.bytes.as_slice()).unwrap();
        assert_eq!(
            file.dynamic_symbols().any(|s| s.name().unwrap() == "value"),
            exported,
            "{visibility}"
        );
    }
    // A hidden reference binds inside the executable. A weak one is zero even
    // when a shared library or another reference could provide a lookup.
    let optional = object(
        ".data\n.globl field\nfield: .quad optional, value\n.weak optional, value\n.hidden optional, value\n",
    );
    let plain = object(".data\n.quad optional\n.weak optional\n");
    let exe = link(&[object(START), optional, plain, shared.clone()]).unwrap();
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    let field = value(&file, "field");
    assert_eq!(word(&exe.bytes, field), 0);
    assert_eq!(word(&exe.bytes, field + 8), 0);
    assert!(!file.dynamic_symbols().any(|s| s.is_undefined()));
    assert!(
        link(&[main(".hidden"), shared])
            .unwrap_err()
            .contains("non-default visibility undefined symbol `value`")
    );
}
#[test]
fn defined_symbols_name_addresses_and_other_definitions() {
    let main = object(
        ".text\n.globl _start\n_start: ret\n.globl own\nown: ret\n.data\n.globl uses\nuses: .quad fixed, alias, own, chained\n",
    );
    let member = object(".data\n.globl target\ntarget: .quad 1, 2\n");
    let archive = archive(&[("target.o", member)]);
    let options = |defined: &[(&str, &str)]| elf::Options {
        defined: defined
            .iter()
            .map(|&(name, value)| (name.to_owned(), value.to_owned()))
            .collect(),
        gc_sections: true,
        undefined: vec!["uses".into()],
        ..Default::default()
    };
    let link = |defined: &[(&str, &str)]| {
        link_with("main.o", &[main.clone(), archive.clone()], options(defined))
    };
    let definitions = [
        ("fixed", "0x1234"),
        ("alias", "target + 8"),
        ("own", "_start"),
        ("chained", "alias-8"),
    ];
    let bytes = link(&definitions).unwrap().bytes;
    let file = object::File::parse(bytes.as_slice()).unwrap();
    let uses = value(&file, "uses");
    let target = value(&file, "target");
    let words = [0, 8, 16, 24].map(|at| word(&bytes, uses + at));
    assert_eq!(words, [0x1234, target + 8, value(&file, "_start"), target]);
    for (value, message) in [
        ("missing", "undefined symbol"),
        ("1 +", "expected an address"),
    ] {
        let error = link(&[definitions[0], ("alias", value)]).unwrap_err();
        assert!(
            error.contains(message) || error.contains("no input object defines"),
            "{error}"
        );
    }
}
#[test]
fn undefined_symbols_without_references_need_no_definition() {
    let exe = link(&[object(&format!("{START}.globl nowhere, _DYNAMIC\n"))]).unwrap();
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    assert!(file.symbols().all(|s| s.name().unwrap() != "nowhere"));
}
#[test]
fn strong_archive_definition_overrides_tentative_common() {
    let common = object(".text\n.globl _start\n_start:\nret\n.comm shared,8,8\n");
    let strong = object(".data\n.p2align 3\n.globl shared\nshared:\n.quad 42\n");
    let exe = link(&[common, archive(&[("strong.o", strong)])]).unwrap();
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    assert_eq!(word(&exe.bytes, value(&file, "shared")), 42);
}

#[test]
fn omitted_symbol_addresses_remain_lazy_and_errors_follow_relocation_order() {
    let source = ".text\n.globl _start\n_start: ret\n\
        .section .debug_info,\"\",@progbits\n\
        .globl omitted\nomitted: .byte 0\n\
        .globl another\nanother: .byte 0\n";
    assert!(link(&[object(source)]).is_ok());
    for (first, second) in [("omitted", "another"), ("another", "omitted")] {
        assert_eq!(
            link(&[object(&format!(
                "{source}.data\n.quad _start,_start,{first},{second}\n"
            ))])
            .unwrap_err(),
            format!("fixture.o: fixture.o: reference to omitted section for `{first}`")
        );
    }
}

#[test]
fn tls_template_and_x86_offsets() {
    for (zero_only, kind) in [false, true]
        .into_iter()
        .flat_map(|zero| [17u32, 18, 21, 22, 23].map(|kind| (zero, kind)))
    {
        let mut input = object(&format!(
            ".text\n.globl _start\n_start: ret\n{}\n.section .tbss,\"awT\",@nobits\n.balign 32\n.globl zero_tls\n.type zero_tls,@tls_object\nzero_tls: .zero 40\n.data\n.globl tls_offset\ntls_offset: .quad zero_tls\n",
            if zero_only {
                ""
            } else {
                ".section .tdata,\"awT\",@progbits\n.balign 16\n.globl init_tls\n.type init_tls,@tls_object\ninit_tls: .long 73"
            }
        ));
        let f = object::File::parse(input.as_slice()).unwrap();
        let (at, _) = f
            .section_by_name(".rela.data")
            .unwrap()
            .file_range()
            .unwrap();
        // Keep the symbol index, replace ABS64 with TPOFF64.
        input[at as usize + 8..at as usize + 12].copy_from_slice(&kind.to_le_bytes());
        let exe = link(&[input]).unwrap();
        let f = object::File::parse(exe.bytes.as_slice()).unwrap();
        let phnum = u16::from_le_bytes(exe.bytes[56..58].try_into().unwrap());
        let header = (0..usize::from(phnum))
            .map(|i| &exe.bytes[64 + i * 56..64 + (i + 1) * 56])
            .find(|h| u32::from_le_bytes(h[..4].try_into().unwrap()) == 7)
            .unwrap();
        let field = |at| u64::from_le_bytes(header[at..at + 8].try_into().unwrap());
        assert_eq!(field(48), 32);
        assert_eq!(field(8) % 32, 0);
        assert_eq!(field(32), if zero_only { 0 } else { 4 });
        assert_eq!(field(40), if zero_only { 40 } else { 72 });
        let offset = value(&f, "zero_tls");
        assert_eq!(offset, if zero_only { 0 } else { 32 });
        let expected = if matches!(kind, 17 | 21) {
            offset as i64
        } else {
            -64
        };
        let actual = if kind == 22 {
            let got = f.section_by_name(".got.tls").unwrap();
            let at = file_at(&exe.bytes, value(&f, "tls_offset"));
            let delta = i32::from_le_bytes(exe.bytes[at..at + 4].try_into().unwrap());
            assert_eq!(
                (value(&f, "tls_offset") as i64 + i64::from(delta)) as u64,
                got.address()
            );
            word(&exe.bytes, got.address()) as i64
        } else if matches!(kind, 21 | 23) {
            word(&exe.bytes, value(&f, "tls_offset")) as i32 as i64
        } else {
            word(&exe.bytes, value(&f, "tls_offset")) as i64
        };
        assert_eq!(actual, expected, "relocation {kind}, zero-only {zero_only}");
        assert_eq!(
            f.section_by_name(".tbss").unwrap().kind(),
            object::SectionKind::UninitializedTls
        );
    }
}

#[test]
fn aarch64_tls_local_exec_template_offset() {
    // Build an ELF64 fixture with an ADD instruction and a symbol relocation,
    // then select AArch64 and its local-exec relocation explicitly.
    for (kind, expected) in [
        (549u32, 0x91400000u32),
        (550, 0x91008000),
        (551, 0x91008000),
    ] {
        let mut input = object(
            ".text\n.globl _start\n_start: .quad zero_tls\n.section .tbss,\"awT\",@nobits\n.balign 32\n.globl zero_tls\n.type zero_tls,@tls_object\nzero_tls: .zero 8\n",
        );
        let f = object::File::parse(input.as_slice()).unwrap();
        let (rela, _) = f
            .section_by_name(".rela.text")
            .unwrap()
            .file_range()
            .unwrap();
        let (text, _) = f.section_by_name(".text").unwrap().file_range().unwrap();
        input[18..20].copy_from_slice(&183u16.to_le_bytes());
        input[rela as usize + 8..rela as usize + 12].copy_from_slice(&kind.to_le_bytes());
        input[text as usize..text as usize + 4].copy_from_slice(&0x91000000u32.to_le_bytes());
        let exe = link_with(
            "tls-arm.o",
            &[input],
            elf::Options {
                machine: elf::Machine::Aarch64,
                ..Default::default()
            },
        )
        .unwrap();
        let f = object::File::parse(exe.bytes.as_slice()).unwrap();
        assert_eq!(word(&exe.bytes, value(&f, "_start")) as u32, expected);
    }
}

#[test]
fn absent_weak_direct_addresses_bind_zero_without_losing_dynamic_lookups() {
    let shared = shared_interface();
    let main = object(
        ".text\n.globl _start\n_start: mov eax, offset absent\nmov rax, qword ptr [rip+absent@GOTPCREL]\nret\n.weak absent\n.data\n.globl fields\nfields: .long absent+3\n.quad absent+7\n",
    );
    let exe = link(&[main, shared.clone()]).unwrap();
    let f = object::File::parse(exe.bytes.as_slice()).unwrap();
    let text = f.section_by_name(".text").unwrap().data().unwrap();
    assert_eq!(&text[1..5], &[0; 4]);
    let fields = value(&f, "fields");
    assert_eq!(word(&exe.bytes, fields) as u32, 3);
    assert_eq!(word(&exe.bytes, fields + 4), 7);
    assert!(!f.dynamic_symbols().any(|s| s.name().unwrap() == "absent"));
    let got = f.section_by_name(".got").unwrap();
    assert_eq!(got.data().unwrap(), &[0; 8]);

    for kind in [object::elf::R_X86_64_32S, object::elf::R_X86_64_PC32] {
        let mut input = object(
            ".text\n.globl _start\n_start: ret\n.data\n.globl field\nfield: .long absent+3\n.weak absent\n",
        );
        let f = object::File::parse(input.as_slice()).unwrap();
        let at = f
            .section_by_name(".rela.data")
            .unwrap()
            .file_range()
            .unwrap()
            .0 as usize;
        input[at + 8..at + 12].copy_from_slice(&kind.to_le_bytes());
        let exe = link(&[input, shared.clone()]).unwrap();
        let f = object::File::parse(exe.bytes.as_slice()).unwrap();
        let field = value(&f, "field");
        let expected = if kind == object::elf::R_X86_64_PC32 {
            3u64.wrapping_sub(field)
        } else {
            3
        };
        assert_eq!(word(&exe.bytes, field) as u32, expected as u32);
    }

    // A provided weak function has an address, its stub's.
    let provided =
        object(".text\n.globl _start\n_start: mov eax, offset answer\nret\n.weak answer\n");
    let exe = link(&[provided, shared.clone()]).unwrap();
    let f = object::File::parse(exe.bytes.as_slice()).unwrap();
    let text = f.section_by_name(".text").unwrap().data().unwrap();
    assert_eq!(
        u64::from(u32::from_le_bytes(text[1..5].try_into().unwrap())),
        f.section_by_name(".plt").unwrap().address()
    );
    let strong = object(".text\n.globl _start\n_start: mov eax, offset absent\nret\n");
    assert!(
        link(&[strong, shared.clone()])
            .unwrap_err()
            .contains("undefined symbol")
    );
    let pic = object(
        ".text\n.globl _start\n_start: mov rax, qword ptr [rip+absent@GOTPCREL]\nret\n.weak absent\n",
    );
    let exe = link(&[pic, shared]).unwrap();
    let f = object::File::parse(exe.bytes.as_slice()).unwrap();
    assert!(
        f.dynamic_symbols()
            .any(|s| s.name().unwrap() == "absent" && s.is_weak())
    );
}

#[test]
fn extended_output_section_indexes_round_trip() {
    use std::fmt::Write;
    let mut source = String::from(".text\n.globl _start\n_start: ret\n");
    for i in 0..256_000 {
        writeln!(source, ".section .large{i},\"aw\",@progbits\n.byte 1").unwrap();
        if matches!(i, 0xfefe | 0xfeff | 0xffef | 0xfff0 | 0xffff | 0x10000) {
            writeln!(
                source,
                ".globl boundary_{i}\nboundary_{i}: .quad 7\nlocal_{i}: .byte 1"
            )
            .unwrap();
        }
    }
    source.push_str(".section .dynamic,\"aw\",@progbits\n.quad 0,0\n.section .data.last,\"aw\",@progbits\n.globl last_section\nlast_section: .quad 7\n.globl absolute\n.set absolute, 65521\n");
    let exe = export_link(&[object(&source), shared_interface()]).unwrap();
    let f = object::File::parse(exe.bytes.as_slice()).unwrap();
    let symbol = f
        .symbols()
        .find(|s| s.name().unwrap() == "last_section")
        .unwrap();
    assert!(symbol.section_index().unwrap().0 >= 0xff00);
    for symbol in f.symbols().filter(|s| {
        s.name().unwrap().starts_with("boundary_") || s.name().unwrap().starts_with("local_")
    }) {
        let index = symbol.section_index().unwrap();
        let section = f.section_by_index(index).unwrap();
        assert!(section.name().unwrap().starts_with(".large"));
        assert!(symbol.address() >= section.address());
        assert!(symbol.address() < section.address() + section.size());
    }
    assert!(f.section_by_name(".symtab_shndx").is_some());
    assert!(f.section_by_name(".dynsym_shndx").is_some());
    assert_eq!(
        f.dynamic_symbols()
            .find(|s| s.name().unwrap() == "last_section")
            .unwrap()
            .section_index(),
        symbol.section_index()
    );
    assert_eq!(
        f.symbols()
            .find(|s| s.name().unwrap() == "absolute")
            .unwrap()
            .section(),
        object::SymbolSection::Absolute
    );
}
