use super::{object, shared_interface};
use keel_link::{Input, elf};
use object::{Object, ObjectSection, ObjectSymbol};

fn pie(machine: elf::Machine) -> elf::Options {
    elf::Options {
        machine,
        pie: true,
        ..Default::default()
    }
}

fn link(objects: &[(&str, &[u8])], options: elf::Options) -> Result<Vec<u8>, keel_link::Error> {
    let inputs = objects
        .iter()
        .map(|&(name, bytes)| Input { name, bytes })
        .collect::<Vec<_>>();
    elf::link(&inputs, options).map(|e| e.bytes)
}

/// `.rela.dyn` records as (offset, symbol, type, addend).
fn dynamic_relocations(file: &object::File<'_>) -> Vec<(u64, u32, u32, i64)> {
    let data = file.section_by_name(".rela.dyn").unwrap().data().unwrap();
    data.as_chunks::<24>()
        .0
        .iter()
        .map(|r| {
            let info = u64::from_le_bytes(r[8..16].try_into().unwrap());
            (
                u64::from_le_bytes(r[..8].try_into().unwrap()),
                (info >> 32) as u32,
                info as u32,
                i64::from_le_bytes(r[16..].try_into().unwrap()),
            )
        })
        .collect()
}

fn dynamic_tag(file: &object::File<'_>, tag: u32) -> Option<u64> {
    let data = file.section_by_name(".dynamic").unwrap().data().unwrap();
    data.as_chunks::<16>().0.iter().find_map(|entry| {
        (u64::from_le_bytes(entry[..8].try_into().unwrap()) == u64::from(tag))
            .then(|| u64::from_le_bytes(entry[8..].try_into().unwrap()))
    })
}

fn address(file: &object::File<'_>, name: &str) -> u64 {
    file.symbols()
        .find(|s| s.name() == Ok(name))
        .unwrap()
        .address()
}

#[test]
fn pie_relocates_pointers_and_got_slots_into_the_image() {
    let main = object(
        ".text\n.globl _start\n_start:\nmov rax,qword ptr [rip+local@GOTPCREL]\nmov rcx,qword ptr [rip+value@GOTPCREL]\nret\n.data\n.globl local\nlocal: .quad 7\npointer: .quad local+8\nimported: .quad value\nabsent: .quad missing\n.weak missing\n",
    );
    let shared = shared_interface();
    let bytes = link(
        &[("main.o", &main), ("libvalue.so", &shared)],
        elf::Options {
            relax_got: false,
            ..pie(elf::Machine::X86_64)
        },
    )
    .unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    assert_eq!(u16::from_le_bytes(bytes[16..18].try_into().unwrap()), 3);
    assert_eq!(
        dynamic_tag(&file, object::elf::DT_FLAGS_1),
        Some(u64::from(object::elf::DF_1_PIE))
    );
    let local = address(&file, "local");
    let got = file.section_by_name(".got").unwrap();
    let object::SectionFlags::Elf { sh_flags } = got.flags() else {
        unreachable!()
    };
    assert_ne!(sh_flags & u64::from(object::elf::SHF_WRITE), 0);
    let relocations = dynamic_relocations(&file);
    let relative = relocations
        .iter()
        .filter(|r| r.2 == object::elf::R_X86_64_RELATIVE)
        .map(|r| (r.0, r.1, r.3))
        .collect::<Vec<_>>();
    // The local GOT slot and the data pointer; the absent weak pointer stays 0.
    assert_eq!(
        relative,
        [
            (got.address(), 0, local as i64),
            (address(&file, "pointer"), 0, local as i64 + 8),
        ]
    );
    assert!(
        relocations
            .iter()
            .any(|r| r.0 == address(&file, "imported") && r.2 == object::elf::R_X86_64_64)
    );
    // A PIE needs the loader even without libraries.
    let alone = object(".text\n.globl _start\n_start: ret\n.data\np: .quad _start\n");
    let bytes = link(&[("alone.o", &alone)], pie(elf::Machine::X86_64)).unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    assert!(file.section_by_name(".interp").is_some());
    assert_eq!(dynamic_relocations(&file).len(), 1);
}

#[test]
fn static_pie_starts_without_an_interpreter_or_a_relocated_got() {
    let main = object(
        ".text\n.globl _start\n_start:\nmov rdi,qword ptr [rip+local@GOTPCREL]\ncall qword ptr [rip+run@GOTPCREL]\njmp qword ptr [rip+run@GOTPCREL]\n.globl run\nrun: ret\n.data\n.globl local\nlocal: .quad __ehdr_start\n",
    );
    let options = elf::Options {
        no_interpreter: true,
        ..pie(elf::Machine::X86_64)
    };
    let bytes = link(&[("main.o", &main)], options).unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    assert!(file.section_by_name(".interp").is_none());
    // Startup code takes the header's address as the load bias.
    assert_eq!(address(&file, "__ehdr_start"), 0);
    let text = file.section_by_name(".text").unwrap();
    let code = text.data().unwrap();
    let target = |field: usize| {
        let field_bytes = code[field..field + 4].try_into().unwrap();
        (text.address() + field as u64 + 4)
            .wrapping_add_signed(i32::from_le_bytes(field_bytes).into())
    };
    assert_eq!(code[..3], [0x48, 0x8d, 0x3d]);
    assert_eq!(target(3), address(&file, "local"));
    assert_eq!(code[7..9], [0x67, 0xe8]);
    assert_eq!(target(9), address(&file, "run"));
    assert_eq!(code[13..15], [0x67, 0xe9]);
    assert_eq!(target(15), address(&file, "run"));
}

#[test]
fn pie_rejects_absolute_fields_the_loader_cannot_relocate() {
    for (source, message) in [
        (
            ".text\n.globl _start\n_start: mov eax, offset _start\nret\n",
            "against `_start` in `.text`",
        ),
        (
            ".text\n.globl _start\n_start: ret\n.section .rodata\n.quad _start\n",
            "in `.rodata`",
        ),
        // Section symbols have no name, so the target section names them.
        (
            ".text\n.globl _start\n_start: ret\n.section .rodata\n.quad .Lstring\n.section .rodata.strings,\"a\"\n.Lstring: .string \"x\"\n",
            "against `.rodata.strings`",
        ),
    ] {
        let main = object(source);
        let error = link(&[("main.o", &main)], pie(elf::Machine::X86_64))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(message) && error.contains("-fPIE"),
            "{error}"
        );
        link(&[("main.o", &main)], elf::Options::default()).unwrap();
    }
}

#[test]
fn aarch64_pie_uses_aarch64_relative() {
    let main = keel_asm::assemble_elf_object(
        ".text\n.globl _start\n_start:\nadrp x0, local\nadd x0, x0, :lo12:local\nret\n.data\n.p2align 3\nlocal: .quad 1\npointer: .quad local\n",
    )
    .unwrap();
    let bytes = link(&[("main.o", &main)], pie(elf::Machine::Aarch64)).unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    assert_eq!(u16::from_le_bytes(bytes[16..18].try_into().unwrap()), 3);
    assert_eq!(
        dynamic_relocations(&file),
        [(
            address(&file, "pointer"),
            0,
            object::elf::R_AARCH64_RELATIVE,
            address(&file, "local") as i64
        )]
    );
    let narrow =
        keel_asm::assemble_elf_object(".text\n.globl _start\n_start: ret\n.data\n.word _start\n")
            .unwrap();
    assert!(
        link(&[("narrow.o", &narrow)], pie(elf::Machine::Aarch64))
            .unwrap_err()
            .to_string()
            .contains("-fPIE")
    );
}
