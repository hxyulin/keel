use keel_asm::thumb::assemble;
use object::{
    Architecture, BinaryFormat, FileFlags, Object, ObjectKind, ObjectSection, ObjectSymbol,
    RelocationFlags, RelocationTarget, SymbolKind, elf,
};

#[test]
fn thumb_calls_preserve_the_thumb_state_and_the_rel_addend() {
    let bytes = assemble(
        r#"
.syntax unified
.text
.thumb
.global entry
.type entry,%function
.thumb_func
entry: movs r1, #255
  adds r0, #1
  subs r0, #0
  cmp r0, #7
  adds r1, r2, r3
  subs r6, r5, r4
  mov r4, lr
  mov lr, r4
  mov r12, r9
  movw r5, #0xabcd
  movt lr, #0x78fe
  nop
loop:
  bl add
  bl ext @ linked by the caller
  bne loop
  b exit
.thumb_func
add:
  bx lr
exit:
  bkpt #7
  bl add
  .inst.n 0xb650
  .inst.w 0xe8004770
"#,
    )
    .unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    assert_eq!(file.format(), BinaryFormat::Elf);
    assert_eq!(file.architecture(), Architecture::Arm);
    assert_eq!(file.kind(), ObjectKind::Relocatable);
    assert!(!file.is_64());
    assert!(file.is_little_endian());
    assert!(matches!(
        file.flags(),
        FileFlags::Elf {
            e_flags: elf::EF_ARM_EABI_VER5,
            ..
        }
    ));
    let text = file.section_by_name(".text").unwrap();
    // Halfwords from the LLVM integrated assembler for Cortex-M7.
    let reference = [
        0x21ff_u16, 0x3001, 0x3800, 0x2807, 0x18d1, 0x1b2e, 0x4674, 0x46a6, 0x46cc, 0xf64a, 0x35cd,
        0xf6c7, 0x0efe, 0xbf00, 0xf000, 0xf804, 0xf7ff, 0xfffe, 0xd1fa, 0xe000, 0x4770, 0xbe07,
        0xf7ff, 0xfffc, 0xb650, 0xe800, 0x4770,
    ]
    .map(u16::to_le_bytes);
    assert_eq!(text.data().unwrap(), reference.as_flattened());
    for (name, address, global, kind) in [
        ("$t", 0, false, SymbolKind::Unknown),
        ("entry", 1, true, SymbolKind::Text),
        ("loop", 28, false, SymbolKind::Unknown),
        ("add", 41, false, SymbolKind::Text),
    ] {
        let symbol = file.symbol_by_name(name).unwrap();
        assert_eq!(symbol.section_index(), Some(text.index()));
        assert_eq!(symbol.address(), address, "{name}");
        assert_eq!(symbol.is_global(), global, "{name}");
        assert_eq!(symbol.kind(), kind, "{name}");
    }

    let mut calls = text.relocations();
    let (offset, call) = calls.next().unwrap();
    assert_eq!(offset, 32);
    assert_eq!(call.flags(), RelocationFlags::Elf { r_type: 10 });
    assert!(call.has_implicit_addend());
    let ext = file.symbol_by_name("ext").unwrap();
    assert!(ext.is_undefined());
    assert_eq!(call.target(), RelocationTarget::Symbol(ext.index()));
    assert!(calls.next().is_none());
}

#[test]
fn conditional_branches_count_halfwords_from_the_thumb_pc() {
    let conditions = [
        "eq", "ne", "cs", "cc", "mi", "pl", "vs", "vc", "hi", "ls", "ge", "lt", "gt", "le",
    ];
    for (index, condition) in conditions.iter().enumerate() {
        let bytes = assemble(&format!("here: b{condition} here")).unwrap();
        let file = object::File::parse(bytes.as_slice()).unwrap();
        let text = file.section_by_name(".text").unwrap();
        assert_eq!(text.data().unwrap(), [0xfe, 0xd0 | index as u8]);
    }
    for (branch, forward, backward) in [("bne", 128, 126), ("b", 1024, 1022)] {
        let forward_source = |n| format!("{branch} far\n{}far: nop", "nop\n".repeat(n));
        let backward_source = |n| format!("far: {}{branch} far", "nop\n".repeat(n));
        assert!(assemble(&forward_source(forward)).is_ok());
        assert_eq!(assemble(&forward_source(forward + 1)).unwrap_err().line, 1);
        assert!(assemble(&backward_source(backward)).is_ok());
        assert_eq!(
            assemble(&backward_source(backward + 1)).unwrap_err().line,
            backward + 2
        );
    }
}

#[test]
fn invalid_operands_and_unsupported_directives_are_diagnosed_at_their_source() {
    for statement in [
        "movs r8, #1",
        "movs r2, #256",
        "cmp r1, #-1",
        "adds r0, r1, r8",
        "mov r4, pc",
        "mov sp, r0",
        "movw lr, #65536",
        "movt r2, #0x10000",
        "bkpt #256",
        "nop junk",
        "bx pc",
        "b missing",
        "bl +4",
        "bl r0 + 1",
        "bl",
        "b 1",
        "entry:",
        ".thumb_func",
        ".type entry, %object",
        ".arm",
        ".inst.n 0xe800",
        ".inst.w 0xe7ffffff",
        ".inst.w 0x100000000",
        ".word 0",
        ".data extra",
        ".global",
        ".syntax divided",
        "not_an_instruction",
    ] {
        let err = assemble(&format!("entry: nop\n{statement}")).unwrap_err();
        assert_eq!(err.line, 2, "{statement} yielded {err}");
    }
}

#[test]
fn stack_memory_arithmetic_and_it_match_llvm_halfwords() {
    let bytes = assemble(
        r#"
.syntax unified
.thumb
.text
.global invoke
.thumb_func
invoke:
  push {r4,r5,r6,r7,lr}
  sub sp,#508
  str r3, [sp,#1020]
  ldr r2, [sp,#4]
  add r3, sp,#1020
  ldr r0, [pc,#12]
  str r1, [r2,#124]
  ldr r3, [r4]
  strb r0, [r1,#31]
  ldrb r2, [r3,#5]
  strh r4, [r5,#62]
  ldrh r6, [r7,#10]
  ldrb r2, [r3,r5]
  strh r4, [r5,r6]
  cmp r7, r1
  muls r3, r5, r3
  ands r0, r1
  orrs r1, r4
  eors r2, r3
  ite eq
  moveq r2,#1
  movne r2,#0
  ittee ne
  addne r4, #3
  strne r1, [sp,#8]
  subeq r1, r2, r3
  ldreq r5, [r6]
  it ge
  movwge r0, #0xabcd
  add sp,#508
  pop {r4-r7,pc}
"#,
    )
    .unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    let text = file.section_by_name(".text").unwrap();
    let reference = [
        0xb5f0_u16, 0xb0ff, 0x93ff, 0x9a01, 0xabff, 0x4803, 0x67d1, 0x6823, 0x77c8, 0x795a, 0x87ec,
        0x897e, 0x5d5a, 0x53ac, 0x428f, 0x436b, 0x4008, 0x4321, 0x405a, 0xbf0c, 0x2201, 0x2200,
        0xbf19, 0x3403, 0x9102, 0x1ad1, 0x6835, 0xbfa8, 0xf64a, 0x30cd, 0xb07f, 0xbdf0,
    ]
    .map(u16::to_le_bytes);
    assert_eq!(text.data().unwrap(), reference.as_flattened());
}

#[test]
fn writable_sections_and_split_addresses_use_arm_rel_records() {
    let bytes = assemble(
        r#"
.syntax unified
.thumb
.text
.global load
.thumb_func
load:
  movw r1, #:lower16:other
  movt r1, #:upper16:other
  movw r4, #:lower16:counter
  movt r4, #:upper16:counter
  bx lr
.data
.byte 255,2
.p2align 2
.type table,%object
.global table
table: .word other, load, -1
  .zero 2
.bss
.balign 8
.type counter,%object
counter: .space 12
"#,
    )
    .unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    let text = file.section_by_name(".text").unwrap();
    let data = file.section_by_name(".data").unwrap();
    let bss = file.section_by_name(".bss").unwrap();
    let reference = [
        0xf240_u16, 0x0100, 0xf2c0, 0x0100, 0xf240, 0x0400, 0xf2c0, 0x0400, 0x4770,
    ]
    .map(u16::to_le_bytes);
    assert_eq!(text.data().unwrap(), reference.as_flattened());
    assert_eq!(
        data.data().unwrap(),
        [
            255, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255, 0, 0
        ]
    );
    assert_eq!(data.align(), 4);
    assert_eq!(bss.align(), 8);
    assert_eq!(bss.size(), 12);
    assert_eq!(bss.kind(), object::SectionKind::UninitializedData);
    assert!(bss.file_range().is_none());
    for (name, addr, global, section) in [
        ("table", 4, true, data.index()),
        ("counter", 0, false, bss.index()),
    ] {
        let symbol = file.symbol_by_name(name).unwrap();
        assert_eq!(symbol.address(), addr);
        assert_eq!(symbol.kind(), SymbolKind::Data);
        assert_eq!(symbol.is_global(), global);
        assert_eq!(symbol.section_index(), Some(section));
    }
    let external = file.symbol_by_name("other").unwrap();
    assert!(external.is_undefined());
    assert!(external.is_global());
    let relocations = |section: &object::Section<'_, '_>| {
        section
            .relocations()
            .map(|(offset, rel)| {
                assert!(rel.has_implicit_addend());
                let RelocationTarget::Symbol(index) = rel.target() else {
                    panic!("missing symbol")
                };
                let RelocationFlags::Elf { r_type } = rel.flags() else {
                    panic!("expected ELF")
                };
                (
                    offset,
                    r_type,
                    file.symbol_by_index(index).unwrap().name().unwrap(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        relocations(&text),
        [
            (0, 47, "other"),
            (4, 48, "other"),
            (8, 47, "counter"),
            (12, 48, "counter")
        ]
    );
    assert_eq!(relocations(&data), [(4, 2, "other"), (8, 2, "load")]);
}

#[test]
fn unsupported_data_accesses_and_unpredictable_it_forms_are_errors() {
    for bad in [
        ".data; code: movs r0,#1",
        ".bss; .word 0x1234",
        ".data; .byte 256",
        ".data; .balign 3",
        ".bss; .p2align 32",
        ".data; .word 4294967296",
        ".data; .space 4294967295",
        ".data; .byte 1; .word target",
        "bl symbol; .data; symbol: .word 0",
        ".type obj,%object; bl obj",
        "movw r0,#:upper16:ptr",
        "movt r2,#:lower16:ptr",
        "movt r2,#:upper16:ptr+1",
        "push {}",
        "pop {lr}",
        "push {pc}",
        "push {r3-r2}",
        "push {r2,r1-r3}",
        "pop {r8}",
        "ldr r0,[sp,#1024]",
        "strh r1,[r2,#1]",
        "ldr r1,[r2,#128]",
        "str r0,[pc]",
        "strb r8,[r2]",
        "ldr r1,[r0,]",
        "ldr r1,[r0],#4",
        "sub sp,#512",
        "adds sp,#4",
        "lsls r8,r1",
        "sxtb r1,r8",
        "it eq; lslseq r0, r1",
        "it eq; bneeq target; target: nop",
        "it eq; movweq.n r0,#7",
        "itt eq; b.neq target; nopeq; target: nop",
        "muls r1,r2,r3",
        "it eq",
        "it ne; moveq r0,#0",
        "it eq; movseq r0,#1",
        "ite eq; bxeq lr; nopne",
        "it al; nopal",
        "it eq; it ne; nopne",
        "itt eq; popeq {pc}; nopeq",
        "it eq; .inst.n 0xbf00",
    ] {
        assert!(assemble(bad).is_err(), "{bad}");
    }
}

#[test]
fn shifts_and_extensions_keep_low_register_operand_order_inside_it() {
    let bytes = assemble(
        r#"
.syntax unified
.thumb
lsls r1,r2
lsrs r3,r4
asrs r5,r6
sxtb r1,r2
sxth r3,r4
uxtb r5,r6
uxth r7,r0
itttt lo
lsllo r1,r2
lsrlo r3,r4
asrlo r5,r6
sxtblo r1,r2
itttt hs
sxthhs r3,r4
uxtbhs r5,r6
uxthhs r7,r0
bxhs lr
"#,
    )
    .unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    let expected = [
        0x4091_u16, 0x40e3, 0x4135, 0xb251, 0xb223, 0xb2f5, 0xb287, 0xbf3f, 0x4091, 0x40e3, 0x4135,
        0xb251, 0xbf21, 0xb223, 0xb2f5, 0xb287, 0x4770,
    ]
    .map(u16::to_le_bytes);
    assert_eq!(
        file.section_by_name(".text").unwrap().data().unwrap(),
        expected.as_flattened()
    );
}

#[test]
fn section_switches_preserve_offsets_and_only_text_padding_uses_nops() {
    let bytes = assemble(
        r#"
.text
.global run
run: b done
.data
.byte 1
.global odd
odd: .byte -1
.bss
.zero 3
.text
.p2align 3
done: bx lr
.data
.balign 4
.word 0x12345678
.bss
.balign 8
slot: .space 4
"#,
    )
    .unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    let text = file.section_by_name(".text").unwrap();
    assert_eq!(text.align(), 8);
    assert_eq!(
        text.data().unwrap(),
        [2, 0xe0, 0, 0xbf, 0, 0xbf, 0, 0xbf, 0x70, 0x47]
    );
    assert_eq!(
        file.section_by_name(".data").unwrap().data().unwrap(),
        [1, 0xff, 0, 0, 0x78, 0x56, 0x34, 0x12]
    );
    assert_eq!(file.section_by_name(".bss").unwrap().size(), 12);
    assert_eq!(file.symbol_by_name("slot").unwrap().address(), 8);
    let odd = file.symbol_by_name("odd").unwrap();
    assert_eq!(odd.kind(), SymbolKind::Data);
    assert_eq!(odd.address(), 1);
}

#[test]
fn an_object_with_only_globals_does_not_require_a_code_mapping() {
    let bytes = assemble(".global a, b; .data; a: .word b; .bss; b: .zero 4").unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    assert!(file.section_by_name(".text").is_none());
    assert!(file.symbol_by_name("$t").is_none());
    for name in ["a", "b"] {
        let symbol = file.symbol_by_name(name).unwrap();
        assert!(symbol.is_global());
        assert_eq!(symbol.kind(), SymbolKind::Data);
        assert_eq!(symbol.address(), 0);
    }
}

#[test]
fn division_keeps_the_three_register_fields_in_llvm_order() {
    let bytes = assemble(
        r#"
        sdiv r0, r1, r2
        udiv r3, r4, r5
        sdiv r12, lr, r8
        udiv lr, r10, r0
        ite ge
        sdivge r7, r4, r2
        udivlt r8, r11, lr
    "#,
    )
    .unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    let expected = [
        0xfb91_u16, 0xf0f2, 0xfbb4, 0xf3f5, 0xfb9e, 0xfcf8, 0xfbba, 0xfef0, 0xbfac, 0xfb94, 0xf7f2,
        0xfbbb, 0xf8fe,
    ]
    .map(u16::to_le_bytes);
    assert_eq!(
        file.section_by_name(".text").unwrap().data().unwrap(),
        expected.as_flattened()
    );
    for bad in [
        "sdiv sp,r0,r1",
        "udiv r0,pc,r2",
        "udiv r1,r2,sp",
        "sdiv r1,r2",
        "it eq; sdiveq.n r1,r2,r3",
    ] {
        assert!(assemble(bad).is_err(), "{bad}");
    }
}

#[test]
fn signed_abs32_addends_are_stored_in_the_relocated_words() {
    let bytes = assemble(
        r#"
        .global divide
        divide: bx lr
        .data
        .word external+4, external-0x10, divide + 2, external - 8
        .word external+2147483647, external-2147483648
    "#,
    )
    .unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    let data = file.section_by_name(".data").unwrap();
    let expected = [4, -16, 2, -8, i32::MAX, i32::MIN].map(i32::to_le_bytes);
    assert_eq!(data.data().unwrap(), expected.as_flattened());
    assert_eq!(data.relocations().count(), expected.len());
    for (i, (offset, rel)) in data.relocations().enumerate() {
        let name = if i == 2 { "divide" } else { "external" };
        let target = file.symbol_by_name(name).unwrap();
        assert_eq!(offset, i as u64 * 4);
        assert_eq!(rel.target(), RelocationTarget::Symbol(target.index()));
        assert_eq!(
            rel.flags(),
            RelocationFlags::Elf {
                r_type: elf::R_ARM_ABS32
            }
        );
        assert!(rel.has_implicit_addend());
    }
    for bad in [
        "name+2147483648",
        "name-2147483649",
        "name+",
        "name++4",
        "name+other",
        "name-4-8",
    ] {
        assert!(assemble(&format!(".data; .word {bad}")).is_err(), "{bad}");
    }
}

#[test]
fn literal_loads_preserve_the_word_aligned_pc_when_text_is_relocated() {
    for (source, alignment) in [
        ("ldr r0, [sp]", 2),
        ("ldr r0, [pc, #0]; nop; nop; nop", 4),
        ("nop; ldr r1, [PC]", 4),
        (".balign 16; ldr r2, [pc]", 16),
    ] {
        let bytes = assemble(source).unwrap();
        let file = object::File::parse(bytes.as_slice()).unwrap();
        assert_eq!(
            file.section_by_name(".text").unwrap().align(),
            alignment,
            "{source}"
        );
    }
}

#[test]
fn aligned_marker_labels_retain_their_empty_sections_alignment() {
    let bytes =
        assemble(".text; .balign 32; code:; .data; .balign 32; data:; .bss; .balign 32; bss:")
            .unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    for name in ["data", "bss", "code"] {
        let symbol = file.symbol_by_name(name).unwrap();
        let section = file
            .section_by_index(symbol.section_index().unwrap())
            .unwrap();
        assert_eq!(section.size(), 0, "{name}");
        assert_eq!(section.align(), 32, "{name}");
    }
    assert!(file.symbol_by_name("$t").is_none());
}

#[test]
fn undefined_symbols_keep_their_declared_elf_types() {
    let bytes =
        assemble(".type f,%function; .type obj,%object; bl untyped; .data; .word f, obj, untyped")
            .unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    for (name, kind) in [
        ("f", SymbolKind::Text),
        ("obj", SymbolKind::Data),
        ("untyped", SymbolKind::Unknown),
    ] {
        let symbol = file.symbol_by_name(name).unwrap();
        assert!(symbol.is_undefined() && symbol.is_global(), "{name}");
        assert_eq!(symbol.kind(), kind, "{name}");
        assert_eq!(symbol.address(), 0, "{name}");
    }
}

#[test]
fn numeric_prefixes_do_not_introduce_signed_digits_or_another_addend() {
    for value in ["var-0+4", "var+0x+10", "0x+10", "0b+1", "-+4", "0+7"] {
        assert!(
            assemble(&format!(".data; .word {value}")).is_err(),
            "{value}"
        );
    }
    assert!(assemble("movs r0, #0x+10").is_err());
    assemble("movs r0, #+10; .data; .word +10").unwrap();
}

#[test]
fn only_hard_float_objects_request_vfp_arguments() {
    let bytes = assemble(".eabi_attribute 28, 1\nbx lr").unwrap();
    let file = object::File::parse(&*bytes).unwrap();
    let attrs = file.section_by_name(".ARM.attributes").unwrap();
    assert_eq!(
        attrs.kind(),
        object::SectionKind::Elf(object::elf::SHT_ARM_ATTRIBUTES)
    );
    assert_eq!(
        attrs.data().unwrap(),
        b"A\x19\0\0\0aeabi\0\x01\x0f\0\0\0\x06\x0d\x07M\x09\x02\x0a\x08\x1c\x01"
    );
    let bytes = assemble("bx lr").unwrap();
    assert!(
        object::File::parse(&*bytes)
            .unwrap()
            .section_by_name(".ARM.attributes")
            .is_none()
    );
}
