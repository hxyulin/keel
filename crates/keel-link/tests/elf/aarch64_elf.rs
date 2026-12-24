use keel_link::{Input, archive, elf};
use object::{Object, ObjectSection, ObjectSymbol};

const START: &str = include_str!("../fixtures/aarch64/start.s");
const HELPER: &str = include_str!("../fixtures/aarch64/helper.s");
fn options() -> elf::Options {
    elf::Options {
        machine: elf::Machine::Aarch64,
        ..Default::default()
    }
}
fn build() -> Vec<u8> {
    let start = keel_asm::assemble_elf_object(START).unwrap();
    let helper = keel_asm::assemble_elf_object(HELPER).unwrap();
    let library = archive::build(
        &[Input {
            name: "helper.o",
            bytes: &helper,
        }],
        archive::Target::Aarch64LinuxGnu,
    )
    .unwrap();
    elf::link(
        &[
            Input {
                name: "start.o",
                bytes: &start,
            },
            Input {
                name: "helper.a",
                bytes: &library,
            },
        ],
        options(),
    )
    .unwrap()
    .bytes
}
#[test]
fn links_aarch64_objects_and_archives_on_any_host() {
    let bytes = build();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    assert_eq!(file.architecture(), object::Architecture::Aarch64);
    assert_eq!(file.kind(), object::ObjectKind::Executable);
    assert!(file.entry() != 0);
    assert!(file.section_by_name(".bss").unwrap().size() >= 32);
    assert_eq!(file.symbol_by_name("shared").unwrap().size(), 16);
}
#[test]
fn rejects_wrong_architecture_and_unsupported_directives() {
    let arm = keel_asm::assemble_elf_object(START).unwrap();
    assert!(
        elf::link(
            &[Input {
                name: "arm.o",
                bytes: &arm
            }],
            Default::default()
        )
        .unwrap_err()
        .contains("x86-64")
    );
    for source in [
        ".cfi_startproc",
        ".section .group,\"aG\",%progbits",
        ".arch armv9-a",
    ] {
        assert!(keel_asm::assemble_elf_object(source).is_err(), "{source}");
    }
    let bad = keel_asm::assemble_elf_object(".global _start\n_start: bl missing\n").unwrap();
    assert!(
        elf::link(
            &[Input {
                name: "bad.o",
                bytes: &bad
            }],
            options()
        )
        .unwrap_err()
        .contains("undefined symbol")
    );
}
#[test]
fn rejects_out_of_range_or_misaligned_relocations() {
    for instruction in [
        "b target+134217728",
        "bl target+2",
        "ldr x0, [x0, :lo12:target+1]",
    ] {
        let source = format!(".text\n.global _start, target\n_start: {instruction}\ntarget: ret\n");
        let bytes = keel_asm::assemble_elf_object(&source).unwrap();
        let error = elf::link(
            &[Input {
                name: "overflow.o",
                bytes: &bytes,
            }],
            options(),
        )
        .unwrap_err();
        assert!(
            error.contains("overflow") || error.contains("misalignment"),
            "{error}"
        );
    }
}
#[test]
fn executes_on_native_arm_linux() {
    if !cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        keel_test_support::skip!("requires AArch64 Linux");
    }
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::temp_dir().join(format!("keel-aarch64-elf-{}", std::process::id()));
    std::fs::write(&path, build()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let result = keel_test_support::run_written(&path).map(|output| output.status);
    std::fs::remove_file(&path).unwrap();
    assert_eq!(result.unwrap().code(), Some(42));
}

#[test]
fn direct_data_references_use_a_copy_relocation() {
    let provider = keel_asm::assemble_elf_object(
        ".text\n.globl _start\n_start: ret\n.data\n.p2align 3\n.globl value\n.type value,%object\n.size value,8\nvalue: .quad 42\n.section .dynamic,\"aw\",%progbits\n.quad 0,0\n",
    )
    .unwrap();
    let mut library = elf::link(
        &[Input {
            name: "provider.o",
            bytes: &provider,
        }],
        options(),
    )
    .unwrap()
    .bytes;
    // Turn the executable into a shared-library interface, as the x86-64
    // tests do: ET_DYN, a dynamic symbol table and a real `.dynamic`.
    let f = object::File::parse(library.as_slice()).unwrap();
    let dynamic = f.section_by_name(".dynamic").unwrap().index().0;
    let symbols = f.section_by_name(".symtab").unwrap().index().0;
    let strings = f.section_by_name(".strtab").unwrap().index().0;
    let shoff = u64::from_le_bytes(library[40..48].try_into().unwrap()) as usize;
    library[16..18].copy_from_slice(&3u16.to_le_bytes());
    library[shoff + symbols * 64 + 4..shoff + symbols * 64 + 8]
        .copy_from_slice(&11u32.to_le_bytes());
    library[shoff + dynamic * 64 + 4..shoff + dynamic * 64 + 8]
        .copy_from_slice(&6u32.to_le_bytes());
    library[shoff + dynamic * 64 + 40..shoff + dynamic * 64 + 44]
        .copy_from_slice(&(strings as u32).to_le_bytes());
    library[shoff + dynamic * 64 + 56..shoff + dynamic * 64 + 64]
        .copy_from_slice(&16u64.to_le_bytes());
    let main = keel_asm::assemble_elf_object(
        ".text\n.globl _start\n_start:\nadrp x0, value\nldr x1, [x0, :lo12:value]\nret\n",
    )
    .unwrap();
    let exe = elf::link(
        &[
            Input {
                name: "main.o",
                bytes: &main,
            },
            Input {
                name: "libvalue.so",
                bytes: &library,
            },
        ],
        options(),
    )
    .unwrap();
    let f = object::File::parse(exe.bytes.as_slice()).unwrap();
    let copy = f.section_by_name(".dynbss").unwrap();
    assert_eq!(copy.size(), 8);
    let symbol = f
        .dynamic_symbols()
        .find(|s| s.name().unwrap() == "value")
        .unwrap();
    assert!(!symbol.is_undefined());
    assert_eq!(symbol.address(), copy.address());
    let rela = f.section_by_name(".rela.dyn").unwrap().data().unwrap();
    assert!(rela.as_chunks::<24>().0.iter().any(|r| {
        u64::from_le_bytes(r[..8].try_into().unwrap()) == copy.address()
            && u64::from_le_bytes(r[8..16].try_into().unwrap()) as u32
                == object::elf::R_AARCH64_COPY
    }));
    // ADRP selects the copy's page and the load its low 12 bits.
    let text = f.section_by_name(".text").unwrap();
    let code = text.data().unwrap();
    let adrp = u32::from_le_bytes(code[..4].try_into().unwrap());
    let page = ((adrp >> 29 & 3) | (adrp >> 3 & 0x1f_fffc)) as u64;
    assert_eq!(
        (text.address() & !0xfff) + (page << 12),
        copy.address() & !0xfff
    );
    let ldr = u32::from_le_bytes(code[4..8].try_into().unwrap());
    assert_eq!(u64::from(ldr >> 10 & 0xfff) * 8, copy.address() & 0xfff);
}

#[test]
fn erratum_843419_moves_the_affected_load_out_of_line() {
    let link = |skip: u64, between: &str, fix: bool| {
        let object = keel_asm::assemble_elf_object(&format!(
            ".text\n.globl _start\n_start:\nret\n.skip {}\nadrp x0, value\nldr x1, [x1]\n{between}\nldr x2, [x0, :lo12:value]\nret\n.data\n.globl value\nvalue: .xword 42\n",
            skip - 4
        ))
        .unwrap();
        let input = Input {
            name: "erratum.o",
            bytes: &object,
        };
        let options = elf::Options {
            fix_cortex_a53_843419: fix,
            ..options()
        };
        elf::link(&[input], options).unwrap().bytes
    };
    let section = |bytes: &[u8], name: &str| {
        let file = object::File::parse(bytes).unwrap();
        file.section_by_name(name)
            .map(|s| (s.address(), s.data().unwrap().to_vec()))
    };
    let word = |bytes: &[u8], at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    // The target of the `b` at `at` in a section.
    let target = |(address, code): &(u64, Vec<u8>), at: usize| {
        let word = word(code, at);
        assert_eq!(word >> 26, 0b000101);
        (address + at as u64).wrapping_add_signed(i64::from((word << 6) as i32 >> 4))
    };
    for (skip, between, load) in [
        (0xff8, "nop", 0xff8 + 12),
        (0xffc, "nop", 0xffc + 12),
        (0xffc, "", 0xffc + 8),
    ] {
        let plain = link(skip, between, false);
        let fixed = link(skip, between, true);
        let (_, original) = section(&plain, ".text").unwrap();
        let text = section(&fixed, ".text").unwrap();
        let patch = section(&fixed, ".text_843419").unwrap();
        assert_eq!(patch.1.len(), 8);
        assert_eq!(word(&patch.1, 0), word(&original, load));
        assert_eq!(target(&text, load), patch.0);
        assert_eq!(target(&patch, 4), text.0 + load as u64 + 4);
    }
    for (skip, between) in [(0xff4, "nop"), (0xffc, "ret"), (0xffc, "nop\nnop")] {
        let fixed = link(skip, between, true);
        assert_eq!(
            section(&fixed, ".text"),
            section(&link(skip, between, false), ".text")
        );
        assert!(section(&fixed, ".text_843419").unwrap().1.is_empty());
    }
}
