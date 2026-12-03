use object::{Object, ObjectSection, ObjectSymbol, RelocationFlags, RelocationTarget};

#[test]
fn preserves_elf_names_visibility_common_sizes_and_data() {
    let bytes = keel_asm::assemble_elf_object(
        r#"
.text
.global LinuxName
.hidden LinuxName
.type LinuxName, %function
LinuxName: mov x0, #42; ret // same-line statements
.size LinuxName, .-LinuxName
.weak optional
.data
.asciz "hello, /* not a comment */; // world"
.byte -128, 255
.hword 65535
.xword 0xffffffffffffffff
.comm common, 32, 16
"#,
    )
    .unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    assert_eq!(file.architecture(), object::Architecture::Aarch64);
    let symbol = file.symbol_by_name("LinuxName").unwrap();
    assert_eq!(symbol.size(), 8);
    assert!(symbol.is_global());
    assert_eq!(symbol.kind(), object::SymbolKind::Text);
    assert_eq!(
        symbol.flags(),
        object::SymbolFlags::Elf {
            st_info: 18,
            st_other: 2
        }
    );
    let common = file.symbol_by_name("common").unwrap();
    assert!(common.is_common());
    assert_eq!(common.size(), 32);
    assert_eq!(common.address(), 16);
    let data = file.section_by_name(".data").unwrap().data().unwrap();
    assert!(data.starts_with(b"hello, /* not a comment */; // world\0\x80\xff\xff\xff"));
    assert_eq!(&data[data.len() - 8..], &[255; 8]);
}
#[test]
fn rejects_truncation_duplicate_definitions_and_invalid_sections() {
    for source in [
        ".byte 256",
        ".byte -129",
        ".word 0x100000000",
        ".xword 0x10000000000000000",
        "a: ret\na: ret",
        ".bss\n.word 1",
        ".data\nret",
        ".section .x,\"awx\",%progbits\n.balign 3",
        ".ascii \"unterminated",
        "/* unterminated",
    ] {
        assert!(keel_asm::assemble_elf_object(source).is_err(), "{source}");
    }
}
fn text(object: &[u8]) -> Vec<u8> {
    let file = object::File::parse(object).unwrap();
    let text = file.section_by_name(".text").unwrap();
    text.data().unwrap().to_vec()
}
/// Each `.text` relocation's offset, type, symbol and addend.
fn relocations(object: &[u8]) -> Vec<(u64, u32, String, i64)> {
    let file = object::File::parse(object).unwrap();
    let text = file.section_by_name(".text").unwrap();
    let mut relocations: Vec<_> = text
        .relocations()
        .map(|(offset, r)| {
            let RelocationTarget::Symbol(symbol) = r.target() else {
                panic!("relocation without a symbol")
            };
            let RelocationFlags::Elf { r_type } = r.flags() else {
                panic!("not ELF")
            };
            let name = file.symbol_by_index(symbol).unwrap().name().unwrap();
            (offset, r_type, name.to_owned(), r.addend())
        })
        .collect();
    relocations.sort();
    relocations
}
fn compare(source: &str) {
    let temp = crate::common::Temp::new();
    let (input, reference) = (temp.0.join("input.s"), temp.0.join("reference.o"));
    std::fs::write(&input, source).unwrap();
    crate::common::run(
        std::process::Command::new("clang")
            .args(["--target=aarch64-unknown-linux-gnu", "-c"])
            .arg(&input)
            .arg("-o")
            .arg(&reference),
    );
    let reference = std::fs::read(reference).unwrap();
    let actual = keel_asm::assemble_elf_object(source).unwrap();
    assert_eq!(text(&actual), text(&reference));
    assert_eq!(relocations(&actual), relocations(&reference));
}

#[test]
fn instruction_bytes_match_clang_aarch64_elf() {
    compare(
        ".text\nmov x0, #42\nadd x1, x0, #17\nsub x2, x1, x0\nstp x29, x30, [sp, #-16]!\nmov x29, sp\nldr x3, [x1, #8]\nstr w2, [sp, #8]\nfadd d0, d1, d2\nadd v0.4s, v1.4s, v2.4s\nfcvt h0, d1\nldp x29, x30, [sp], #16\nret\n",
    );
}
#[test]
fn gnu_source_syntax_matches_clang() {
    compare(
        r##"# 1 "source.S"
  # comment
.text
.macro two register, value=1
  mov x\register, #\value ; add x\register, x\register, #\value
.endm
first : second: third: nop // comment
1: b 1b
cbz x0, 1f
two 3
two 4, 5
1:
.if 1
nop
.else
unknown
.endif
.rept 2
nop; nop
.endr
.set value, 3
.hword value, 4
.xword value, third-first
.dword 5
"##,
    );
}
#[test]
fn symbol_operands_match_clang() {
    compare(
        "adrp x0, symbol\nldr w0, [x0, #:lo12:symbol]\nadd x0, x0, #:lo12:symbol+4\nldrb w0, [x0, :lo12:symbol]\nldr q0, [x0, :lo12:symbol]\nprfm pldl1keep, [x0, :lo12:symbol]\nadrp x0, :got:symbol\nldr x0, [x0, #:got_lo12:symbol]\nprfm pldl1keep, symbol\nldr x2, symbol\nb.eq symbol\ncbz x0, symbol\ntbz w1, #3, symbol\nadr x0, symbol\nb symbol\nbl symbol-4\nb #8\nb .\nb . + 8\nb.eq .-4\nadr x0, .\n",
    );
}
#[test]
fn optional_instructions_match_macho() {
    let features = keel_asm::TargetFeatures::apple_m5();
    for cases in [
        include_str!("../numeric-cases.txt"),
        include_str!("../neon-cases.txt"),
        include_str!("../sme-cases.txt"),
    ] {
        let source: Vec<_> = cases
            .lines()
            .filter(|line| !line.starts_with('#'))
            .map(|line| line.split_once('\t').unwrap().1)
            .collect();
        let source = source.join("\n");
        assert_eq!(
            text(&keel_asm::assemble_elf_object_with_features(&source, features).unwrap()),
            keel_asm::assemble_with_features(&source, features)
                .unwrap()
                .text
        );
    }
}
#[test]
fn cfi_accepts_every_register_name() {
    let source = |registers: [&str; 4]| {
        let [fp, lr, d8, sp] = registers;
        format!(
            "f: .cfi_startproc\n.cfi_def_cfa {fp}, 16\n.cfi_offset {lr}, -8\n.cfi_offset {d8}, -16\n.cfi_def_cfa_register {sp}\nret\n.cfi_endproc\n"
        )
    };
    let numbers = keel_asm::assemble_elf_object(&source(["29", "30", "72", "31"])).unwrap();
    for registers in [
        ["w29", "w30", "b8", "wsp"],
        ["x29", "x30", "d8", "sp"],
        ["fp", "lr", "v8", "sp"],
    ] {
        let named = keel_asm::assemble_elf_object(&source(registers)).unwrap();
        assert_eq!(named, numbers, "{registers:?}");
    }
    for register in ["x31", "d32", "96", "rax"] {
        let source = source([register, "x30", "d8", "sp"]);
        assert!(
            keel_asm::assemble_elf_object(&source).is_err(),
            "{register}"
        );
    }
}
#[test]
fn binary_inputs_come_from_the_resolver() {
    let source = ".incbin \"blob\", 1\n";
    let object = keel_asm::assemble_elf_object_with_binary_inputs(
        source,
        keel_asm::TargetFeatures::default(),
        &mut |name| Ok(name.as_bytes().to_vec()),
    )
    .unwrap();
    assert_eq!(text(&object), b"lob");
    assert!(keel_asm::assemble_elf_object(source).is_err());
}
#[test]
fn instructions_align_their_section() {
    let bytes = keel_asm::assemble_elf_object(
        ".text\nnop\n.ascii \"text\"\n.section .init.text,\"ax\",%progbits\nret\n.data\n.byte 1\n",
    )
    .unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    let align = |name| file.section_by_name(name).unwrap().align();
    assert_eq!(
        [align(".text"), align(".init.text"), align(".data")],
        [4, 4, 1]
    );
}
