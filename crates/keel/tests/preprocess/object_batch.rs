use super::{invoke, success};
use keel_test_support::TempDir;
use std::fs;
use std::process::Output;

fn compile(dir: &TempDir, args: &[&str]) -> Output {
    let mut command = vec!["cc", "-c", "--target=x86_64-linux-gnu", "-nostdinc", "-j4"];
    command.extend_from_slice(args);
    invoke(dir.path(), &command)
}

fn failure(output: Output) -> String {
    assert!(!output.status.success());
    String::from_utf8(output.stderr).unwrap()
}

#[test]
fn independent_objects_use_source_basenames() {
    let dir = TempDir::new("object-batch");
    fs::create_dir(dir.join("src")).unwrap();
    fs::write(dir.join("src/first.c"), "int first(void) { return 1; }\n").unwrap();
    fs::write(dir.join("second.i"), "int second(void) { return 2; }\n").unwrap();
    for budget in ["-j1", "-j2", "-j8"] {
        success(compile(&dir, &[budget, "src/first.c", "second.i"]));
        for (input, output) in [("src/first.c", "first.o"), ("second.i", "second.o")] {
            success(compile(&dir, &[input, "-o", "single.o"]));
            assert_eq!(
                fs::read(dir.join(output)).unwrap(),
                fs::read(dir.join("single.o")).unwrap()
            );
        }
    }
    assert!(!dir.join("src/first.o").exists());
}

#[test]
fn batch_rejects_conflicting_outputs_and_input_kinds_before_compiling() {
    let dir = TempDir::new("object-batch-conflicts");
    fs::create_dir(dir.join("src")).unwrap();
    fs::write(dir.join("a.c"), "int a;\n").unwrap();
    fs::write(dir.join("src/a.c"), "int b;\n").unwrap();
    for (args, message) in [
        (&["a.c", "src/a.c", "-o", "one.o"][..], "cannot use `-o`"),
        (&["a.c", "src/a.c"][..], "duplicate output name `a.o`"),
        (&["a.c", "file.s"][..], "accepts only .c or .i"),
        (&["a.c", "file.o"][..], "accepts only .c or .i"),
        (&["a.c", "file.a"][..], "accepts only .c or .i"),
        (
            &["a.c", "b.c", "--emit-ir"][..],
            "`--emit-ir` is unsupported",
        ),
        (&["a.c", "b.c", "-E"][..], "`-E/-dM` is unsupported"),
        (&["a.c", "b.c", "-S"][..], "`-S` is unsupported"),
        (&["a.c", "b.c", "-j0"][..], "positive count"),
    ] {
        let error = failure(compile(&dir, args));
        assert!(error.contains(message), "{error}");
    }
    for output in ["a.o", "b.o", "one.o"] {
        assert!(!dir.join(output).exists());
    }
}

#[test]
fn batch_groups_warnings_and_errors_in_order_and_continues() {
    let dir = TempDir::new("object-batch-diagnostics");
    fs::write(
        dir.join("first.c"),
        "#if FIRST_MISSING\n#endif\nint first(void) { volatile int a[32]; a[1] = 0; return a[1]; }\n",
    ).unwrap();
    // Qualify for a frontend helper before failing in preprocessing.
    fs::write(
        dir.join("bad.c"),
        format!("/*{}*/\n#error BAD_INPUT\n", " padding".repeat(8 * 1024)),
    )
    .unwrap();
    fs::write(
        dir.join("last.c"),
        "#if LAST_MISSING\n#endif\nint last(void) { return 3; }\n",
    )
    .unwrap();
    let args = [
        "-Wundef",
        "-Wframe-larger-than=16",
        "first.c",
        "bad.c",
        "last.c",
    ];
    let error = failure(compile(&dir, &args));
    let mut end = 0;
    for message in [
        "FIRST_MISSING",
        "warning: first: stack frame",
        "BAD_INPUT",
        "LAST_MISSING",
    ] {
        end += error[end..]
            .find(message)
            .unwrap_or_else(|| panic!("missing {message} in order: {error}"))
            + message.len();
    }
    for output in ["first.o", "last.o"] {
        assert!(!fs::read(dir.join(output)).unwrap().is_empty());
    }
    assert!(!dir.join("bad.o").exists());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 5);
    fs::write(dir.join("bad.o"), "old object").unwrap();
    failure(compile(&dir, &args));
    assert_eq!(fs::read(dir.join("bad.o")).unwrap(), b"old object");

    let warnings = compile(&dir, &["-Wundef", "last.c", "first.c"]);
    let messages = String::from_utf8_lossy(&warnings.stderr);
    assert!(warnings.status.success(), "{messages}");
    assert!(messages.find("LAST_MISSING").unwrap() < messages.find("FIRST_MISSING").unwrap());
}

#[test]
fn a_failed_object_write_keeps_other_objects_and_removes_temporary_output() {
    let dir = TempDir::new("object-batch-write-error");
    fs::write(dir.join("first.c"), "int first;\n").unwrap();
    fs::write(dir.join("blocked.c"), "int blocked;\n").unwrap();
    fs::write(dir.join("last.c"), "int last;\n").unwrap();
    fs::create_dir(dir.join("blocked.o")).unwrap();
    let error = failure(compile(&dir, &["first.c", "blocked.c", "last.c"]));
    assert!(
        error.contains("blocked.o: expected a regular output file"),
        "{error}"
    );
    assert!(dir.join("first.o").is_file());
    assert!(dir.join("blocked.o").is_dir());
    assert!(dir.join("last.o").is_file());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 6);
}

#[test]
fn batch_dependencies_and_saved_temporaries_follow_each_object() {
    let dir = TempDir::new("object-batch-dependencies");
    fs::create_dir(dir.join("system")).unwrap();
    fs::write(dir.join("user.h"), "#define USER 1\n").unwrap();
    fs::write(dir.join("system/system.h"), "#define SYSTEM 2\n").unwrap();
    fs::write(dir.join("a.c"), "#include \"user.h\"\nint a = USER;\n").unwrap();
    fs::write(dir.join("b.c"), "#include <system.h>\nint b = SYSTEM;\n").unwrap();
    for (args, message) in [
        (&["-MD", "a.c", "b.c"][..], "`-MD` is unsupported"),
        (
            &["-MMD", "-MF", "one.d", "a.c", "b.c"][..],
            "`-MF` is unsupported",
        ),
        (
            &["-MMD", "-MTcustom", "a.c", "b.c"][..],
            "`-MT` is unsupported",
        ),
        (
            &["-Wp,-MMD,one.d", "a.c", "b.c"][..],
            "`-Wp,-MMD,FILE` is unsupported",
        ),
    ] {
        let error = failure(compile(&dir, args));
        assert!(error.contains(message), "{error}");
    }
    success(compile(
        &dir,
        &[
            "-MMD",
            "-save-temps=obj",
            "-isystem",
            "system",
            "a.c",
            "b.c",
        ],
    ));
    for stem in ["a", "b"] {
        let read = |ext| fs::read_to_string(dir.join(format!("{stem}.{ext}"))).unwrap();
        let deps = read("d");
        assert!(deps.starts_with(&format!("{stem}.o:")));
        assert!(deps.contains(&format!("{stem}.c")));
        assert_eq!(deps.contains("user.h"), stem == "a");
        assert!(!deps.contains("system.h"));
        assert!(read("i").contains(&format!("int {stem}")));
        assert!(read("s").contains(&format!("\"{stem}\":")));
    }
    assert!(!dir.join("one.d").exists());
}

#[test]
fn cc_lto_still_merges_sources_into_one_object() {
    use object::{Object, ObjectSymbol};
    let dir = TempDir::new("object-batch-lto");
    fs::write(dir.join("a.c"), "int a(void) { return 1; }\n").unwrap();
    fs::write(
        dir.join("b.c"),
        "int a(void); int b(void) { return a(); }\n",
    )
    .unwrap();
    success(invoke(
        dir.path(),
        &[
            "cc",
            "-c",
            "--target=x86_64-linux-gnu",
            "-flto",
            "--reuse-header-lexing",
            "a.c",
            "b.c",
            "-o",
            "merged.o",
        ],
    ));
    let bytes = fs::read(dir.join("merged.o")).unwrap();
    let object = object::File::parse(bytes.as_slice()).unwrap();
    let symbols: Vec<_> = object
        .symbols()
        .filter(|symbol| symbol.is_definition())
        .filter_map(|symbol| symbol.name().ok())
        .collect();
    assert!(
        symbols.contains(&"a") && symbols.contains(&"b"),
        "{symbols:?}"
    );
    assert!(!dir.join("a.o").exists() && !dir.join("b.o").exists());
}
