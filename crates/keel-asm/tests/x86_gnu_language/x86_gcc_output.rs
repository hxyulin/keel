//! Forms in unmodified GCC output that GNU as accepts: CET and TLS
//! instruction spellings, prefixes the instruction does not take, ELF
//! visibility, CFI escapes, floating data and GCC's DWARF 5 line directives.
use keel_asm::x86::assemble_object;
use object::{Object, ObjectSection, ObjectSymbol, RelocationTarget};
use std::sync::atomic::{AtomicUsize, Ordering};

fn gnu(source: &str) -> Vec<u8> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "keel-gcc-output-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("input.s");
    let output = dir.join("output.o");
    std::fs::write(&input, source).unwrap();
    let run = keel_test_support::gnu_as()
        .expect("callers check for GNU as")
        .command()
        .arg("--64")
        .arg(&input)
        .arg("-o")
        .arg(&output)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{source}\n{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let bytes = std::fs::read(output).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    bytes
}

/// A relocation as (offset, type, symbol, addend).
type Relocation = (u64, u32, String, i64);

/// Section bytes and relocations.
fn section(object: &[u8], name: &str) -> (Vec<u8>, Vec<Relocation>) {
    let file = object::File::parse(object).unwrap();
    let section = file.section_by_name(name).unwrap();
    let relocations = section
        .relocations()
        .map(|(offset, r)| {
            let object::RelocationFlags::Elf { r_type } = r.flags() else {
                unreachable!()
            };
            let RelocationTarget::Symbol(index) = r.target() else {
                unreachable!()
            };
            let symbol = file.symbol_by_index(index).unwrap();
            (
                offset,
                r_type,
                symbol.name().unwrap().to_owned(),
                r.addend(),
            )
        })
        .collect();
    (section.data().unwrap().to_vec(), relocations)
}

#[test]
fn gcc_instruction_spellings_match_gnu() {
    if keel_test_support::gnu_as().is_none() {
        keel_test_support::skip!(keel_test_support::NO_GNU_AS);
    }
    // CET markers and switch tables, `rep bsf` for tzcnt-compatible code,
    // AMD's `rep ret`, and the general dynamic, local dynamic, descriptor and
    // initial exec TLS sequences.
    let source = r#".att_syntax prefix
.text
f:
    endbr64
    endbr32
    notrack jmp *%rax
    rep bsfq %r9, %rdx
    rep bsfl %ecx, %ecx
    rep ret
    data16 leaq x@tlsgd(%rip), %rdi
    .value 0x6666
    rex64 call __tls_get_addr@PLT
    leaq x@tlsld(%rip), %rdi
    call __tls_get_addr@PLT
    leaq x@dtpoff(%rax), %rdx
    movl x@dtpoff(%rax), %eax
    leaq x@tlsdesc(%rip), %rax
    movq x@gottpoff(%rip), %rax
.section .tbss,"awT",@nobits
x: .zero 4
"#;
    assert_eq!(
        section(&assemble_object(source).unwrap(), ".text"),
        section(&gnu(source), ".text")
    );
}

#[test]
fn floating_data_and_tls_offsets_match_gnu() {
    if keel_test_support::gnu_as().is_none() {
        keel_test_support::skip!(keel_test_support::NO_GNU_AS);
    }
    // GCC describes a TLS variable's location with `x@dtpoff` in DWARF.
    let source = r#".data
.float 1.5, -0.1, 3.4028235e38, 1e-45
.single 0f3.0, inf
.double 2.25, 0.1, -1e-300, 0d1e308
.quad x@dtpoff
.long x@dtpoff
.section .tbss,"awT",@nobits
x: .zero 4
"#;
    assert_eq!(
        section(&assemble_object(source).unwrap(), ".data"),
        section(&gnu(source), ".data")
    );
}

#[test]
fn every_elf_visibility_reaches_st_other() {
    let source =
        ".text\n.globl a, b, c, d\n.internal a\n.hidden b\n.protected c\na: b: c: d: ret\n";
    let bytes = assemble_object(source).unwrap();
    let file = object::File::parse(&*bytes).unwrap();
    for (name, visibility) in [("a", 1), ("b", 2), ("c", 3), ("d", 0)] {
        let symbol = file.symbol_by_name(name).unwrap();
        let object::SymbolFlags::Elf { st_other, .. } = symbol.flags() else {
            unreachable!()
        };
        assert_eq!(st_other, visibility, "{name}");
    }
}

#[test]
fn cfi_escape_appends_raw_call_frame_instructions() {
    // GCC's frame for a function that realigns its stack: CFA and a saved
    // register as DWARF expressions on %r10 and %rbp.
    let escape = [0x0f, 0x03, 0x76, 0x58, 0x06];
    let saved = [0x10, 0x06, 0x02, 0x76, 0x00];
    let source = format!(
        ".att_syntax prefix\n.text\nf:\n.cfi_startproc\npushq %rbp\n.cfi_escape {}\n.cfi_escape {}\npopq %rbp\nret\n.cfi_endproc\n",
        escape.map(|b| format!("{b:#x}")).join(","),
        saved.map(|b| format!("{b:#x}")).join(",")
    );
    let bytes = assemble_object(&source).unwrap();
    let (frame, _) = section(&bytes, ".eh_frame");
    let expected = [&escape[..], &saved[..]].concat();
    assert!(
        frame.windows(expected.len()).any(|w| w == expected),
        "{frame:x?}"
    );
    assert!(assemble_object(".text\n.cfi_startproc\n.cfi_escape 0x100\n.cfi_endproc\n").is_err());
}

#[test]
fn gcc_dwarf5_line_directives_assemble() {
    // GCC names the root file again as file 1 and locates code in it, writes
    // its own `.debug_line_str` strings, and numbers location views.
    let source = r#".file "a.c"
.text
.file 0 "/w" "/w/a.c"
f:
.file 1 "/w/a.c"
.loc 1 1 1 view -0
.loc 1 2 1 view .LVU1
nop
.file 2 "/usr/include/b.h"
.loc 2 3 1 view .LVU2
ret
.section .debug_line_str,"MS",@progbits,1
.LASF0: .string "/w/a.c"
.data
.quad .LVU1, .LVU2
"#;
    let bytes = assemble_object(source).unwrap();
    let (strings, _) = section(&bytes, ".debug_line_str");
    assert!(strings.starts_with(b"/w/a.c\0"), "{strings:x?}");
    // Two locations at one address are views 0 and 1; code resets the count.
    let (data, relocations) = section(&bytes, ".data");
    assert_eq!(data, [1u64.to_le_bytes(), 0u64.to_le_bytes()].concat());
    assert!(relocations.is_empty());
    let dir = std::env::temp_dir().join(format!("keel-gcc-dwarf-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("a.o");
    std::fs::write(&path, &bytes).unwrap();
    let dump = super::common::dwarfdump()
        .arg("--debug-line")
        .arg(&path)
        .output()
        .unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert!(dump.status.success());
    // File 1 keeps its slot as a copy of the root, so file 2 stays file 2.
    let dump = String::from_utf8(dump.stdout).unwrap();
    assert!(dump.contains("file_names[  2]"), "{dump}");
    assert!(dump.contains("\"b.h\""), "{dump}");
    // A file number that was never declared still fails.
    assert!(
        assemble_object(".file 0 \"/w\" \"/w/a.c\"\n.text\n.loc 3 1 0\nret\n")
            .unwrap_err()
            .to_string()
            .contains("undeclared file")
    );
}

#[test]
fn note_sections_are_sht_note_by_name() {
    use object::read::elf::{ElfFile64, SectionHeader};
    // GCC declares `.note.gnu.property` without a type; linkers require
    // SHT_NOTE (7) to merge the CET property.
    let source = ".section .note.gnu.property,\"a\"\n.long 4\n.section .note,\"\"\n.long 0\n.section .notes,\"a\"\n.long 0\n.section .note.GNU-stack,\"\"\n";
    let bytes = assemble_object(source).unwrap();
    let file = ElfFile64::<object::Endianness>::parse(&*bytes).unwrap();
    for (name, sh_type) in [
        (".note.gnu.property", 7),
        (".note", 7),
        (".notes", 1),
        (".note.GNU-stack", 1),
    ] {
        let section = file.section_by_name(name).unwrap();
        let header = section.elf_section_header();
        assert_eq!(header.sh_type(file.endian()), sh_type, "{name}");
    }
}
