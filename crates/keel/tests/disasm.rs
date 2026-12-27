use std::process::Command;

fn invoke(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_keel"))
        .args(args)
        .env("PATH", "")
        .output()
        .unwrap()
}

#[test]
fn disassembles_aarch64_macho_and_elf_without_external_tools() {
    let dir = std::env::temp_dir().join(format!("keel-disasm-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("input.s");
    std::fs::write(&source, ".text\n.globl entry\nentry:\nstp x29, x30, [sp, #-16]!\nmov x29, sp\nadd x0, x0, #1\nldp x29, x30, [sp], #16\nret\n.byte 0x12, 0x34\n").unwrap();
    for (format, target) in [
        ("macho", "aarch64-apple-darwin"),
        ("elf", "aarch64-unknown-linux-gnu"),
    ] {
        let object = dir.join(format!("{format}.o"));
        let result = invoke(&[
            "asm",
            "--target",
            target,
            source.to_str().unwrap(),
            "-o",
            object.to_str().unwrap(),
        ]);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let result = invoke(&["disasm", object.to_str().unwrap()]);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let text = String::from_utf8(result.stdout).unwrap();
        assert!(text.contains("0000000000000000 <entry>:"), "{text}");
        assert!(
            text.contains("fd 7b bf a9  stp x29, x30, [sp, #-16]!"),
            "{text}"
        );
        assert!(text.contains("add x0, x0, #1"), "{text}");
        assert!(
            text.contains("0000000000000014: 12 34        .byte 0x12, 0x34"),
            "{text}"
        );
        let output = dir.join(format!("{format}.txt"));
        let result = invoke(&[
            "disasm",
            object.to_str().unwrap(),
            "-o",
            output.to_str().unwrap(),
        ]);
        assert!(result.status.success());
        assert_eq!(std::fs::read_to_string(output).unwrap(), text);
    }
    let bad = dir.join("bad.o");
    std::fs::write(&bad, b"not an object").unwrap();
    let result = invoke(&["disasm", bad.to_str().unwrap()]);
    assert!(!result.status.success());
    let x86 = dir.join("x86.o");
    std::fs::write(
        &source,
        ".text\n.globl xentry\nxentry:\nmov rax,rbx\nlgdt [rax]\nret\n.byte 0x62,0xff,0xc3\n",
    )
    .unwrap();
    let result = invoke(&[
        "asm",
        "--target",
        "x86_64-unknown-linux-gnu",
        source.to_str().unwrap(),
        "-o",
        x86.to_str().unwrap(),
    ]);
    assert!(result.status.success());
    let result = invoke(&["disasm", x86.to_str().unwrap()]);
    assert!(result.status.success());
    let text = String::from_utf8_lossy(&result.stdout);
    assert!(text.contains("<xentry>:"), "{text}");
    assert!(text.contains("mov rax, rbx"), "{text}");
    assert!(text.contains("lgdt tbyte ptr [rax]"), "{text}");
    assert!(text.contains("ret"), "{text}");
    assert!(text.contains(".byte 0x62, 0xff, 0xc3"), "{text}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn thumb_mapping_symbols_bound_instructions_and_keep_literal_pools_as_data() {
    use object::write::{Object, Symbol, SymbolSection};
    use object::{
        Architecture, BinaryFormat, Endianness, SectionKind, SymbolFlags, SymbolKind, SymbolScope,
    };

    let mut image = Object::new(BinaryFormat::Elf, Architecture::Arm, Endianness::Little);
    let text = image.add_section(Vec::new(), b".text".to_vec(), SectionKind::Text);
    image.append_section_data(
        text,
        &[
            0x00, 0xbf, // nop
            0x45, 0xee, 0x85, 0x2a, // vmla.f32 s5, s11, s10
            0xbf, 0xf3, // truncated 32-bit instruction before the pool
            0x20, 0xbf, 0x40, 0xbf, // data that looks like WFE and SEV
            0x70, 0x47, 0x70, 0x47, // A32 code
            0x70, 0x47, // bx lr
            0x0c, 0xbf, // ite eq
            0x01, 0x21, // moveq r1, #1 (no flags inside IT)
            0x45, 0xee, 0x85, 0x2a, // vmlane.f32 s5, s11, s10
            0x01, 0x21, // movs r1, #1
            0xbf, 0xf3, 0x01, // truncated wide instruction at section end
        ],
        2,
    );
    let symbol = |name: &str, value, kind| Symbol {
        name: name.as_bytes().to_vec(),
        value,
        size: 0,
        kind,
        scope: SymbolScope::Compilation,
        weak: false,
        section: SymbolSection::Section(text),
        flags: SymbolFlags::None,
    };
    for (name, value, kind) in [
        ("$t", 16, SymbolKind::Label),
        ("entry", 1, SymbolKind::Text),
        ("$d.1", 8, SymbolKind::Label),
        ("$a", 12, SymbolKind::Label),
        ("$t.0", 0, SymbolKind::Label),
        ("resume", 17, SymbolKind::Text),
    ] {
        image.add_symbol(symbol(name, value, kind));
    }
    let unmarked = image.add_section(Vec::new(), b".unmarked".to_vec(), SectionKind::Text);
    image.append_section_data(unmarked, &[0x70, 0x47], 2);

    let path = std::env::temp_dir().join(format!("keel-thumb-{}.o", std::process::id()));
    let disassemble = |image: &Object<'_>| {
        std::fs::write(&path, image.write().unwrap()).unwrap();
        let result = invoke(&["disasm", path.to_str().unwrap()]);
        std::fs::remove_file(&path).unwrap();
        result
    };
    let result = disassemble(&image);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let listing = String::from_utf8(result.stdout).unwrap();
    assert!(!listing.contains("<$"), "{listing}");
    for expected in [
        "0000000000000000 <entry>:",
        "0000000000000002: 45 ee 85 2a  vmla.f32 s5, s11, s10",
        "0000000000000006: bf f3        .byte 0xbf, 0xf3",
        "0000000000000008: 20 bf 40 bf  .byte 0x20, 0xbf, 0x40, 0xbf",
        "000000000000000c: 70 47 70 47  .byte 0x70, 0x47, 0x70, 0x47",
        "0000000000000010 <resume>:",
        "0000000000000010: 70 47        bx lr",
        "0000000000000012: 0c bf        ite eq",
        "0000000000000014: 01 21        moveq r1, #1",
        "0000000000000016: 45 ee 85 2a  vmlane.f32 s5, s11, s10",
        "000000000000001a: 01 21        movs r1, #1",
        "000000000000001c: bf f3 01     .byte 0xbf, 0xf3, 0x01",
        ".unmarked:\n  0000000000000000: 70 47        .byte 0x70, 0x47",
    ] {
        assert!(
            listing.contains(expected),
            "missing {expected:?} in {listing}"
        );
    }

    image.add_symbol(symbol("$t.bad", 8, SymbolKind::Label));
    let result = disassemble(&image);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("conflicting Arm mappings"));
}
