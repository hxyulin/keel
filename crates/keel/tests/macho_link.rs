use std::{path::Path, process::Command};

#[test]
fn native_macho_cli_signs_with_explicit_sdk_and_empty_path() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("macho-cli-sign");
    std::fs::create_dir_all(dir.join("sdk/usr/lib")).unwrap();
    std::fs::write(dir.join("sdk/usr/lib/libSystem.tbd"), "--- !tapi-tbd\ntbd-version: 4\ntargets: [arm64-macos]\ninstall-name: '/usr/lib/libSystem.B.dylib'\n").unwrap();
    let object =
        keel_asm::assemble_object(".text\n.globl _main\n_main:\nmov w0,#42\nret\n").unwrap();
    std::fs::write(dir.join("main.o"), object).unwrap();
    let invoke = || {
        Command::new(env!("CARGO_BIN_EXE_keel"))
            .current_dir(&dir)
            .env("PATH", "")
            .env_remove("SDKROOT")
            .args([
                "link",
                "--target",
                "aarch64-apple-darwin",
                "--sysroot",
                "sdk",
                "main.o",
                "-o",
                "program",
            ])
            .output()
            .unwrap()
    };
    let output = invoke();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let signed = std::fs::read(dir.join("program")).unwrap();
    let le32 = |at| u32::from_le_bytes(signed[at..at + 4].try_into().unwrap()) as usize;
    let mut at = 32;
    let mut found = false;
    for _ in 0..le32(16) {
        if le32(at) == 0x1d {
            let offset = le32(at + 8);
            assert_eq!(offset + le32(at + 12), signed.len());
            assert_eq!(&signed[offset..offset + 4], &0xfade0cc0u32.to_be_bytes());
            found = true;
        }
        at += le32(at + 4);
    }
    assert!(found);
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        assert!(
            Command::new("/usr/bin/codesign")
                .args(["--verify", "--strict"])
                .arg(dir.join("program"))
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(
            Command::new(dir.join("program")).status().unwrap().code(),
            Some(42)
        );
    }
    // A mapped input may also be the destination. Atomic installation must not
    // truncate it while the linker still owns its input map. The input gets a
    // new file: macOS can kill a process that maps a file whose inode ran as
    // a signed executable and was then rewritten in place.
    std::fs::remove_file(dir.join("program")).unwrap();
    std::fs::copy(dir.join("main.o"), dir.join("program")).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_keel"))
        .current_dir(&dir)
        .env("PATH", "")
        .args([
            "link",
            "--target",
            "aarch64-apple-darwin",
            "--sysroot",
            "sdk",
            "program",
            "-o",
            "program",
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(std::fs::read(dir.join("program")).unwrap(), signed);
    // Signing failure or bad input cannot replace a previously installed image.
    std::fs::write(dir.join("main.o"), b"invalid").unwrap();
    assert!(!invoke().status.success());
    assert_eq!(std::fs::read(dir.join("program")).unwrap(), signed);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn macho_dead_strip_cli_aliases_drop_dead_undefined_and_require_exports() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("macho-cli-gc");
    std::fs::create_dir_all(dir.join("sdk/usr/lib")).unwrap();
    std::fs::write(dir.join("sdk/usr/lib/libSystem.tbd"), "--- !tapi-tbd\ntbd-version: 4\ntargets: [arm64-macos]\ninstall-name: '/usr/lib/libSystem.B.dylib'\n").unwrap();
    for (name, source) in [
        ("main", ".globl _main\n_main:\nmov w0,#0\nret\n"),
        ("dead", ".globl _dead\n_dead:\nb _missing\n"),
    ] {
        std::fs::write(
            dir.join(format!("{name}.o")),
            keel_asm::assemble_object(source).unwrap(),
        )
        .unwrap();
    }
    let invoke = |extra: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_keel"))
            .current_dir(&dir)
            .env("PATH", "")
            .args([
                "link",
                "--target",
                "aarch64-apple-darwin",
                "--sysroot",
                "sdk",
                "main.o",
                "dead.o",
                "-o",
                "program",
            ])
            .args(extra)
            .output()
            .unwrap()
    };
    assert!(!invoke(&[]).status.success());
    for flag in ["--dead-strip", "-dead_strip"] {
        let result = invoke(&[flag]);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let result = invoke(&[flag, "--require-export", "_dead"]);
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("_missing"));
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn macho_icf_cli_gives_identical_functions_one_address() {
    use object::{Object, ObjectSymbol};
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("macho-cli-icf");
    std::fs::create_dir_all(dir.join("sdk/usr/lib")).unwrap();
    std::fs::write(dir.join("sdk/usr/lib/libSystem.tbd"), "--- !tapi-tbd\ntbd-version: 4\ntargets: [arm64-macos]\ninstall-name: '/usr/lib/libSystem.B.dylib'\n").unwrap();
    std::fs::write(
        dir.join("main.o"),
        keel_asm::assemble_object(
            ".globl _main, _first, _second\n_main:\nb _second\n\
             _first:\nadd w0,w0,#1\nret\n_second:\nadd w0,w0,#1\nret\n.subsections_via_symbols\n",
        )
        .unwrap(),
    )
    .unwrap();
    let addresses = |extra: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_keel"))
            .current_dir(&dir)
            .env("PATH", "")
            .args(["link", "--target", "aarch64-apple-darwin"])
            .args(["--sysroot", "sdk", "main.o", "-o", "program"])
            .args(extra)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let image = std::fs::read(dir.join("program")).unwrap();
        let image = object::File::parse(&*image).unwrap();
        ["_first", "_second"].map(|name| {
            let symbol = image.symbols().find(|s| s.name() == Ok(name));
            symbol.unwrap().address()
        })
    };
    let [first, second] = addresses(&[]);
    assert_eq!(second, first + 8);
    assert_eq!(addresses(&["--icf"]), [first, first]);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn macho_strip_cli_leaves_local_symbols_out() {
    use object::{Object, ObjectSymbol};
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("macho-cli-strip");
    std::fs::create_dir_all(dir.join("sdk/usr/lib")).unwrap();
    std::fs::write(dir.join("sdk/usr/lib/libSystem.tbd"), "--- !tapi-tbd\ntbd-version: 4\ntargets: [arm64-macos]\ninstall-name: '/usr/lib/libSystem.B.dylib'\n").unwrap();
    std::fs::write(
        dir.join("main.o"),
        keel_asm::assemble_object(
            ".globl _main\n.private_extern _hidden\n_main:\nbl _hidden\nb _local\n\
             _hidden:\nret\n_local:\nret\n.subsections_via_symbols\n",
        )
        .unwrap(),
    )
    .unwrap();
    let names = |extra: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_keel"))
            .current_dir(&dir)
            .env("PATH", "")
            .args(["link", "--target", "aarch64-apple-darwin"])
            .args(["--sysroot", "sdk", "main.o", "-o", "program"])
            .args(extra)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let image = std::fs::read(dir.join("program")).unwrap();
        let image = object::File::parse(&*image).unwrap();
        let mut names: Vec<_> = image
            .symbols()
            .map(|s| s.name().unwrap().to_owned())
            .collect();
        names.sort();
        names
    };
    let exported = ["__mh_execute_header", "_main"];
    assert_eq!(
        names(&[]),
        ["__mh_execute_header", "_hidden", "_local", "_main"]
    );
    assert_eq!(names(&["-x"]), exported);
    assert_eq!(names(&["--strip-local-symbols"]), exported);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn explicit_libraries_take_precedence_over_libsystem() {
    use object::Object;
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("macho-cli-library-order");
    std::fs::create_dir_all(dir.join("sdk/usr/lib")).unwrap();
    for (library, symbols) in [("System", "_shared, _only"), ("other", "_shared")] {
        std::fs::write(
            dir.join(format!("sdk/usr/lib/lib{library}.tbd")),
            format!(
                "--- !tapi-tbd\ntbd-version: 4\ntargets: [arm64-macos]\n\
                 install-name: '/usr/lib/lib{library}.dylib'\n\
                 exports:\n  - targets: [arm64-macos]\n    symbols: [{symbols}]\n"
            ),
        )
        .unwrap();
    }
    std::fs::write(
        dir.join("main.o"),
        keel_asm::assemble_object(".globl _main\n_main:\nbl _shared\nbl _only\nret\n").unwrap(),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_keel"))
        .current_dir(&dir)
        .args(["link", "--target", "aarch64-apple-darwin"])
        .args(["--sysroot", "sdk", "main.o", "-lother", "-o", "program"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let image = std::fs::read(dir.join("program")).unwrap();
    let image = object::File::parse(&*image).unwrap();
    let mut imports: Vec<_> = image
        .imports()
        .unwrap()
        .iter()
        .map(|i| {
            (
                String::from_utf8(i.name().to_vec()).unwrap(),
                String::from_utf8(i.library().to_vec()).unwrap(),
            )
        })
        .collect();
    imports.sort();
    assert_eq!(
        imports,
        [
            ("_only".into(), "/usr/lib/libSystem.dylib".into()),
            ("_shared".into(), "/usr/lib/libother.dylib".into()),
        ]
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn exported_weak_odr_addresses_agree_across_objects() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("macho-cli-weak-odr");
    std::fs::create_dir_all(dir.join("sdk/usr/lib")).unwrap();
    std::fs::write(dir.join("sdk/usr/lib/libSystem.tbd"), "--- !tapi-tbd\ntbd-version: 4\ntargets: [arm64-macos]\ninstall-name: '/usr/lib/libSystem.B.dylib'\n").unwrap();
    let keel = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_keel"))
            .current_dir(&dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    // Each unit defines the same exported and hidden weak_odr symbols and
    // returns their addresses.
    for unit in ["a", "b"] {
        let source = format!(
            "data @shared = weak_odr align 8 {{ i64 42 }}\n\
             data @hidden_shared = weak_odr hidden align 8 {{ i64 43 }}\n\
             func @answer() -> i64 weak_odr {{\nblock0:\n v0 = iconst.i64 42\n return v0\n}}\n\
             func @shared_{unit}() -> ptr {{\nblock0:\n v0 = symbol_addr @shared\n return v0\n}}\n\
             func @hidden_{unit}() -> ptr {{\nblock0:\n v0 = symbol_addr @hidden_shared\n return v0\n}}\n\
             func @answer_{unit}() -> ptr {{\nblock0:\n v0 = symbol_addr @answer\n return v0\n}}\n"
        );
        std::fs::write(dir.join(format!("{unit}.keel")), source).unwrap();
    }
    // The exit status has one bit per failed check.
    let mut main = String::new();
    for unit in ["a", "b"] {
        main += &format!(
            "decl @shared_{unit}() -> ptr\ndecl @hidden_{unit}() -> ptr\ndecl @answer_{unit}() -> ptr\n"
        );
    }
    main += "func @main() -> i32 {\nblock0:\n\
             v0 = call @shared_a()\n v1 = call @shared_b()\n\
             v2 = call @answer_a()\n v3 = call @answer_b()\n\
             v4 = call @hidden_a()\n v5 = call @hidden_b()\n\
             v6 = load.i64 v0\n v7 = call_indirect v2() : () -> i64\n\
             v8 = iconst.i64 42\n v9 = iconst.i32 0\n\
             v10 = icmp.ne v0, v1\n v11 = iconst.i32 1\n v12 = select v10, v11, v9\n\
             v13 = icmp.ne v2, v3\n v14 = iconst.i32 2\n v15 = select v13, v14, v9\n\
             v16 = icmp.ne v4, v5\n v17 = iconst.i32 4\n v18 = select v16, v17, v9\n\
             v19 = icmp.ne v6, v8\n v20 = iconst.i32 8\n v21 = select v19, v20, v9\n\
             v22 = icmp.ne v7, v8\n v23 = iconst.i32 16\n v24 = select v22, v23, v9\n\
             v25 = or v12, v15\n v26 = or v25, v18\n v27 = or v26, v21\n v28 = or v27, v24\n\
             return v28\n}\n";
    std::fs::write(dir.join("main.keel"), main).unwrap();
    for unit in ["a", "b", "main"] {
        keel(&[
            "compile",
            "--target",
            "aarch64-apple-darwin",
            "--emit-object",
            &format!("{unit}.keel"),
            "-o",
            &format!("{unit}.o"),
        ]);
    }
    keel(&[
        "link",
        "--target",
        "aarch64-apple-darwin",
        "--sysroot",
        "sdk",
        "main.o",
        "a.o",
        "b.o",
        "-o",
        "program",
    ]);
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    assert_eq!(
        Command::new(dir.join("program")).status().unwrap().code(),
        Some(0)
    );
}

#[test]
fn dylib_output_links_through_search_paths_and_rpath() {
    use object::Object;
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("macho-cli-dylib");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("sdk/usr/lib")).unwrap();
    std::fs::create_dir_all(dir.join("out")).unwrap();
    std::fs::write(dir.join("sdk/usr/lib/libSystem.tbd"), "--- !tapi-tbd\ntbd-version: 4\ntargets: [arm64-macos]\ninstall-name: '/usr/lib/libSystem.B.dylib'\n").unwrap();
    for (name, source) in [
        ("lib.o", ".globl _value\n_value:\nmov w0,#40\nret\n"),
        ("helper.o", ".globl _helper\n_helper:\nmov w0,#2\nret\n"),
        (
            "main.o",
            ".globl _main\n_main:\nstp x29,x30,[sp,#-16]!\nbl _value\nmov w19,w0\nbl _helper\nadd w0,w0,w19\nldp x29,x30,[sp],#16\nret\n",
        ),
    ] {
        std::fs::write(dir.join(name), keel_asm::assemble_object(source).unwrap()).unwrap();
    }
    let keel = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_keel"))
            .current_dir(&dir)
            .args(args)
            .output()
            .unwrap();
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    let link = [
        "link",
        "--target",
        "aarch64-apple-darwin",
        "--sysroot",
        "sdk",
    ];
    let (ok, stderr) = keel(&[&link[..], &["-install_name", "x", "lib.o", "-o", "out/x"]].concat());
    assert!(!ok && stderr.contains("require -dylib"), "{stderr}");
    let (ok, stderr) = keel(
        &[
            &link[..],
            &["-dylib", "lib.o", "-install_name", "@rpath/libvalue.dylib"],
            &["-current_version", "1.2", "-o", "out/libvalue.dylib"],
        ]
        .concat(),
    );
    assert!(ok, "{stderr}");
    let (ok, stderr) = keel(&[
        "archive",
        "--target",
        "aarch64-apple-darwin",
        "-o",
        "out/libhelper.a",
        "helper.o",
    ]);
    assert!(ok, "{stderr}");
    let (ok, stderr) = keel(
        &[
            &link[..],
            &[
                "main.o",
                "-Lout",
                "-lvalue",
                "-lhelper",
                "-rpath",
                "@executable_path/out",
            ],
            &["-o", "program"],
        ]
        .concat(),
    );
    assert!(ok, "{stderr}");
    let image = std::fs::read(dir.join("program")).unwrap();
    let image = object::File::parse(&*image).unwrap();
    let imports: Vec<_> = image
        .imports()
        .unwrap()
        .iter()
        .map(|i| {
            (
                String::from_utf8(i.name().to_vec()).unwrap(),
                String::from_utf8(i.library().to_vec()).unwrap(),
            )
        })
        .collect();
    assert_eq!(imports, [("_value".into(), "@rpath/libvalue.dylib".into())]);
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    assert_eq!(
        Command::new(dir.join("program")).status().unwrap().code(),
        Some(42)
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn deployment_target_defaults_to_environment_then_sdk_version() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("macho-cli-deployment");
    std::fs::create_dir_all(dir.join("sdk/usr/lib")).unwrap();
    std::fs::write(dir.join("sdk/usr/lib/libSystem.tbd"), "--- !tapi-tbd\ntbd-version: 4\ntargets: [arm64-macos]\ninstall-name: '/usr/lib/libSystem.B.dylib'\n").unwrap();
    std::fs::write(dir.join("sdk/SDKSettings.json"), r#"{"Version":"14.2"}"#).unwrap();
    let object =
        keel_asm::assemble_object(".text\n.globl _main\n_main:\nmov w0,#42\nret\n").unwrap();
    std::fs::write(dir.join("main.o"), object).unwrap();
    // Returns the build-version minimum and whether fixups are chained.
    let link = |environment: Option<&str>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_keel"));
        command
            .current_dir(&dir)
            .env_remove("SDKROOT")
            .env_remove("MACOSX_DEPLOYMENT_TARGET");
        if let Some(value) = environment {
            command.env("MACOSX_DEPLOYMENT_TARGET", value);
        }
        let output = command
            .args([
                "link",
                "--target",
                "aarch64-apple-darwin",
                "--sysroot",
                "sdk",
            ])
            .args(["main.o", "-o", "program"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let image = std::fs::read(dir.join("program")).unwrap();
        let le32 = |at: usize| u32::from_le_bytes(image[at..at + 4].try_into().unwrap());
        let (mut at, mut minimum, mut chained) = (32, 0, false);
        for _ in 0..le32(16) {
            match le32(at) {
                0x32 => minimum = le32(at + 12),
                0x8000_0034 => chained = true,
                _ => {}
            }
            at += le32(at + 4) as usize;
        }
        (minimum, chained)
    };
    assert_eq!(link(None), (14 << 16 | 2 << 8, true));
    assert_eq!(link(Some("11.0")), (11 << 16, false));
}
