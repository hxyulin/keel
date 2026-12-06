use keel_link::{Dylib, Input, Library, Options};
use object::read::macho::{LoadCommandVariant, MachHeader, MachOFile64};
use object::{Endianness, Object, ObjectSegment, ObjectSymbol};

const LIBRARY: &str = ".subsections_via_symbols
.text
.globl _add
_add:
add w0, w0, w1
adrp x8, _counter@PAGE
ldr w9, [x8, _counter@PAGEOFF]
add w0, w0, w9
ret
.globl _hidden
.private_extern _hidden
_hidden:
ret
_dead:
ret
.globl _choice
.weak_definition _choice
_choice:
mov w0, #1
ret
.data
.globl _counter
_counter:
.long 40
.globl _pointer
_pointer:
.quad _add
";

fn system() -> Dylib {
    Dylib {
        install_name: "/usr/lib/libSystem.B.dylib".into(),
        exports: Default::default(),
        weak_exports: Default::default(),
    }
}

fn library(dead_strip: bool) -> Vec<u8> {
    let object = keel_asm::assemble_object(LIBRARY).unwrap();
    keel_link::link(
        &[Input {
            name: "lib.o",
            bytes: &object,
        }],
        Options {
            dylibs: vec![system()],
            dead_strip,
            // macOS 13 selects chained fixups, including a weak-coalescing bind.
            minimum_macos: 13 << 16,
            library: Some(Library {
                install_name: "@rpath/libsum.dylib".into(),
                current_version: 2 << 16 | 1 << 8,
                compatibility_version: 2 << 16,
            }),
            ..Options::default()
        },
    )
    .unwrap()
    .bytes
}

#[test]
fn dylib_output_has_identity_exports_and_no_entry() {
    let bytes = library(true);
    let file = MachOFile64::<Endianness>::parse(bytes.as_slice()).unwrap();
    let header = file.macho_header();
    assert_eq!(header.filetype(Endianness::Little), object::macho::MH_DYLIB);
    // MH_NOUNDEFS | MH_DYLDLINK | MH_TWOLEVEL | MH_NO_REEXPORTED_DYLIBS, no MH_PIE.
    let flags = header.flags(Endianness::Little);
    assert_eq!(flags & 0x0030_0085, 0x0010_0085, "{flags:#x}");
    let segments: Vec<_> = file
        .segments()
        .map(|s| (s.name().unwrap().unwrap().to_owned(), s.address()))
        .collect();
    assert_eq!(segments[0], ("__TEXT".into(), 0), "{segments:?}");
    assert!(!segments.iter().any(|(name, _)| name == "__PAGEZERO"));
    let mut commands = file.macho_load_commands().unwrap();
    let mut identity = None;
    while let Some(command) = commands.next().unwrap() {
        assert_ne!(command.cmd(), object::macho::LC_MAIN);
        assert_ne!(command.cmd(), object::macho::LC_LOAD_DYLINKER);
        if let LoadCommandVariant::IdDylib(dylib) = command.variant().unwrap() {
            let name = command
                .string(Endianness::Little, dylib.dylib.name)
                .unwrap();
            identity = Some((
                String::from_utf8(name.to_vec()).unwrap(),
                dylib.dylib.current_version.get(Endianness::Little),
                dylib.dylib.compatibility_version.get(Endianness::Little),
            ));
        }
    }
    assert_eq!(
        identity,
        Some(("@rpath/libsum.dylib".into(), 0x20100, 0x20000))
    );
    // Exports are the dead-strip roots; the private extern and local go.
    let interface = Dylib::from_macho("libsum.dylib", &bytes).unwrap();
    assert_eq!(interface.install_name, "@rpath/libsum.dylib");
    let mut exports: Vec<_> = interface.exports.iter().collect();
    exports.sort_unstable();
    assert_eq!(exports, ["_add", "_choice", "_counter", "_pointer"]);
    assert_eq!(
        interface.weak_exports.iter().collect::<Vec<_>>(),
        ["_choice"]
    );
    let names: Vec<_> = file.symbols().map(|s| s.name().unwrap()).collect();
    assert!(names.contains(&"__mh_dylib_header"));
    assert!(!names.contains(&"_hidden") && !names.contains(&"_dead"));
    assert!(!names.contains(&"__mh_execute_header"));
}

#[test]
fn dylib_reader_rejects_executables_and_objects() {
    let object = keel_asm::assemble_object(".globl _main\n_main:\nret\n").unwrap();
    let error = Dylib::from_macho("main.o", &object).unwrap_err();
    assert!(error.contains("MH_DYLIB"), "{error}");
    let executable = keel_link::link(
        &[Input {
            name: "main.o",
            bytes: &object,
        }],
        Options {
            dylibs: vec![system()],
            ..Options::default()
        },
    )
    .unwrap();
    assert!(Dylib::from_macho("main", &executable.bytes).is_err());
    for n in 0..64 {
        assert!(Dylib::from_macho("short", &library(false)[..n]).is_err());
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn executable_loads_dylib_through_rpath() {
    let dir = std::env::temp_dir().join(format!("keel-dylib-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let image = keel_link::Executable {
        bytes: library(true),
        debug_objects: Vec::new(),
        warnings: Vec::new(),
    };
    keel_link::write_signed(&image, &dir.join("libsum.dylib")).unwrap();
    let interface = Dylib::from_macho("libsum.dylib", &image.bytes).unwrap();
    // add(1, 1) returns 42; the data import adds `counter` again.
    let main = keel_asm::assemble_object(
        ".globl _main
_main:
stp x29, x30, [sp, #-16]!
mov w0, #1
mov w1, #1
bl _add
adrp x8, _counter@GOTPAGE
ldr x8, [x8, _counter@GOTPAGEOFF]
ldr w9, [x8]
add w0, w0, w9
ldp x29, x30, [sp], #16
ret
",
    )
    .unwrap();
    let exe = keel_link::link(
        &[Input {
            name: "main.o",
            bytes: &main,
        }],
        Options {
            dylibs: vec![interface, system()],
            rpaths: vec!["@executable_path".into()],
            minimum_macos: 13 << 16,
            ..Options::default()
        },
    )
    .unwrap();
    keel_link::write_signed(&exe, &dir.join("main")).unwrap();
    let status = std::process::Command::new(dir.join("main"))
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(82));
    assert!(
        std::process::Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict"])
            .arg(dir.join("libsum.dylib"))
            .status()
            .unwrap()
            .success()
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn dso_handle_is_the_private_image_header() {
    let object =
        keel_asm::assemble_object(".globl _main\n_main:\nret\n.data\n.quad ___dso_handle\n")
            .unwrap();
    let exe = keel_link::link(
        &[Input {
            name: "main.o",
            bytes: &object,
        }],
        Options {
            dylibs: vec![system()],
            ..Options::default()
        },
    )
    .unwrap();
    let file = object::File::parse(exe.bytes.as_slice()).unwrap();
    let handle = file
        .symbols()
        .find(|s| s.name() == Ok("___dso_handle"))
        .unwrap();
    assert_eq!(handle.address(), 0x1_0000_0000);
    assert_eq!(handle.scope(), object::SymbolScope::Linkage);
    // Without a reference, the linker defines no handle.
    let plain = library(false);
    let file = object::File::parse(plain.as_slice()).unwrap();
    assert!(!file.symbols().any(|s| s.name() == Ok("___dso_handle")));
}
