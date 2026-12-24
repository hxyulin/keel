use object::{Object, ObjectSymbol};
use std::path::Path;
use std::process::{Command, Output};
fn invoke(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_keel"))
        .current_dir(dir)
        .args(args)
        .env("PATH", "")
        .output()
        .unwrap()
}
#[test]
fn native_elf_cli_is_host_independent_and_needs_no_external_tools() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("elf-cli");
    std::fs::create_dir_all(&dir).unwrap();
    let object = keel_asm::x86::assemble_object(
        ".text\n.globl begin\nbegin:\nmov eax,60\nmov edi,42\nsyscall\n",
    )
    .unwrap();
    // A filename that resembles an option also exercises end-of-options handling.
    std::fs::write(dir.join("--target"), object).unwrap();
    let args = [
        "link",
        "--target",
        "x86_64-unknown-linux-gnu",
        "--static",
        "-e",
        "begin",
        "-o",
        "program",
        "--",
        "--target",
    ];
    let output = invoke(&dir, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bytes = std::fs::read(dir.join("program")).unwrap();
    assert_eq!(&bytes[..4], b"\x7fELF");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    assert_eq!(
        Command::new(dir.join("program")).status().unwrap().code(),
        Some(42)
    );
    let output = invoke(
        &dir,
        &[
            "link",
            "--target",
            "x86_64-unknown-linux-gnu",
            "-o",
            "program",
            "--",
            "--target",
        ],
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("missing entry"));
    assert_eq!(std::fs::read(dir.join("program")).unwrap(), bytes);
    assert!(
        !invoke(
            &dir,
            &["link", "--target", "x86_64-unknown-linux-gnu", "--shared"]
        )
        .status
        .success()
    );
}

#[test]
fn archive_search_with_sysroot_and_exact_names_needs_no_external_tools() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("elf-cli-library-search");
    std::fs::create_dir_all(dir.join("sysroot/usr/lib")).unwrap();
    let object = keel_asm::x86::assemble_object(
        ".text\n.globl _start\n_start:\nmov eax,60\nmov edi,42\nsyscall\n",
    )
    .unwrap();
    let mut archive = b"!<arch>\n".to_vec();
    archive.extend_from_slice(
        format!(
            "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
            "start.o/",
            0,
            0,
            0,
            "100644",
            object.len()
        )
        .as_bytes(),
    );
    archive.extend_from_slice(&object);
    if !archive.len().is_multiple_of(2) {
        archive.push(b'\n');
    }
    std::fs::write(dir.join("sysroot/usr/lib/libentry.a"), archive).unwrap();
    let output = invoke(
        &dir,
        &[
            "link",
            "--target",
            "x86_64-unknown-linux-gnu",
            "--static",
            "--sysroot",
            "sysroot",
            "-lentry",
            "-o",
            "program",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = std::fs::read(dir.join("program")).unwrap();
    let output = invoke(
        &dir,
        &[
            "link",
            "--target",
            "x86_64-unknown-linux-gnu",
            "-Lsysroot/usr/lib",
            "-l:libentry.a",
            "-o",
            "exact",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read(dir.join("exact")).unwrap(), expected);
}

#[test]
fn gnu_note_failures_preserve_existing_cli_destination() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("elf-cli-gnu-notes");
    std::fs::create_dir_all(&dir).unwrap();
    let assemble = |source: &str| keel_asm::x86::assemble_object(source).unwrap();
    let start = ".text\n.globl _start\n_start: ret\n";
    let property = ".section .note.gnu.property,\"a\",@note\n.p2align 3\n.globl prop\nprop: .long 4,16,5,0x00554e47,0xc0008002,4,8,0\n";
    let valid = assemble(&format!("{start}.data\n.quad _start\n{property}"));
    std::fs::write(dir.join("main.o"), &valid).unwrap();
    let args = [
        "link",
        "--target",
        "x86_64-unknown-linux-gnu",
        "main.o",
        "-o",
        "program",
    ];
    let output = invoke(&dir, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let destination = std::fs::read(dir.join("program")).unwrap();
    let read64 =
        |bytes: &[u8], at| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap()) as usize;
    let read32 = |bytes: &[u8], at| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let shoff = read64(&valid, 40);
    let count = u16::from_le_bytes(valid[60..62].try_into().unwrap()) as usize;
    let rela = (1..count)
        .map(|i| shoff + 64 * i)
        .find(|&h| read32(&valid, h + 4) == 4)
        .unwrap();
    let wrong_table = (1..count)
        .find(|&i| read32(&valid, shoff + 64 * i + 4) == 3)
        .unwrap() as u32;
    for kind in [4u32, 9] {
        // RELA and unsupported REL: neither can hide its association.
        for bad_link in [0, u32::MAX, wrong_table] {
            let mut bad = valid.clone();
            bad[rela + 4..rela + 8].copy_from_slice(&kind.to_le_bytes());
            bad[rela + 40..rela + 44].copy_from_slice(&bad_link.to_le_bytes());
            std::fs::write(dir.join("main.o"), bad).unwrap();
            let output = invoke(&dir, &args);
            assert!(!output.status.success());
            let diagnostic = String::from_utf8_lossy(&output.stderr);
            assert!(
                diagnostic.contains("relocation table") && diagnostic.contains("sh_link"),
                "{diagnostic}"
            );
            assert_eq!(std::fs::read(dir.join("program")).unwrap(), destination);
        }
    }
    // Use the independent review's complete DSO, including its real relocation.
    std::fs::write(
        dir.join("libreview.so"),
        include_bytes!("../../keel-link/tests/fixtures/gnu-notes/libreview.so"),
    )
    .unwrap();
    let args = [
        "link",
        "--target",
        "x86_64-unknown-linux-gnu",
        "main.o",
        "libreview.so",
        "-o",
        "program",
    ];
    for binding in [".globl prop", ".weak prop"] {
        let main = assemble(&format!(
            "{start}{}",
            property.replace(".globl prop", binding)
        ));
        std::fs::write(dir.join("main.o"), main).unwrap();
        let output = invoke(&dir, &args);
        assert!(!output.status.success());
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        assert!(
            diagnostic.contains("libreview.so") && diagnostic.contains("reference into consumed"),
            "{diagnostic}"
        );
        assert_eq!(std::fs::read(dir.join("program")).unwrap(), destination);
    }
    // The same complete DSO and an ordinary data provider remain accepted.
    std::fs::write(
        dir.join("main.o"),
        assemble(&format!("{start}.data\n.globl prop\nprop: .quad 0\n")),
    )
    .unwrap();
    let output = invoke(&dir, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_ne!(std::fs::read(dir.join("program")).unwrap(), destination);
}

#[test]
fn compiler_defined_dso_note_rejections_preserve_cli_destination() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("elf-cli-defined-gnu-notes");
    std::fs::create_dir_all(&dir).unwrap();
    let assemble = |source: &str| keel_asm::x86::assemble_object(source).unwrap();
    let start = ".text\n.globl _start\n_start: ret\n";
    let ordinary = assemble(&format!(
        "{start}.data\n.globl prop\n.type prop,@object\nprop: .quad 7\n"
    ));
    let property = ".section .note.gnu.property,\"a\",@note\n.p2align 3\n.globl prop\n.type prop,@object\nprop: .long 4,16,5,0x00554e47,0xc0008002,4,8,0\n";
    for (name, shared) in [
        (
            "defined",
            include_bytes!("../../keel-link/tests/fixtures/gnu-notes/libdefined.so").as_slice(),
        ),
        (
            "weak-defined",
            include_bytes!("../../keel-link/tests/fixtures/gnu-notes/libweak-defined.so")
                .as_slice(),
        ),
        (
            "undefined",
            include_bytes!("../../keel-link/tests/fixtures/gnu-notes/libundefined.so").as_slice(),
        ),
    ] {
        std::fs::write(dir.join("liblookup.so"), shared).unwrap();
        std::fs::write(dir.join("main.o"), &ordinary).unwrap();
        let args = [
            "link",
            "--target",
            "x86_64-unknown-linux-gnu",
            "main.o",
            "liblookup.so",
            "-o",
            "program",
        ];
        let output = invoke(&dir, &args);
        assert!(
            output.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let destination = std::fs::read(dir.join("program")).unwrap();
        for binding in [".globl prop", ".weak prop"] {
            std::fs::write(
                dir.join("main.o"),
                assemble(&format!(
                    "{start}{}",
                    property.replace(".globl prop", binding)
                )),
            )
            .unwrap();
            let output = invoke(&dir, &args);
            assert!(!output.status.success());
            let diagnostic = String::from_utf8_lossy(&output.stderr);
            assert!(
                diagnostic.contains("reference into consumed") && diagnostic.contains("prop"),
                "{name}: {diagnostic}"
            );
            assert_eq!(std::fs::read(dir.join("program")).unwrap(), destination);
        }
    }
    std::fs::write(
        dir.join("liblookup.so"),
        include_bytes!("../../keel-link/tests/fixtures/gnu-notes/libprotected-defined.so"),
    )
    .unwrap();
    let output = invoke(
        &dir,
        &[
            "link",
            "--target",
            "x86_64-unknown-linux-gnu",
            "main.o",
            "liblookup.so",
            "-o",
            "program",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn weak_odr_ir_objects_link_across_translation_units_on_both_routes() {
    use object::{Object, ObjectSymbol};
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("elf-cli-comdat");
    std::fs::create_dir_all(&dir).unwrap();
    let start =
        keel_asm::x86::assemble_object(".text\n.globl _start\n_start: call answer\nret\n").unwrap();
    std::fs::write(dir.join("start.o"), start).unwrap();
    for unit in ["a", "b"] {
        let source = format!(
            "data @shared = weak_odr align 8 {{ i64 42 }}\ndata @pointer = weak_odr const align 8 {{ ptr @shared }}\nfunc @answer() -> i64 weak_odr {{\nblock0:\n v0 = iconst.i64 42\n return v0\n}}\nfunc @get_{unit}() -> ptr {{\nblock0:\n v0 = symbol_addr @shared\n return v0\n}}\n"
        );
        let input = format!("{unit}.keel");
        std::fs::write(dir.join(&input), source).unwrap();
        for route in ["typed", "text"] {
            let obj = format!("{unit}-{route}.o");
            let args = if route == "typed" {
                vec![
                    "compile",
                    "--target",
                    "x86_64-unknown-linux-gnu",
                    "--emit-object",
                    &input,
                    "-o",
                    &obj,
                ]
            } else {
                vec![
                    "compile",
                    "--target",
                    "x86_64-unknown-linux-gnu",
                    &input,
                    "-o",
                    "temp.s",
                ]
            };
            let output = invoke(&dir, &args);
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            if route == "text" {
                let output = invoke(
                    &dir,
                    &[
                        "asm",
                        "--target",
                        "x86_64-unknown-linux-gnu",
                        "temp.s",
                        "-o",
                        &obj,
                    ],
                );
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
        assert_eq!(
            std::fs::read(dir.join(format!("{unit}-typed.o"))).unwrap(),
            std::fs::read(dir.join(format!("{unit}-text.o"))).unwrap()
        );
    }
    for route in ["typed", "text"] {
        let output = invoke(
            &dir,
            &[
                "link",
                "--target",
                "x86_64-unknown-linux-gnu",
                "start.o",
                &format!("a-{route}.o"),
                &format!("b-{route}.o"),
                "-o",
                "program",
            ],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bytes = std::fs::read(dir.join("program")).unwrap();
        let file = object::File::parse(bytes.as_slice()).unwrap();
        for name in ["answer", "shared", "pointer", "get_a", "get_b"] {
            assert_eq!(
                file.symbols().filter(|s| s.name().unwrap() == name).count(),
                1,
                "{name}"
            );
        }
    }
}

#[test]
fn elf_cli_gc_is_opt_in_and_failure_preserves_output() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("elf-cli-gc");
    std::fs::create_dir_all(&dir).unwrap();
    let obj = keel_asm::x86::assemble_object(
        ".text\n.globl _start\n_start: ret\n.section .text.dead,\"ax\"\ndead: call absent\nret\n",
    )
    .unwrap();
    std::fs::write(dir.join("input.o"), obj).unwrap();
    let base = [
        "link",
        "--target",
        "x86_64-unknown-linux-gnu",
        "input.o",
        "-o",
        "program",
    ];
    assert!(!invoke(&dir, &base).status.success());
    let mut gc = base.to_vec();
    gc.push("--gc-sections");
    let result = invoke(&dir, &gc);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let image = std::fs::read(dir.join("program")).unwrap();
    gc.push("--no-gc-sections");
    assert!(!invoke(&dir, &gc).status.success());
    assert_eq!(std::fs::read(dir.join("program")).unwrap(), image);
}

#[test]
fn elf_cli_gc_is_rejected_for_partial_links_and_keeps_the_output() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("elf-cli-partial");
    std::fs::create_dir_all(&dir).unwrap();
    let obj = keel_asm::x86::assemble_object(".text\n.globl _start\n_start: ret\n").unwrap();
    std::fs::write(dir.join("input.o"), obj).unwrap();
    let mut args = vec![
        "link",
        "--target",
        "x86_64-unknown-linux-gnu",
        "input.o",
        "-o",
        "program",
        "--gc-sections",
    ];
    let result = invoke(&dir, &args);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let image = std::fs::read(dir.join("program")).unwrap();
    args.push("-r");
    let result = invoke(&dir, &args);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("--gc-sections"));
    assert_eq!(std::fs::read(dir.join("program")).unwrap(), image);
    args.push("--no-gc-sections");
    let result = invoke(&dir, &args);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn sframe_failures_preserve_cli_destination_at_every_validation_stage() {
    use object::{Object, ObjectSection};
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("elf-cli-sframe-review");
    std::fs::create_dir_all(&dir).unwrap();
    let crt = include_bytes!("../../keel-link/tests/fixtures/sframe/crt1.o").to_vec();
    let stubs = keel_asm::x86::assemble_object(
        ".text\n.globl main\nmain: ret\n.globl __libc_start_main\n__libc_start_main: ret\n",
    )
    .unwrap();
    std::fs::write(dir.join("stubs.o"), stubs).unwrap();
    std::fs::write(dir.join("crt.o"), &crt).unwrap();
    let args = [
        "link",
        "--target",
        "x86_64-unknown-linux-gnu",
        "crt.o",
        "stubs.o",
        "-o",
        "program",
    ];
    let result = invoke(&dir, &args);
    assert!(result.status.success(), "{:?}", result.stderr);
    let destination = std::fs::read(dir.join("program")).unwrap();
    let input = object::File::parse(crt.as_slice()).unwrap();
    let metadata = input.section_by_name(".sframe").unwrap();
    let rela = input.section_by_name(".rela.sframe").unwrap();
    let d = metadata.file_range().unwrap().0 as usize;
    let r = rela.file_range().unwrap().0 as usize;
    let shoff = u64::from_le_bytes(crt[40..48].try_into().unwrap()) as usize;
    let mut cases = Vec::new();
    let mut bad = crt.clone();
    bad[d + 84] = 0; // second row must increase from PC0
    cases.push((bad, false, "row PCs"));
    let mut bad = crt.clone();
    bad[r + 24..r + 32].copy_from_slice(&28u64.to_le_bytes());
    cases.push((bad, false, "duplicate index"));
    let mut bad = crt.clone();
    bad[r + 64..r + 72].copy_from_slice(&i64::MAX.to_le_bytes());
    cases.push((bad, false, "outside its executable input section"));
    let mut bad = crt.clone();
    bad[r + 64..r + 72].copy_from_slice(&48i64.to_le_bytes());
    cases.push((bad, false, "unordered or overlapping"));
    let mut bad = crt.clone();
    bad[d + 84] = 0;
    cases.push((bad, true, "row PCs"));
    let mut bad = crt.clone();
    bad[r + 64..r + 72].copy_from_slice(&i64::MAX.to_le_bytes());
    cases.push((bad, true, "outside its executable input section"));
    let mut bad = crt.clone();
    bad[r + 64..r + 72].copy_from_slice(&48i64.to_le_bytes());
    cases.push((bad, true, "unordered or overlapping"));
    let mut empty = crt.clone();
    empty[d + 8..d + 28].fill(0);
    let header = shoff + 64 * metadata.index().0;
    empty[header + 32..header + 40].copy_from_slice(&28u64.to_le_bytes());
    let header = shoff + 64 * rela.index().0;
    empty[header + 32..header + 40].fill(0);

    for (bytes, gc, expected) in cases {
        std::fs::write(dir.join("crt.o"), bytes).unwrap();
        let mut args = args.to_vec();
        if gc {
            args.push("--gc-sections");
        }
        let result = invoke(&dir, &args);
        assert!(!result.status.success());
        let diagnostic = String::from_utf8_lossy(&result.stderr);
        assert!(diagnostic.contains(expected), "{diagnostic}");
        assert_eq!(std::fs::read(dir.join("program")).unwrap(), destination);
    }
    for (bytes, count) in [(crt, 3), (empty, 0)] {
        std::fs::write(dir.join("crt.o"), bytes).unwrap();
        let mut args = args.to_vec();
        args.push("--gc-sections");
        let result = invoke(&dir, &args);
        assert!(result.status.success(), "{:?}", result.stderr);
        let bytes = std::fs::read(dir.join("program")).unwrap();
        let output = object::File::parse(bytes.as_slice()).unwrap();
        let data = output.section_by_name(".sframe").unwrap().data().unwrap();
        assert_eq!(u32::from_le_bytes(data[8..12].try_into().unwrap()), count);
        assert_eq!(data[3], 5);
    }
}

/// The command computes the build ID of a large output while writing it.
#[test]
fn build_id_matches_the_library() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("elf-cli-build-id");
    std::fs::create_dir_all(&dir).unwrap();
    for size in [1, 3 << 20] {
        let source = format!(".text\n.globl _start\n_start:\nret\n.data\n.skip {size}\n");
        let object = keel_asm::x86::assemble_object(&source).unwrap();
        std::fs::write(dir.join("start.o"), &object).unwrap();
        let target = "--target=x86_64-unknown-linux-gnu";
        let args = ["link", target, "--build-id", "start.o", "-o", "program"];
        let output = invoke(&dir, &args);
        assert!(output.status.success(), "{:?}", output.stderr);
        let input = keel_link::Input {
            name: "start.o",
            bytes: &object,
        };
        let options = keel_link::elf::Options {
            build_id: keel_link::elf::BuildId::Sha1,
            ..Default::default()
        };
        let expected = keel_link::elf::link(&[input], options).unwrap().bytes;
        assert!(std::fs::read(dir.join("program")).unwrap() == expected);
    }
}

#[test]
fn one_dash_long_options_and_target_spellings() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("elf-cli-long-options");
    std::fs::create_dir_all(&dir).unwrap();
    let object = keel_asm::x86::assemble_object(".text\n.globl _start\n_start:\nret\n").unwrap();
    std::fs::write(dir.join("start.o"), object).unwrap();
    let link = |options: &[&str]| {
        let mut args = vec!["link"];
        args.extend(options);
        args.extend(["start.o", "-o", "program"]);
        invoke(&dir, &args)
    };
    let target = ["--target", "x86_64-unknown-linux-gnu"];
    // GNU ld long options keep their name instead of becoming `-e` or `-T`
    // with an attached value.
    let output = link(&[target[0], target[1], "-export-dynamic"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for (option, message) in [
        ("-emit-relocs", "option `-emit-relocs`"),
        ("-Ttext=0x10000", "`-Ttext=0x10000`; set section addresses"),
        ("-Tdata=0x10000", "`-Tdata=0x10000`; set section addresses"),
        ("-Tbss=0x10000", "`-Tbss=0x10000`; set section addresses"),
        ("--build-id=crc", "unsupported --build-id style `crc`"),
        ("--build-id=0xabc", "unsupported --build-id style `0xabc`"),
        ("-hash-style=old", "unsupported --hash-style `old`"),
    ] {
        let output = link(&[target[0], target[1], option]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{option}");
        assert!(stderr.contains(message), "{option}: {stderr}");
    }
    for options in [
        &["--build-id"][..],
        &["-build-id=0xabcd"],
        &["--build-id=none", "--hash-style=both"],
        &["--hash-style=sysv"],
    ] {
        let mut args = target.to_vec();
        args.extend(options);
        let output = link(&args);
        assert!(
            output.status.success(),
            "{options:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let output = link(&[
        target[0],
        target[1],
        "-shared",
        "-soname",
        "libx.so",
        "-nostdlib",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let image = std::fs::read(dir.join("program")).unwrap();
    assert_eq!(u16::from_le_bytes([image[16], image[17]]), 3);
    assert!(
        image
            .windows(9)
            .any(|w| w == b"libx.so\0\0" || w == b"\0libx.so\0")
    );
    let output = link(&[target[0], target[1], "-build-id=0xabcd"]);
    assert!(output.status.success());
    let image = std::fs::read(dir.join("program")).unwrap();
    assert!(
        image
            .windows(20)
            .any(|w| w == b"\x04\0\0\0\x02\0\0\0\x03\0\0\0GNU\0\xab\xcd\0\0")
    );
    let mut images = Vec::new();
    for options in [
        &[target[0], target[1]][..],
        &["--target=x86_64-unknown-linux-gnu"],
        &["-target", "x86_64-unknown-linux-gnu"],
        &[target[0], target[1], "-entry=_start"],
        &[target[0], target[1], "-e_start"],
    ] {
        let output = link(options);
        assert!(
            output.status.success(),
            "{options:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        images.push(std::fs::read(dir.join("program")).unwrap());
    }
    assert!(images.iter().all(|image| image == &images[0]));
}

/// GCC, Clang and rustc pass these options to every link. They describe what
/// the output is like in any case, so the image does not change.
#[test]
fn compiler_driver_command_lines_link_like_plain_ones() {
    let dir = keel_test_support::TempDir::new("elf-cli-driver");
    let object =
        keel_asm::x86::assemble_object(".text\n.globl _start, main\n_start:\nmain: ret\n").unwrap();
    std::fs::write(dir.join("start.o"), &object).unwrap();
    let link = |args: &[&str]| {
        let output = invoke(dir.path(), &[&["link"], args].concat());
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    let image = || std::fs::read(dir.join("program")).unwrap();
    let target = ["--target", "x86_64-unknown-linux-gnu"];
    let base = ["start.o", "-o", "program"];
    let (ok, stderr) = link(&[&target[..], &base].concat());
    assert!(ok, "{stderr}");
    let plain = image();
    // `-m` selects the target, and an object that defines `main` without
    // `_start` gets no runtime, because drivers name it themselves.
    let driver = [
        "-plugin",
        "liblto_plugin.so",
        "-plugin-opt=lto-wrapper",
        "-plugin-opt=-pass-through=-lgcc",
        "--eh-frame-hdr",
        "-m",
        "elf_x86_64",
        "--hash-style=gnu",
        "--as-needed",
        "-dynamic-linker",
        "/lib64/ld-linux-x86-64.so.2",
        "-z",
        "now",
        "-zrelro",
        "-z",
        "noexecstack",
        "-O1",
        "--sort-common",
        "--enable-new-dtags",
        "-rpath-link",
        "lib",
        "--push-state",
        "--no-as-needed",
        "--pop-state",
    ];
    let (ok, stderr) = link(&[&driver[..], &base].concat());
    assert!(ok, "{stderr}");
    assert!(image() == plain);
    // The same arguments from a response file.
    std::fs::write(
        dir.join("args"),
        format!("{}\n'start.o' -o \"pro\"\\gram", driver.join(" ")),
    )
    .unwrap();
    std::fs::remove_file(dir.join("program")).unwrap();
    let (ok, stderr) = link(&["@args"]);
    assert!(ok, "{stderr}");
    assert!(image() == plain);

    // Options that build systems add. The last ones change nothing.
    std::fs::write(dir.join("names.map"), "{ global: main; local: *; };").unwrap();
    std::fs::write(dir.join("names.list"), "{ main; };").unwrap();
    let options = [
        "-shared",
        "--version-script=names.map",
        "--no-undefined-version",
        "--dynamic-list",
        "names.list",
        "--exclude-libs",
        "ALL,liba.a",
        "-Bsymbolic-functions",
        "-uabsent",
        "--undefined=main",
        "--defsym=alias=main",
        "--fatal-warnings",
        "--dependency-file=program.d",
        "--disable-new-dtags",
        "-rpath",
        "$ORIGIN",
        "-z",
        "defs",
        "-z",
        "nodelete",
        "-zstack-size=0x100000",
        "-z",
        "pack-relative-relocs",
        "--icf=safe",
        "--fix-cortex-a53-843419",
        "--build-id=uuid",
        "--build-id=md5",
        "--wrap=other",
    ];
    let (ok, stderr) = link(&[&["-m", "elf_x86_64"][..], &options, &base].concat());
    assert!(ok, "{stderr}");
    use object::{Object, ObjectSymbol};
    let library = image();
    let file = object::File::parse(library.as_slice()).unwrap();
    let exported: Vec<_> = file.dynamic_symbols().map(|s| s.name().unwrap()).collect();
    assert_eq!(exported, ["main"]);
    assert_eq!(
        std::fs::read_to_string(dir.join("program.d")).unwrap(),
        "program: \\\n  start.o\n\nstart.o:\n"
    );

    let bitcode = b"BC\xc0\xde\x35\x14\0\0";
    std::fs::write(dir.join("bitcode.o"), bitcode).unwrap();
    let slim = keel_asm::x86::assemble_object(".comm __gnu_lto_slim,1,1\n").unwrap();
    std::fs::write(dir.join("slim.o"), slim).unwrap();
    for (args, message) in [
        (&["-m", "elf_i386"][..], "unsupported linker emulation"),
        (
            &["-maarch64linux", "--target", target[1]],
            "but --target is",
        ),
        (&["-m", "elf_x86_64", "--pop-state"], "without --push-state"),
        (
            &["-m", "elf_x86_64", "-plugin"],
            "--plugin requires a value",
        ),
        (&["-m", "elf_x86_64", "bitcode.o"], "LLVM bitcode"),
        (&["-m", "elf_x86_64", "slim.o"], "GCC LTO object"),
    ] {
        let (ok, stderr) = link(args);
        assert!(!ok && stderr.contains(message), "{args:?}: {stderr}");
    }
}

/// With `-ffunction-sections -fdata-sections`, `--gc-sections` removes an
/// unused function and data object even though they share a module with
/// live code. Without them, the dead function's undefined call fails the
/// link, because it shares `.text` with live code.
#[test]
fn function_and_data_sections_let_gc_remove_single_definitions() {
    use object::{Object, ObjectSymbol};
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("elf-function-sections");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("module.keel"),
        "decl @absent() -> i64\ndata @used_data = align 8 { i64 7 }\ndata @unused_data = align 8 { i64 9 }\nfunc @used() -> i64 {\nblock0:\n v0 = symbol_addr @used_data\n v1 = load.i64 v0\n return v1\n}\nfunc @unused() -> i64 {\nblock0:\n v0 = call @absent()\n return v0\n}\nfunc @_start() -> i64 {\nblock0:\n v0 = call @used()\n return v0\n}\n",
    )
    .unwrap();
    for target in ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"] {
        for split in [false, true] {
            let mut compile = vec!["compile", "--target", target, "--emit-object"];
            if split {
                compile.extend(["-ffunction-sections", "-fdata-sections"]);
            }
            compile.extend(["module.keel", "-o", "module.o"]);
            let output = invoke(&dir, &compile);
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let link = [
                "link",
                "--target",
                target,
                "--gc-sections",
                "module.o",
                "-o",
                "program",
            ];
            let output = invoke(&dir, &link);
            if !split {
                assert!(String::from_utf8_lossy(&output.stderr).contains("absent"));
                continue;
            }
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let image = std::fs::read(dir.join("program")).unwrap();
            let file = object::File::parse(image.as_slice()).unwrap();
            let names: Vec<_> = file.symbols().filter_map(|s| s.name().ok()).collect();
            for live in ["_start", "used", "used_data"] {
                assert!(names.contains(&live), "{target}: {live} missing");
            }
            for dead in ["unused", "unused_data"] {
                assert!(!names.contains(&dead), "{target}: {dead} kept");
            }
        }
    }
}

#[test]
fn elf_cli_constant_merging_is_explicit_and_rejected_for_partial_links() {
    use object::{Object, ObjectSection};
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("elf-cli-merge-constants");
    std::fs::create_dir_all(&dir).unwrap();
    let obj = keel_asm::x86::assemble_object(".text\n.globl _start\n_start: ret\n.section .rodata.cst8,\"aM\",@progbits,8\n.quad 42,42\n").unwrap();
    std::fs::write(dir.join("input.o"), obj).unwrap();
    let mut args = vec![
        "link",
        "--target",
        "x86_64-unknown-linux-gnu",
        "input.o",
        "-o",
        "program",
        "--merge-constants",
    ];
    let result = invoke(&dir, &args[..args.len() - 1]);
    assert!(result.status.success());
    let baseline = std::fs::read(dir.join("program")).unwrap();
    let file = object::File::parse(baseline.as_slice()).unwrap();
    assert_eq!(file.section_by_name(".rodata").unwrap().size(), 16);
    let result = invoke(&dir, &args);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let image = std::fs::read(dir.join("program")).unwrap();
    let file = object::File::parse(image.as_slice()).unwrap();
    assert_eq!(file.section_by_name(".rodata").unwrap().size(), 8);
    args.push("-r");
    let result = invoke(&dir, &args);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("--merge-constants"));
    assert_eq!(std::fs::read(dir.join("program")).unwrap(), image);
    args.push("--no-merge-constants");
    let result = invoke(&dir, &args);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn concrete_glibc_adds_exact_runtime_libraries_from_sysroot() {
    let dir = keel_test_support::TempDir::new("elf-cli-glibc-runtime");
    std::fs::create_dir_all(dir.join("root/usr/lib")).unwrap();
    std::fs::create_dir_all(dir.join("root/lib64")).unwrap();
    std::fs::write(
        dir.join("start.o"),
        keel_asm::x86::assemble_object(".text\n.globl _start\n_start: ret\n").unwrap(),
    )
    .unwrap();
    // Reuse a real, host-independent DSO interface. Its symbols need not be
    // referenced: this checks input discovery, including unused runtime inputs.
    let library = include_bytes!("../../keel-link/tests/fixtures/gnu-notes/libdefined.so");
    std::fs::write(dir.join("root/usr/lib/libc.so.6"), library).unwrap();
    // An unversioned linker script must never satisfy the unwind-library lookup.
    std::fs::write(
        dir.join("root/usr/lib/libgcc_s.so"),
        "GROUP ( libgcc_s.so.1 )",
    )
    .unwrap();
    let args = [
        "link",
        "--target",
        "x86_64-unknown-linux-gnu",
        "--sysroot",
        "root",
        "start.o",
        "-l",
        ":libc.so.6",
        "-o",
        "program",
    ];
    let result = invoke(dir.path(), &args);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("libgcc_s.so.1"));
    std::fs::write(dir.join("root/usr/lib/libgcc_s.so.1"), library).unwrap();
    let result = invoke(dir.path(), &args);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("ld-linux-x86-64.so.2"));
    std::fs::write(dir.join("root/lib64/ld-linux-x86-64.so.2"), library).unwrap();
    let result = invoke(dir.path(), &args);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let expected = std::fs::read(dir.join("program")).unwrap();
    // Explicit inputs must not be appended a second time.
    let mut explicit = args.to_vec();
    explicit.extend(["-l:libgcc_s.so.1", "root/lib64/ld-linux-x86-64.so.2"]);
    let result = invoke(dir.path(), &explicit);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(std::fs::read(dir.join("program")).unwrap(), expected);
}

#[test]
fn hosted_links_add_the_c_runtime_and_expand_library_scripts() {
    let dir = keel_test_support::TempDir::new("elf-cli-hosted");
    let lib = dir.join("root/usr/lib/x86_64-linux-gnu");
    let gcc = dir.join("root/usr/lib/gcc/x86_64-linux-gnu");
    for d in [&lib, &gcc.join("9"), &gcc.join("13")] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::create_dir_all(dir.join("root/lib64")).unwrap();
    let assemble = |s: &str| keel_asm::x86::assemble_object(s).unwrap();
    let write = |path: std::path::PathBuf, bytes: &[u8]| std::fs::write(path, bytes).unwrap();
    // A PIE starts from Scrt1.o and GCC's S variants.
    for name in ["crt1", "Scrt1"] {
        write(
            lib.join(format!("{name}.o")),
            &assemble(&format!(
                ".text\n.globl _start, {name}\n_start: call main\nret\n{name}: ret\n"
            )),
        );
    }
    write(
        lib.join("crti.o"),
        &assemble(".text\n.globl crti\ncrti: ret\n"),
    );
    write(
        lib.join("crtn.o"),
        &assemble(".text\n.globl crtn\ncrtn: ret\n"),
    );
    // Only the newest GCC installation is used; the older one would clash.
    for suffix in ["", "S"] {
        write(
            gcc.join(format!("13/crtbegin{suffix}.o")),
            &assemble(".text\n.globl crtbegin\ncrtbegin: ret\n"),
        );
        write(
            gcc.join(format!("13/crtend{suffix}.o")),
            &assemble(".text\n.globl crtend\ncrtend: ret\n"),
        );
    }
    write(
        gcc.join("9/crtbegin.o"),
        &assemble(".text\n.globl crti\ncrti: ret\n"),
    );
    let library = include_bytes!("../../keel-link/tests/fixtures/gnu-notes/libdefined.so");
    for name in ["libc.so.6", "libgcc_s.so.1"] {
        write(lib.join(name), library);
    }
    write(dir.join("root/lib64/ld-linux-x86-64.so.2"), library);
    write(
        lib.join("libc_nonshared.a"),
        &keel_link::archive::build(
            &[keel_link::Input {
                name: "atexit.o",
                bytes: &assemble(".text\n.globl atexit\natexit: ret\n"),
            }],
            keel_link::archive::Target::X86_64LinuxGnu,
        )
        .unwrap(),
    );
    // glibc's script names absolute paths, which resolve inside the sysroot.
    write(
        lib.join("libc.so"),
        b"/* GNU ld script */\nOUTPUT_FORMAT(elf64-x86-64)\nGROUP ( /usr/lib/x86_64-linux-gnu/libc.so.6 /usr/lib/x86_64-linux-gnu/libc_nonshared.a AS_NEEDED ( /lib64/ld-linux-x86-64.so.2 ) )\n",
    );
    write(
        dir.join("main.o"),
        &assemble(".text\n.globl main\nmain: call atexit\ncall crtbegin\ncall crtend\nret\n"),
    );
    let link = |extra: &[&str]| {
        let mut args = vec![
            "link",
            "--target",
            "x86_64-unknown-linux-gnu",
            "--sysroot",
            "root",
            "main.o",
            "-o",
            "program",
        ];
        args.extend(extra);
        invoke(dir.path(), &args)
    };
    // Hosted links are position-independent unless -no-pie asks otherwise.
    for (extra, kind, start) in [
        (&[][..], object::elf::ET_DYN, "Scrt1"),
        (&["-lc"][..], object::elf::ET_DYN, "Scrt1"),
        (&["-no-pie"][..], object::elf::ET_EXEC, "crt1"),
    ] {
        let result = link(extra);
        assert!(
            result.status.success(),
            "{extra:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let bytes = std::fs::read(dir.join("program")).unwrap();
        assert_eq!(
            u16::from_le_bytes([bytes[16], bytes[17]]),
            kind,
            "{extra:?}"
        );
        let file = object::File::parse(bytes.as_slice()).unwrap();
        assert!(file.symbols().any(|s| s.name() == Ok(start)), "{extra:?}");
    }
    // `-static` leaves the C runtime to the user, with or without `-pie`.
    let result = link(&["-static", "-pie"]);
    assert!(String::from_utf8_lossy(&result.stderr).contains("atexit"));
    let result = link(&["-nostdlib"]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("atexit"));
    let result = link(&["-nostartfiles"]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("crtbegin"));
    std::fs::remove_file(lib.join("crti.o")).unwrap();
    let result = link(&[]);
    assert!(String::from_utf8_lossy(&result.stderr).contains("crti.o"));
}

#[test]
fn glibc_nonshared_helpers_are_extracted_after_user_objects() {
    let dir = keel_test_support::TempDir::new("elf-cli-nonshared");
    std::fs::create_dir_all(dir.join("root/usr/lib")).unwrap();
    let library = include_bytes!("../../keel-link/tests/fixtures/gnu-notes/libdefined.so");
    for name in ["libc.so.6", "libgcc_s.so.1", "ld-linux-x86-64.so.2"] {
        std::fs::write(dir.join(format!("root/usr/lib/{name}")), library).unwrap();
    }
    let assemble = |s: &str| keel_asm::x86::assemble_object(s).unwrap();
    std::fs::write(
        dir.join("start.o"),
        assemble(".text\n.globl _start\n_start: call atexit\nret\n"),
    )
    .unwrap();
    let helper = assemble(".text\n.globl atexit\natexit: ret\n");
    let archive = keel_link::archive::build(
        &[keel_link::Input {
            name: "atexit.o",
            bytes: &helper,
        }],
        keel_link::archive::Target::X86_64LinuxGnu,
    )
    .unwrap();
    let args = [
        "link",
        "--target",
        "x86_64-unknown-linux-gnu",
        "--sysroot",
        "root",
        "-l:libc.so.6",
        "start.o",
        "-o",
        "program",
    ];
    let result = invoke(dir.path(), &args);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("atexit"));
    std::fs::write(dir.join("root/usr/lib/libc_nonshared.a"), archive).unwrap();
    let result = invoke(dir.path(), &args);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn concrete_libm_finds_its_vector_companion_without_glibc_input() {
    let dir = keel_test_support::TempDir::new("elf-cli-libmvec");
    std::fs::create_dir_all(dir.join("root/usr/lib")).unwrap();
    let library = include_bytes!("../../keel-link/tests/fixtures/gnu-notes/libdefined.so");
    let mut primary = library.to_vec();
    // Give the primary DSO a distinct SONAME and export so only its companion
    // can satisfy the reference. Keep all ELF string offsets unchanged.
    for (from, to) in [
        (b"prop\0".as_slice(), b"base\0".as_slice()),
        (b"libdefined.so\0".as_slice(), b"libprimary.so\0".as_slice()),
    ] {
        for i in 0..=primary.len() - from.len() {
            if &primary[i..i + from.len()] == from {
                primary[i..i + to.len()].copy_from_slice(to);
            }
        }
    }
    std::fs::write(dir.join("root/usr/lib/libm.so.6"), primary).unwrap();
    std::fs::write(
        dir.join("start.o"),
        keel_asm::x86::assemble_object(
            ".text\n.globl _start\n_start: mov rax,qword ptr [rip+prop@GOTPCREL]\nret\n",
        )
        .unwrap(),
    )
    .unwrap();
    let args = [
        "link",
        "--target",
        "x86_64-unknown-linux-gnu",
        "--sysroot",
        "root",
        "start.o",
        "-l:libm.so.6",
        "-o",
        "program",
    ];
    let result = invoke(dir.path(), &args);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("prop"));
    std::fs::write(dir.join("root/usr/lib/libmvec.so.1"), library).unwrap();
    let result = invoke(dir.path(), &args);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let expected = std::fs::read(dir.join("program")).unwrap();
    let mut explicit = args.to_vec();
    explicit.push("-l:libmvec.so.1");
    let result = invoke(dir.path(), &explicit);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(std::fs::read(dir.join("program")).unwrap(), expected);
}

#[test]
fn installed_glibc_helpers_nonpic_crt_and_vector_math_execute() {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        keel_test_support::record_skip(
            "keel",
            "elf_link",
            "installed glibc runtime requires x86-64 Linux",
        );
        return;
    }
    let Some(clang) = keel_test_support::clang() else {
        keel_test_support::record_skip("keel", "elf_link", keel_test_support::NO_CLANG);
        return;
    };
    let mut crt = Vec::new();
    for name in [
        "crt1.o",
        "crti.o",
        "crtbegin.o",
        "crtend.o",
        "crtn.o",
        "libc_nonshared.a",
        "libmvec.so.1",
    ] {
        let result = clang
            .command()
            .arg(format!("-print-file-name={name}"))
            .output()
            .unwrap();
        let path = String::from_utf8(result.stdout).unwrap().trim().to_owned();
        if !result.status.success() || !Path::new(&path).is_file() {
            keel_test_support::record_skip(
                "keel",
                "elf_link",
                "installed glibc development files and libmvec are required",
            );
            return;
        }
        crt.push(path);
    }
    let dir = keel_test_support::TempDir::new("elf-cli-installed-glibc");
    let source = dir.join("main.c");
    std::fs::write(
        &source,
        r#"
#include <stdlib.h>
#include <unistd.h>
#include <pthread.h>
#include <sys/wait.h>
typedef double pair __attribute__((vector_size(16)));
extern pair _ZGVbN2v_sin(pair);
static int flags;
static void prepare(void) { flags += 1; }
static void parent(void) { flags += 2; }
static void child(void) { flags += 4; }
static void finish(void) { if (flags != 3) _Exit(9); write(1, "ok\n", 3); }
int main(int argc, char **argv) {
    pair input = {0, 1.5707963267948966};
    pair result = _ZGVbN2v_sin(input);
    if (result[0] != 0 || result[1] < 0.999999 || result[1] > 1.000001) return 1;
    if (pthread_atfork(prepare, parent, child)) return 2;
    pid_t pid = fork();
    if (pid < 0) return 3;
    if (!pid) _Exit(flags == 5 ? 0 : 4);
    int status;
    if (waitpid(pid, &status, 0) != pid || status != 0 || flags != 3) return 5;
    if (argc > 1) {
        if (at_quick_exit(finish)) return 6;
        quick_exit(0);
    }
    return atexit(finish);
}
"#,
    )
    .unwrap();
    let object = dir.join("main.o");
    let result = clang
        .command()
        .args(["-fPIC", "-O2", "-fcf-protection=none", "-c"])
        .arg(&source)
        .arg("-o")
        .arg(&object)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    // Only primary DSOs are explicit. The CLI must find both companions and
    // handle the optional weak callbacks in the installed non-PIC crtbegin.o.
    let args = [
        "link",
        &crt[0],
        &crt[1],
        &crt[2],
        "main.o",
        "-l:libm.so.6",
        "-l:libc.so.6",
        &crt[3],
        &crt[4],
        "-o",
        "program",
    ];
    let result = invoke(dir.path(), &args);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    // A hosted link finds the same runtime objects and libraries by itself,
    // including the libc.so and libm.so linker scripts, and writes a PIE.
    let result = invoke(dir.path(), &["link", "main.o", "-lm", "-o", "hosted"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let hosted = std::fs::read(dir.join("hosted")).unwrap();
    assert_eq!(
        u16::from_le_bytes([hosted[16], hosted[17]]),
        object::elf::ET_DYN
    );
    // Non-PIC code reads libc data through copy relocations. With IBT on, as
    // in GCC's defaults, the PLT stubs start with ENDBR64.
    std::fs::write(
        dir.join("copied.c"),
        "#include <stdio.h>\n#include <unistd.h>\nint main(void) { fputs(\"ok\\n\", stdout); return optind != 1; }\n",
    )
    .unwrap();
    let result = clang
        .command()
        .args([
            "-fno-pic",
            "-O2",
            "-fcf-protection=full",
            "-c",
            "copied.c",
            "-o",
        ])
        .arg(dir.join("copied.o"))
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let result = invoke(dir.path(), &["link", "-no-pie", "copied.o", "-o", "copied"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    for (program, args) in [
        ("program", &[][..]),
        ("program", &["quick"][..]),
        ("hosted", &[][..]),
        ("copied", &[][..]),
    ] {
        let result = Command::new(dir.join(program)).args(args).output().unwrap();
        assert!(result.status.success(), "{result:?}");
        assert_eq!(result.stdout, b"ok\n");
    }
}

#[test]
fn static_glibc_resolves_ifunc_once_before_calling_main() {
    if !cfg!(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_env = "gnu"
    )) {
        keel_test_support::record_skip(
            "keel",
            "elf_link",
            "static glibc requires x86-64 GNU/Linux",
        );
        return;
    }
    let Some(clang) = keel_test_support::clang() else {
        keel_test_support::record_skip("keel", "elf_link", keel_test_support::NO_CLANG);
        return;
    };
    let mut inputs = Vec::new();
    for name in [
        "crt1.o",
        "crti.o",
        "crtbeginT.o",
        "libgcc.a",
        "libgcc_eh.a",
        "libc.a",
        "crtend.o",
        "crtn.o",
    ] {
        let output = clang
            .command()
            .arg(format!("-print-file-name={name}"))
            .output()
            .unwrap();
        let path = String::from_utf8(output.stdout).unwrap().trim().to_owned();
        if !output.status.success() || !Path::new(&path).is_file() {
            keel_test_support::record_skip(
                "keel",
                "elf_link",
                "static glibc and GCC development files are required",
            );
            return;
        }
        inputs.push(path);
    }
    let dir = keel_test_support::TempDir::new("elf-static-glibc");
    std::fs::write(
        dir.join("main.c"),
        r#"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int initialized;
__attribute__((constructor(201))) static void first(void) { initialized = 1; }
__attribute__((constructor)) static void second(void) { initialized *= 2; }
static void bye(void) { puts("bye"); }
__attribute__((destructor)) static void last(void) {
    if (initialized != 3) _Exit(42);
    puts("done");
}

static int calls;
static int impl(int x) { return x + 7; }
static int (*resolve(void))(int) { ++calls; return impl; }
int dispatch(int) __attribute__((ifunc("resolve")));
static int (*volatile pointer)(int) = dispatch;
int main(void) {
    char buf[4];
    if (initialized != 2 || calls != 1 || pointer != dispatch ||
        pointer(5) != 12 || dispatch(3) != 10 || calls != 1) return 1;
    initialized++;
    memcpy(buf, "abc", sizeof buf);
    puts(buf);
    return atexit(bye);
}
"#,
    )
    .unwrap();
    let check = |result: Output| {
        assert!(
            result.status.success(),
            "{}: {}",
            result.status,
            String::from_utf8_lossy(&result.stderr)
        );
        result.stdout
    };
    check(
        clang
            .command()
            .current_dir(dir.path())
            .args(["-fno-builtin", "-c", "main.c"])
            .output()
            .unwrap(),
    );
    check(
        clang
            .command()
            .current_dir(dir.path())
            .args(["-static", "main.o", "-o", "reference"])
            .output()
            .unwrap(),
    );
    let expected = check(Command::new(dir.join("reference")).output().unwrap());
    assert_eq!(expected, b"abc\nbye\ndone\n");
    for gc in [false, true] {
        let mut args = vec!["link", "--static"];
        if gc {
            args.push("--gc-sections");
        }
        args.extend([
            &inputs[0],
            &inputs[1],
            &inputs[2],
            "main.o",
            "--start-group",
            &inputs[3],
            &inputs[4],
            &inputs[5],
            "--end-group",
            &inputs[6],
            &inputs[7],
            "-o",
            "program",
        ]);
        check(invoke(dir.path(), &args));
        assert_eq!(
            check(Command::new(dir.join("program")).output().unwrap()),
            expected,
            "gc={gc}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_link_named_ld_answers_what_build_tools_ask() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("elf-ld-name");
    std::fs::create_dir_all(&dir).unwrap();
    let object = keel_asm::x86::assemble_object(
        ".text\n.globl _start\n_start:\nmov eax,60\nxor edi,edi\nsyscall\n",
    )
    .unwrap();
    std::fs::write(dir.join("start.o"), object).unwrap();
    for name in ["ld", "ld.keel"] {
        let program = dir.join(name);
        let _ = std::fs::remove_file(&program);
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_keel"), &program).unwrap();
        let invoke = |args: &[&str]| {
            let output = Command::new(&program)
                .current_dir(&dir)
                .args(args)
                .output()
                .unwrap();
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{args:?}: {error}");
            String::from_utf8(output.stdout).unwrap()
        };
        for options in [
            &["--version"][..],
            &["-v"],
            &["-V"],
            &["-m", "elf_x86_64", "-v"],
            &["-melf_x86_64", "-v"],
        ] {
            let version = invoke(options);
            assert!(version.contains("GNU ld"), "{version}");
            // libtool reads these as GNU ld before 2.11.
            assert!(!version.contains(" 0.") && !version.contains(" 1."));
        }
        assert!(invoke(&["--help"]).contains(": supported targets: elf"));
        let empty = Command::new(&program)
            .args(["-melf_x86_64", "-o", "out"])
            .output()
            .unwrap();
        assert!(!empty.status.success());
        assert!(String::from_utf8_lossy(&empty.stderr).contains("no input files"));
        // An unknown program name would be read as a subcommand.
        invoke(&["-m", "elf_x86_64", "-o", "program", "start.o"]);
        assert!(invoke(&["-v", "-melf_x86_64", "-o", "program", "start.o"]).contains("GNU ld"));
        let image = std::fs::read(dir.join("program")).unwrap();
        assert_eq!(&image[..4], b"\x7fELF");
        let mapped = ["-melf_x86_64", "-o", "program", "start.o"];
        let printed = invoke(&[&["-M"][..], &mapped].concat());
        invoke(&[&["-Map=program.map"][..], &mapped].concat());
        assert!(printed.contains("start.o:(.text)"), "{printed}");
        assert_eq!(
            std::fs::read_to_string(dir.join("program.map")).unwrap(),
            printed
        );
        let compressed = [&["--compress-debug-sections=zlib"][..], &mapped].concat();
        invoke(&compressed);
        let short = [
            "-melf_x86_64",
            "-shared",
            "-hlibshort.so.1",
            "-o",
            "libshort.so",
            "start.o",
        ];
        invoke(&short);
        let library = std::fs::read(dir.join("libshort.so")).unwrap();
        assert!(library.windows(14).any(|w| w == b"libshort.so.1\0"));
    }
}
