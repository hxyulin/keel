#![cfg(all(target_os = "macos", target_arch = "aarch64"))]
use keel_link::{Dylib, Input, Options};
use std::{path::PathBuf, process::Command};
fn checked(cmd: &mut Command) -> std::process::Output {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}
#[test]
fn signed_pie_imports_data_initializers_and_unwind_match_apple() {
    let temp = std::env::temp_dir().join(format!("keel-link-native-{}", std::process::id()));
    std::fs::create_dir_all(&temp).unwrap();
    let sdk = checked(Command::new("xcrun").args(["--show-sdk-path"]));
    let sdk = PathBuf::from(String::from_utf8(sdk.stdout).unwrap().trim());
    let system = Dylib::from_tbd(&sdk.join("usr/lib/libSystem.tbd"), &sdk).unwrap();
    let source = r#"
.globl _main
_main:
.cfi_startproc
stp x29,x30,[sp,#-16]!
mov x29,sp
.cfi_def_cfa x29,16
.cfi_offset x29,-16
.cfi_offset x30,-8
adrp x0,_message@PAGE
add x0,x0,_message@PAGEOFF
bl _puts
adrp x9,_initialized@PAGE
ldr w0,[x9,_initialized@PAGEOFF]
ldp x29,x30,[sp],#16
ret
.cfi_endproc
 .globl _init
_init:
adrp x9,_initialized@PAGE
mov w10,#7
str w10,[x9,_initialized@PAGEOFF]
ret
.section __TEXT,__cstring,cstring_literals
_message:
.asciz "native linker"
.data
_initialized:
.long 0
"#;
    let bytes = keel_asm::assemble_object(source).unwrap();
    let obj = temp.join("fixture.o");
    std::fs::write(&obj, &bytes).unwrap();
    // The Keel assembler has no mod_init_funcs directive yet; use Apple's
    // assembler for this one section and exercise foreign-object ingestion.
    let init_source = temp.join("init.s");
    let init_object = temp.join("init.o");
    std::fs::write(
        &init_source,
        ".section __DATA,__mod_init_func,mod_init_funcs\n.p2align 3\n.quad _init\n",
    )
    .unwrap();
    checked(
        Command::new("clang")
            .arg("-c")
            .arg(&init_source)
            .arg("-o")
            .arg(&init_object),
    );
    let init_bytes = std::fs::read(&init_object).unwrap();
    let owned = keel_asm::assemble(source).unwrap().into_object().unwrap();
    let cached = owned.encode().unwrap();
    let exe = keel_link::link_caches(
        &[Input {
            name: "fixture.o",
            bytes: &cached,
        }],
        &[Input {
            name: "init.o",
            bytes: &init_bytes,
        }],
        Options {
            dylibs: vec![system],
            ..Options::default()
        },
    )
    .unwrap();
    let native = temp.join("native");
    let apple = temp.join("apple");
    keel_link::write_signed(&exe, &native).unwrap();
    checked(
        Command::new("clang")
            .arg(&obj)
            .arg(&init_object)
            .arg("-o")
            .arg(&apple),
    );
    for exe in [&native, &apple] {
        checked(
            Command::new("codesign")
                .args(["--verify", "--strict"])
                .arg(exe),
        );
    }
    let a = Command::new(&native).output().unwrap();
    let b = Command::new(&apple).output().unwrap();
    assert_eq!(
        a.status.code(),
        Some(7),
        "{}",
        String::from_utf8_lossy(&a.stderr)
    );
    assert_eq!(a.status.code(), b.status.code());
    assert_eq!(a.stdout, b.stdout);
    assert_eq!(a.stdout, b"native linker\n");
    checked(Command::new("otool").arg("-l").arg(&native));
    checked(
        Command::new("dyld_info")
            .args(["-imports", "-exports", "-fixups"])
            .arg(&native),
    );
    std::fs::remove_dir_all(temp).unwrap();
}

#[test]
fn debug_map_snapshots_in_memory_inputs_for_standalone_dsym() {
    let temp = std::env::temp_dir().join(format!("keel-link-debug-{}", std::process::id()));
    std::fs::create_dir_all(&temp).unwrap();
    let source = temp.join("memory.c");
    let object = temp.join("original.o");
    std::fs::write(&source, "int gone(void) __attribute__((section(\"__TEXT,__gone\"))); int gone(void) { return 91; }\nint twice(int value) {\n int local = value * 2;\n return local;\n}\nint dead_between(int x) {\n return x * 7;\n}\nint main(void) {\n int result = twice(21);\n return result!=42;\n}\n").unwrap();
    checked(
        Command::new("clang")
            .args(["-g", "-O0", "-c"])
            .arg(&source)
            .arg("-o")
            .arg(&object),
    );
    let bytes = std::fs::read(&object).unwrap();
    std::fs::remove_file(object).unwrap();
    let sdk = checked(Command::new("xcrun").arg("--show-sdk-path"));
    let sdk = PathBuf::from(String::from_utf8(sdk.stdout).unwrap().trim());
    let exe = keel_link::link(
        &[Input {
            name: "in-memory.o",
            bytes: &bytes,
        }],
        Options {
            dylibs: vec![Dylib::from_tbd(&sdk.join("usr/lib/libSystem.tbd"), &sdk).unwrap()],
            debug_directory: Some(temp.join("snapshots")),
            dead_strip: true,
            ..Options::default()
        },
    )
    .unwrap();
    {
        use object::{Object, ObjectSymbol};
        let image = object::File::parse(exe.bytes.as_slice()).unwrap();
        // A function in its own section and one between live functions in
        // __text both go.
        for dead in ["_gone", "_dead_between"] {
            assert!(!image.symbols().any(|s| s.name().unwrap() == dead));
        }
    }
    assert_eq!(exe.debug_objects.len(), 1);
    assert_eq!(exe.debug_objects[0].bytes, bytes);
    assert!(exe.warnings.is_empty());
    let executable = temp.join("memory");
    keel_link::write_signed(&exe, &executable).unwrap();
    let buffered = std::fs::read(&executable).unwrap();
    let warnings = keel_link::link_signed(
        &[Input {
            name: "in-memory.o",
            bytes: &bytes,
        }],
        Options {
            dylibs: vec![Dylib::from_tbd(&sdk.join("usr/lib/libSystem.tbd"), &sdk).unwrap()],
            debug_directory: Some(temp.join("snapshots")),
            dead_strip: true,
            ..Options::default()
        },
        &executable,
    )
    .unwrap();
    assert!(warnings.is_empty());
    assert_eq!(buffered, std::fs::read(&executable).unwrap());
    checked(&mut Command::new(&executable));
    checked(Command::new("dsymutil").arg(&executable));
    // Nor does the dead function keep a stab.
    let nm = checked(Command::new("nm").arg("-a").arg(&executable));
    assert!(!String::from_utf8_lossy(&nm.stdout).contains("dead_between"));
    std::fs::remove_dir_all(temp.join("snapshots")).unwrap();
    let lldb = checked(Command::new("lldb").arg("-b").arg(&executable).args([
        "-o",
        "breakpoint set --file memory.c --line 4",
        "-o",
        "breakpoint set --file memory.c --line 11",
        "-o",
        "run",
        "-o",
        "frame variable",
        "-o",
        "bt",
        "-o",
        "continue",
        "-o",
        "frame variable",
        "-o",
        "continue",
    ]));
    let output = String::from_utf8_lossy(&lldb.stdout);
    // Lines on both sides of the removed function resolve.
    assert!(
        output.contains("local = 42")
            && output.contains("value = 21")
            && output.contains("`main")
            && output.contains("result = 42"),
        "{output}"
    );
    std::fs::remove_dir_all(temp).unwrap();
}

#[test]
fn compact_lsda_and_dwarf_exception_frames_work_after_a_regular_page_boundary() {
    use object::{Object, ObjectSection};
    let temp = std::env::temp_dir().join(format!("keel-link-unwind-pages-{}", std::process::id()));
    std::fs::create_dir_all(&temp).unwrap();
    let mut source = String::from(".text\n");
    // Dead stripping removes unreferenced functions, so the padding is kept
    // explicitly. Equal compact encodings would fold into one entry, so each
    // padding function gets its own FDE, which also keeps the page regular.
    for i in 0..512 {
        source.push_str(&format!(
            ".no_dead_strip _padding{i}\n_padding{i}:\n.cfi_startproc\n.cfi_remember_state\n.cfi_restore_state\nret\n.cfi_endproc\n"
        ));
    }
    // Force only the throwing frame to DWARF without changing its machine
    // instructions. The catch frame retains compact register rules and LSDA.
    source.push_str(&include_str!("../fixtures/compact.s").replace(
        "_compact_throw:\n.cfi_startproc",
        "_compact_throw:\n.cfi_startproc\n.cfi_remember_state\n.cfi_restore_state",
    ));
    let bytes = keel_asm::assemble_object(&source).unwrap();
    let obj = temp.join("mixed.o");
    std::fs::write(&obj, &bytes).unwrap();
    let driver = temp.join("driver.o");
    checked(
        Command::new("clang++")
            .args(["-O2", "-c"])
            .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/compact.cpp"))
            .arg("-o")
            .arg(&driver),
    );
    let driver_bytes = std::fs::read(&driver).unwrap();
    let sdk = checked(Command::new("xcrun").arg("--show-sdk-path"));
    let sdk = PathBuf::from(String::from_utf8(sdk.stdout).unwrap().trim());
    let exe = keel_link::link(
        &[
            Input {
                name: "mixed.o",
                bytes: &bytes,
            },
            Input {
                name: "driver.o",
                bytes: &driver_bytes,
            },
        ],
        Options {
            dead_strip: true,
            dylibs: ["libSystem.tbd", "libc++.tbd"]
                .iter()
                .map(|name| Dylib::from_tbd(&sdk.join("usr/lib").join(name), &sdk).unwrap())
                .collect(),
            ..Options::default()
        },
    )
    .unwrap();
    let image = object::File::parse(exe.bytes.as_slice()).unwrap();
    let unwind = image
        .section_by_name("__unwind_info")
        .unwrap()
        .data()
        .unwrap();
    let word = |at| u32::from_le_bytes(unwind[at..at + 4].try_into().unwrap()) as usize;
    assert_eq!(word(24), 3, "two regular pages plus sentinel");
    let index = word(20);
    let second = word(index + 16);
    assert_eq!(word(second), 2);
    let count = u16::from_le_bytes(unwind[second + 6..second + 8].try_into().unwrap()) as usize;
    let encodings: Vec<_> = (0..count).map(|i| word(second + 12 + i * 8)).collect();
    assert!(encodings.iter().any(|e| e & 0x0f000000 == 0x03000000));
    assert!(encodings.iter().any(|e| e & 0x40000000 != 0));
    assert!(image.section_by_name("__eh_frame").unwrap().size() > 0);
    let native = temp.join("native");
    let apple = temp.join("apple");
    keel_link::write_signed(&exe, &native).unwrap();
    checked(
        Command::new("clang++")
            .arg(&obj)
            .arg(&driver)
            .arg("-o")
            .arg(&apple),
    );
    for executable in [&native, &apple] {
        checked(
            Command::new("codesign")
                .args(["--verify", "--strict"])
                .arg(executable),
        );
        // Each run already gets a fresh ASLR slide.
        checked(&mut Command::new(executable));
    }
    std::fs::remove_dir_all(temp).unwrap();
}

#[test]
fn got_loads_of_fixed_addresses_become_adds() {
    use object::{Object, ObjectSection};
    let main = keel_asm::assemble_object(
        ".globl _main\n_main:\nadrp x8, _value@GOTPAGE\nldr x8, [x8, _value@GOTPAGEOFF]\nldr w0, [x8]\nadrp x9, _other@GOTPAGE\nldr x9, [x9, _other@GOTPAGEOFF]\nldr w1, [x9]\nadd w0, w0, w1\nret\n",
    )
    .unwrap();
    let data = keel_asm::assemble_object(
        ".data\n.globl _value\n_value:\n.long 40\n.globl _other\n_other:\n.long 2\n",
    )
    .unwrap();
    let exe = keel_link::link(
        &[
            Input {
                name: "main.o",
                bytes: &main,
            },
            Input {
                name: "data.o",
                bytes: &data,
            },
        ],
        Options {
            dylibs: vec![Dylib {
                install_name: "/usr/lib/libSystem.B.dylib".into(),
                exports: Default::default(),
                weak_exports: Default::default(),
            }],
            ..Options::default()
        },
    )
    .unwrap();
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    assert_eq!(file.section_by_name("__got").map_or(0, |s| s.size()), 0);
    let text = file.section_by_name("__text").unwrap().data().unwrap();
    let word = |at: usize| u32::from_le_bytes(text[at..at + 4].try_into().unwrap());
    assert_eq!(word(4) & 0xffc0_0000, 0x9100_0000, "ldr became add");
    let path = std::env::temp_dir().join(format!("keel-got-direct-{}", std::process::id()));
    keel_link::write_signed(&exe, &path).unwrap();
    assert_eq!(Command::new(&path).status().unwrap().code(), Some(42));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn equal_c_strings_share_one_copy() {
    use object::{Object, ObjectSection};
    // `_main` returns 42 when the other object's "same", its own "same" and
    // a data pointer to its second "same" all hold one address.
    let main = keel_asm::assemble_object(
        r#".globl _main
_main:
stp x29,x30,[sp,#-16]!
mov x29,sp
bl _other
adrp x8,Lsame@PAGE
add x8,x8,Lsame@PAGEOFF
adrp x9,Lpointer@PAGE
ldr x9,[x9,Lpointer@PAGEOFF]
mov w10,#1
mov w11,#42
cmp x0,x8
ccmp x9,x8,#0,eq
csel w0,w11,w10,eq
ldp x29,x30,[sp],#16
ret
.section __TEXT,__cstring,cstring_literals
Lsame:
.asciz "same"
Lonly:
.asciz "only main"
Lagain:
.asciz "same"
.data
.p2align 3
Lpointer:
.quad Lagain
"#,
    )
    .unwrap();
    let other = keel_asm::assemble_object(
        ".globl _other\n_other:\nadrp x0,Lsame@PAGE\nadd x0,x0,Lsame@PAGEOFF\nret\n.section __TEXT,__cstring,cstring_literals\nLb:\n.asciz \"b\"\nLsame:\n.asciz \"same\"\n",
    )
    .unwrap();
    let exe = keel_link::link(
        &[
            Input {
                name: "main.o",
                bytes: &main,
            },
            Input {
                name: "other.o",
                bytes: &other,
            },
        ],
        Options {
            dylibs: vec![Dylib {
                install_name: "/usr/lib/libSystem.B.dylib".into(),
                exports: Default::default(),
                weak_exports: Default::default(),
            }],
            ..Options::default()
        },
    )
    .unwrap();
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    let strings = file.section_by_name("__cstring").unwrap();
    assert_eq!(strings.data().unwrap(), b"same\0only main\0b\0");
    let path = std::env::temp_dir().join(format!("keel-cstring-{}", std::process::id()));
    keel_link::write_signed(&exe, &path).unwrap();
    assert_eq!(Command::new(&path).status().unwrap().code(), Some(42));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn rebased_pointers_keep_their_top_byte() {
    // clang marks a non-unique C++ type-info name by setting the top bit of
    // its pointer. `_main` returns 42 when the rebased pointer is `_value`
    // with that bit set.
    let source = r#"
.globl _main
_main:
adrp x8, _tagged@PAGE
ldr x8, [x8, _tagged@PAGEOFF]
adrp x9, _value@PAGE
add x9, x9, _value@PAGEOFF
orr x9, x9, #0x8000000000000000
mov w10, #1
mov w11, #42
cmp x8, x9
csel w0, w11, w10, eq
ret
.section __DATA,__const
.p2align 3
_tagged:
.quad _value + 0x8000000000000000
.data
_value:
.long 7
"#;
    let object = keel_asm::assemble_object(source).unwrap();
    // macOS 11 rebases with opcodes; 12 and later with chained fixups.
    for minimum_macos in [11 << 16, 12 << 16] {
        let exe = keel_link::link(
            &[Input {
                name: "tagged.o",
                bytes: &object,
            }],
            Options {
                dylibs: vec![Dylib {
                    install_name: "/usr/lib/libSystem.B.dylib".into(),
                    exports: Default::default(),
                    weak_exports: Default::default(),
                }],
                minimum_macos,
                ..Options::default()
            },
        )
        .unwrap();
        let path = std::env::temp_dir().join(format!("keel-tagged-{}", std::process::id()));
        keel_link::write_signed(&exe, &path).unwrap();
        assert_eq!(Command::new(&path).status().unwrap().code(), Some(42));
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn data_const_is_read_only_after_fixups() {
    // The rebased pointer reads back; writing it faults once dyld protects
    // __DATA_CONST.
    let source = r#"
.globl _main
_main:
adrp x8, _table@PAGE
add x8, x8, _table@PAGEOFF
cmp w0, #1
b.eq Lread
str xzr, [x8]
Lread:
ldr x9, [x8]
ldr w0, [x9]
ret
.section __DATA,__const
.p2align 3
_table:
.quad _value
.data
_value:
.long 7
"#;
    let object = keel_asm::assemble_object(source).unwrap();
    let exe = keel_link::link(
        &[Input {
            name: "const.o",
            bytes: &object,
        }],
        Options {
            dylibs: vec![Dylib {
                install_name: "/usr/lib/libSystem.B.dylib".into(),
                exports: Default::default(),
                weak_exports: Default::default(),
            }],
            ..Options::default()
        },
    )
    .unwrap();
    let path = std::env::temp_dir().join(format!("keel-data-const-{}", std::process::id()));
    keel_link::write_signed(&exe, &path).unwrap();
    assert_eq!(Command::new(&path).status().unwrap().code(), Some(7));
    let status = Command::new(&path).arg("write").status().unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.signal(), Some(10), "{status:?}"); // SIGBUS
    std::fs::remove_file(path).unwrap();
}

#[test]
fn chained_fixups_rebase_bind_and_carry_large_addends() {
    // macOS 12 and later get chained fixups. The second pointer binds with an
    // addend too large for a bind record, so it needs a 64-bit import entry.
    let source = r#"
.globl _main
_main:
adrp x8, _table@PAGE
add x8, x8, _table@PAGEOFF
ldr x10, [x8, #8]
adrp x11, ___stdoutp@GOTPAGE
ldr x11, [x11, ___stdoutp@GOTPAGEOFF]
add x11, x11, #2048
cmp x10, x11
b.ne Lfail
ldr x9, [x8]
ldr w0, [x9]
ret
Lfail:
mov w0, #1
ret
.section __DATA,__const
.p2align 3
_table:
.quad _value
.quad ___stdoutp+2048
.data
_value:
.long 7
"#;
    let sdk = checked(Command::new("xcrun").args(["--show-sdk-path"]));
    let sdk = PathBuf::from(String::from_utf8(sdk.stdout).unwrap().trim());
    let object = keel_asm::assemble_object(source).unwrap();
    for (minimum, chained) in [(11 << 16, false), (13 << 16, true)] {
        let exe = keel_link::link(
            &[Input {
                name: "chained.o",
                bytes: &object,
            }],
            Options {
                dylibs: vec![Dylib::from_tbd(&sdk.join("usr/lib/libSystem.tbd"), &sdk).unwrap()],
                minimum_macos: minimum,
                ..Options::default()
            },
        )
        .unwrap();
        use object::read::macho::{LoadCommandVariant, MachOFile64};
        let file = MachOFile64::<object::Endianness>::parse(exe.bytes.as_slice()).unwrap();
        let mut commands = file.macho_load_commands().unwrap();
        let mut found = false;
        while let Some(command) = commands.next().unwrap() {
            found |= command.cmd() == object::macho::LC_DYLD_CHAINED_FIXUPS;
            if let LoadCommandVariant::DyldInfo(_) = command.variant().unwrap() {
                assert!(!chained);
            }
        }
        assert_eq!(found, chained);
        let path =
            std::env::temp_dir().join(format!("keel-chained-{}-{minimum}", std::process::id()));
        keel_link::write_signed(&exe, &path).unwrap();
        assert_eq!(Command::new(&path).status().unwrap().code(), Some(7));
        std::fs::remove_file(path).unwrap();
    }
}
