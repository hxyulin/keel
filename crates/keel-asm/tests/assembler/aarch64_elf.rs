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
fn clang(source: &str) -> Vec<u8> {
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
    std::fs::read(reference).unwrap()
}
fn compare(source: &str) -> Vec<u8> {
    let reference = clang(source);
    let actual = keel_asm::assemble_elf_object(source).unwrap();
    assert_eq!(text(&actual), text(&reference));
    assert_eq!(relocations(&actual), relocations(&reference));
    actual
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
fn shifted_jump_tables_use_final_label_offsets_and_logical_shifts() {
    let source = r#"
.text
.Lbase: nop
.Lnext: ret
.section .rodata
.word (.Lnext-.Lbase)>>2
.byte (.Lend-.Lbase) >> 2, (.Lend-.Lnext+4)>>2, (.Lbase-.Lbase+8)>>2
.hword (.Lend-.Lbase)>>1
.xword (.Lbase-.Lnext)>>2
.text
.p2align 4
.Lend: ret
"#;
    let table = |bytes: &[u8]| {
        let file = object::File::parse(bytes).unwrap();
        let section = file.section_by_name(".rodata").unwrap();
        assert_eq!(section.relocations().count(), 0);
        section.data().unwrap().to_vec()
    };
    let actual = keel_asm::assemble_elf_object(source).unwrap();
    assert_eq!(table(&actual), table(&clang(source)));
    for bad in [
        ".word (.Lbase-.Lnext)>>2",
        ".byte (.Lnext-.Lbase+1020)>>2",
        ".word (.Lnext-.Lbase)>>64",
        ".word (missing-.Lbase)>>2",
        ".word (.Lnext)>>2",
        ".data\n.Lother: .word (.Lnext-.Lother)>>2",
    ] {
        assert!(
            keel_asm::assemble_elf_object(&format!("{source}{bad}\n")).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn local_exec_tls_addends_and_symbols_match_clang() {
    let bytes = compare(
        r#"
add x0, x0, :tprel_hi12:sym
add x0, x0, :tprel_lo12_nc:sym
add w1, w2, #:tprel_hi12:sym+4098
add w1, w2, :tprel_lo12_nc:sym-8
add sp, sp, #:tprel_hi12:.Lvar+8
add sp, sp, :tprel_lo12_nc:.Lvar+8
.section .tdata,"awT",%progbits
.word 42
.Lvar: .word 1
"#,
    );
    let file = object::File::parse(bytes.as_slice()).unwrap();
    let external = file.symbol_by_name("sym").unwrap();
    let local = file.symbol_by_name(".Lvar").unwrap();
    assert!(external.is_undefined() && external.is_global());
    assert!(local.is_local() && local.address() == 4);
    for symbol in [external, local] {
        assert_eq!(symbol.kind(), object::SymbolKind::Tls);
    }
    for bad in [
        "sub x0, x0, :tprel_hi12:sym",
        "add x0, x0, :tprel_hi12:sym, lsl #12",
        "add x0, x0, :tprel_lo12_nc:sym, lsl #0",
        "add x0, x0, :tprel_hi12:sym-other",
        "add x0, x0, :tprel_lo12_nc:sym+0x8000000000000000",
    ] {
        assert!(keel_asm::assemble_elf_object(bad).is_err(), "{bad}");
    }
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[test]
fn jump_table_selects_local_exec_tls_in_each_thread() {
    // Cross a 4 KiB boundary so both TLS relocations must include the addend.
    let bytes = keel_asm::assemble_elf_object(
        r#"
.text
.global select_slot
.type select_slot, %function
select_slot:
    .cfi_startproc
    .cfi_same_value x19
    hint #0
    cmp w0, #2
    bhs .Lmissing
    adrp x1, .Ltable
    add x1, x1, :lo12:.Ltable
    ldr w2, [x1, w0, uxtw #2]
    adr x1, .Lbase
    add x1, x1, x2, lsl #2
    br x1
.Lbase:
    mrs x0, tpidr_el0
    add x0, x0, :tprel_hi12:slots
    add x0, x0, :tprel_lo12_nc:slots
    ret
.Lfar:
    mrs x0, tpidr_el0
    add x0, x0, :tprel_hi12:slots+4100
    add x0, x0, :tprel_lo12_nc:slots+4100
    ret
.Lmissing:
    mov x0, #0
    ret
    .cfi_endproc
.size select_slot, .-select_slot
.section .rodata
.p2align 2
.Ltable:
    .word (.Lfar-.Lbase)>>2, (.Lbase-.Lbase)>>2
.section .note.GNU-stack,"",%progbits
"#,
    )
    .unwrap();
    let temp = crate::common::Temp::new();
    std::fs::write(temp.0.join("dispatch.o"), bytes).unwrap();
    std::fs::write(
        temp.0.join("driver.c"),
        r#"
#include <assert.h>
#include <pthread.h>
_Thread_local int slots[1026] = { [0] = 7, [1025] = 11 };
extern int *select_slot(unsigned);
static void *check(void *unused) {
    assert(select_slot(0) == &slots[1025] && select_slot(1) == slots);
    assert(!select_slot(2));
    assert(*select_slot(0) == 11 && *select_slot(1) == 7);
    *select_slot(0) = 42;
    return 0;
}
int main(void) {
    check(0);
    slots[1025] = 99;
    pthread_t thread;
    assert(!pthread_create(&thread, 0, check, 0));
    assert(!pthread_join(thread, 0));
    assert(slots[1025] == 99);
}
"#,
    )
    .unwrap();
    crate::common::run(std::process::Command::new("cc").current_dir(&temp.0).args([
        "-pthread",
        "driver.c",
        "dispatch.o",
        "-o",
        "driver",
    ]));
    crate::common::run(&mut std::process::Command::new(temp.0.join("driver")));
}

#[test]
fn branch_aliases_and_hint_immediates_match_clang() {
    compare(
        "bne .Lnext\nhint #2\n.Lnext: beq .-4\nBHS external\nbcs external\n\
         blo external\nbcc external\nbmi external\nbpl external\nbvs external\nbvc external\n\
         bhi external\nbls external\nbge external\nblt external\nbgt external\nble external\n\
         bal external\nbnv external\nhint #0\nhint 127\nblr x0\nret\n",
    );
    for bad in [
        "bzz label",
        "bne #2",
        "beq #1048576",
        "hint",
        "hint #-1",
        "hint #128",
    ] {
        assert!(keel_asm::assemble_elf_object(bad).is_err(), "{bad}");
    }
}

#[test]
fn same_value_cfi_matches_clang() {
    let source =
        ".cfi_startproc\n.cfi_same_value x19\nnop\n.cfi_same_value 72\nret\n.cfi_endproc\n";
    let temp = crate::common::Temp::new();
    let path = temp.0.join("frame.o");
    let rules = |bytes: &[u8]| {
        std::fs::write(&path, bytes).unwrap();
        let output = crate::common::dwarfdump()
            .arg("--eh-frame")
            .arg(&path)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .filter(|line| line.contains("DW_CFA_") && !line.contains("DW_CFA_nop"))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let actual = rules(&keel_asm::assemble_elf_object(source).unwrap());
    assert_eq!(
        actual
            .iter()
            .filter(|s| s.contains("DW_CFA_same_value"))
            .count(),
        2
    );
    assert_eq!(actual, rules(&clang(source)));
    for bad in [
        ".cfi_same_value x19",
        ".cfi_startproc\n.cfi_same_value x31\n.cfi_endproc",
        ".cfi_startproc\n.cfi_same_value x19, x20\n.cfi_endproc",
    ] {
        assert!(keel_asm::assemble_elf_object(bad).is_err(), "{bad}");
    }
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
