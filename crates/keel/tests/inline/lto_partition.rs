//! `-flto-partition=balanced`: a program optimized in units is the program
//! that `-flto` builds whole, for every thread count.
use std::{fs, path::Path, path::PathBuf, process::Command};

fn output(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_keel"))
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn keel(dir: &Path, args: &[&str]) {
    let output = output(dir, args);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{args:?}: {stderr}");
}

fn directory(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("lto-partition-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    for (file, text) in files {
        fs::write(dir.join(file), text).unwrap();
    }
    dir
}

const A: &str = include_str!("lto_partition/a.c");
const B: &str = include_str!("lto_partition/b.c");
const MAIN: &str = include_str!("lto_partition/main.c");
const PROGRAM: [(&str, &str); 3] = [("a.c", A), ("b.c", B), ("main.c", MAIN)];
const SPLIT: [&str; 3] = ["cc", "-flto", "-flto-partition=balanced"];
const TARGETS: [&str; 3] = [
    "aarch64-apple-darwin",
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
];

/// Every level, with and without `--internalize`: function and object
/// identity, statics, tables in sections, start-up order, thread-locals, weak
/// definitions and labels as values.
#[cfg(any(
    all(target_arch = "aarch64", target_os = "macos"),
    all(target_arch = "x86_64", target_os = "linux")
))]
#[test]
fn units_keep_identity_storage_and_startup_order() {
    let dir = directory("semantics", &PROGRAM);
    std::thread::scope(|scope| {
        for level in ["-O0", "-O1", "-O2", "-O3", "-Os"] {
            for whole in [false, true] {
                let dir = &dir;
                scope.spawn(move || {
                    let bin = format!("bin{level}-{whole}");
                    let object = format!("{bin}.o");
                    let internalize: &[&str] = if whole {
                        &["--internalize", "main"]
                    } else {
                        &[]
                    };
                    let rest = ["a.c", "b.c", "main.c", "--emit-object", "-o", &object];
                    let args = [&SPLIT[..], &[level, "--verify-each"], internalize, &rest].concat();
                    keel(dir, &args);
                    let link = Command::new("clang")
                        .current_dir(dir)
                        .args([&object, "-o", &bin])
                        .status();
                    assert!(link.unwrap().success(), "{bin}");
                    let status = Command::new(dir.join(&bin)).status().unwrap();
                    assert_eq!(status.code(), Some(0), "{bin}");
                });
            }
        }
    });
    fs::remove_dir_all(dir).unwrap();
}

/// The bytes depend on the inputs alone, and the object has the linkage of
/// the whole build.
#[test]
fn units_give_the_same_bytes_and_the_linkage_of_the_whole_build() {
    use object::{Object, ObjectSymbol};
    let dir = directory("bytes", &PROGRAM);
    let globals = |file: &str| {
        let bytes = fs::read(dir.join(file)).unwrap();
        let object = object::File::parse(bytes.as_slice()).unwrap();
        let mut names: Vec<_> = object
            .symbols()
            .filter(|s| s.is_global() || s.is_undefined())
            .map(|s| (s.name().unwrap().to_owned(), s.is_undefined(), s.is_weak()))
            .collect();
        names.sort();
        names
    };
    for target in TARGETS {
        for internalize in [&[][..], &["--internalize", "main"]] {
            let build = |partition: &str, extra: &[&str], out: &str| {
                let base = ["cc", "-O", "-flto", partition, "--target", target];
                let rest = ["a.c", "b.c", "main.c", "--emit-object", "-o", out];
                keel(&dir, &[&base[..], internalize, extra, &rest].concat());
            };
            build("-flto-partition=none", &[], "whole.o");
            build("-flto-partition=balanced", &[], "split.o");
            let split = fs::read(dir.join("split.o")).unwrap();
            assert!(split != fs::read(dir.join("whole.o")).unwrap(), "{target}");
            assert_eq!(globals("split.o"), globals("whole.o"), "{target}");
            for threads in ["1", "3", "8", "20"] {
                let extra = ["--opt-threads", threads, "--codegen-threads", threads];
                build("-flto-partition=balanced", &extra, "again.o");
                let again = fs::read(dir.join("again.o")).unwrap();
                assert!(split == again, "{target}: {threads} threads");
            }
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

/// Splitting must not inline what the whole build may not.
#[test]
fn interposable_functions_stay_calls() {
    let a = "int step(int x) { return x + 1; }\n";
    let b = "int step(int);\nint walk(int x) { return step(x) + step(x + 2); }\n";
    let dir = directory("interposition", &[("a.c", a), ("b.c", b)]);
    for (intent, calls) in [(&[][..], 2), (&["--link-intent", "executable"], 0)] {
        let rest = ["-O", "--emit-ir", "a.c", "b.c", "-o", "out.keel"];
        keel(&dir, &[&SPLIT[..], intent, &rest].concat());
        let text = fs::read_to_string(dir.join("out.keel")).unwrap();
        assert_eq!(text.matches("call @step").count(), calls, "{text}");
        assert!(text.contains("func @step"), "{text}");
    }
    fs::remove_dir_all(dir).unwrap();
}

/// What cannot be split is built whole, with the bytes of that build.
#[test]
fn programs_that_cannot_be_split_are_built_whole() {
    // The macro makes the name `hidden_1` out of two parts.
    let assembly = "static int hidden_1(int x) { return x * 3; }\n\
        __asm__(\".macro use n\\n.quad hidden_\\\\n\\n.endm\\n.data\\nuse 1\\n.text\\n\");\n\
        int keep(int x) { return hidden_1(x) + hidden_1(x + 1); }\n";
    let main = "int keep(int);\nint main(int n, char **v) { return keep(n); }\n";
    let dir = directory("fallback", &[("asm.c", assembly), ("main.c", main)]);
    let same = |args: &[&str]| {
        for partition in ["none", "balanced"] {
            let flag = format!("-flto-partition={partition}");
            keel(&dir, &[args, &[&flag, "-o", partition]].concat());
        }
        let [none, balanced] = ["none", "balanced"].map(|f| fs::read(dir.join(f)).unwrap());
        assert!(none == balanced, "{args:?}");
    };
    let linux = ["--target", "x86_64-unknown-linux-gnu"];
    let files = ["asm.c", "main.c"];
    // The C frontend orders functions differently for units, so merge IR.
    for (input, output) in [("asm.c", "asm.keel"), ("main.c", "main.keel")] {
        keel(
            &dir,
            &[&["cc", "--emit-ir"], &linux[..], &[input, "-o", output]].concat(),
        );
    }
    let merged = ["asm.keel", "main.keel"];
    same(&[&["compile", "-O"], &linux[..], &merged].concat());
    // No level, so no pass to share out.
    same(&[&["cc", "-flto"], &linux[..], &files].concat());
    // Debug info does not survive merging, and one input needs none.
    keel(
        &dir,
        &[
            "cc",
            "-g",
            "--opt-tier",
            "none",
            "--emit-ir",
            "main.c",
            "-o",
            "debug.keel",
        ],
    );
    same(&["compile", "-O", "-g", "debug.keel"]);
    fs::remove_dir_all(dir).unwrap();
}

/// Assembly in one unit reaches private symbols of another by name.
#[test]
fn assembly_keeps_the_names_it_uses() {
    let mut a = String::from("static int from_module_asm(int x) { return x * 5; }\n");
    a.push_str(
        "static int from_inline_asm(int x) { return x * 7; }\nstatic const int seven = 7;\n",
    );
    a.push_str("__asm__(\".data\\n.quad from_module_asm\\n.text\\n\");\n");
    a.push_str("int user(void) { long p; __asm__(\"lea from_inline_asm(%%rip), %0\" : \"=r\"(p)); return p != 0; }\n");
    a.push_str(
        "int reader(void) { int v; __asm__(\"movl seven(%%rip), %0\" : \"=r\"(v)); return v; }\n",
    );
    for i in 0..24 {
        a.push_str(&format!(
            "__attribute__((noinline)) int use{i}(int x) {{ return from_module_asm(x + {i}) + from_inline_asm(x) + seven; }}\n"
        ));
    }
    let dir = directory("assembly", &[("a.c", &a)]);
    let args = [
        "-O",
        "--target",
        "x86_64-unknown-linux-gnu",
        "a.c",
        "-o",
        "a.s",
    ];
    keel(&dir, &[&SPLIT[..], &args].concat());
    let text = fs::read_to_string(dir.join("a.s")).unwrap();
    for name in ["from_module_asm", "from_inline_asm", "seven"] {
        assert_eq!(text.matches(&format!("\n\"{name}\":")).count(), 1, "{name}");
    }
    assert_eq!(text.matches(".quad from_module_asm").count(), 1);
    fs::remove_dir_all(dir).unwrap();
}

/// Personality routines and landing pads stay with their functions.
#[test]
fn unwinding_functions_keep_their_personality() {
    let mut text = String::from(
        "decl @may_throw(i32) -> i32\ndecl @__gxx_personality_v0()\ndecl data @_ZTIi\n",
    );
    for i in 0..12 {
        text.push_str(&format!(
            "func @guard{i}(i32) -> i32 local personality @__gxx_personality_v0 {{\nblock0(v0: i32):\n    \
             v1 = invoke @may_throw(v0), block1, block2\nblock1:\n    return v1\nblock2:\n    \
             v2, v3 = landingpad catch @_ZTIi, cleanup\n    v4 = iconst.i32 {i}\n    return v4\n}}\n\
             func @call{i}(i32) -> i32 {{\nblock0(v0: i32):\n    v1 = call @guard{i}(v0)\n    \
             v2 = call @guard{}(v1)\n    return v2\n}}\n",
            (i + 1) % 12
        ));
    }
    let dir = directory("unwind", &[("in.keel", &text)]);
    // The other targets do not support exceptions.
    let args = ["compile", "-O", "--verify-each", "-flto-partition=balanced"];
    let rest = ["--target", "aarch64-apple-darwin", "in.keel", "-o", "out.s"];
    keel(&dir, &[&args[..], &rest].concat());
    let asm = fs::read_to_string(dir.join("out.s")).unwrap();
    let count = |text: &str| asm.lines().filter(|l| l.trim().starts_with(text)).count();
    assert!(count(".cfi_personality") >= 12, "{asm}");
    assert_eq!(count(".cfi_personality"), count(".cfi_lsda"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn partition_options_are_checked() {
    let dir = directory("options", &[("a.c", "int main(void) { return 0; }\n")]);
    for (args, error) in [
        (
            &["cc", "-flto-partition=balanced", "a.c"][..],
            "needs `-flto`",
        ),
        (
            &["cc", "-flto", "-flto-partition=max", "a.c"],
            "expected `-flto-partition=balanced`",
        ),
        (
            &[
                "cc",
                "-O",
                "-flto",
                "-flto-partition=balanced",
                "--opt-report",
                "r.json",
                "a.c",
            ],
            "use `-flto-partition=none`",
        ),
    ] {
        let output = output(&dir, args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains(error),
            "{args:?}: {stderr}"
        );
    }
    // The last one wins, and the default needs no `-flto`.
    keel(
        &dir,
        &[
            "cc",
            "-flto-partition=balanced",
            "-flto-partition=none",
            "a.c",
            "-o",
            "a.s",
        ],
    );
    fs::remove_dir_all(dir).unwrap();
}

/// Units agree on the signatures that `word-pairs` changes, although only the
/// unit with the definition sees why `kept` stays as it is.
#[test]
fn units_agree_on_split_struct_parameters() {
    let program = [
        (
            "a.c",
            "typedef struct { long x, y; } P; __attribute__((noinline)) long kept(P p, long *restrict q) { *q = p.x; return p.y + *q; } __attribute__((noinline)) P split(P p) { P r = {p.y, p.x}; return r; }",
        ),
        (
            "b.c",
            "typedef struct { long x, y; } P; long kept(P, long *restrict); P split(P); long both(P p) { long q; return kept(split(p), &q) + q; }",
        ),
        (
            "main.c",
            "typedef struct { long x, y; } P; long both(P); int main(void) { P p = {3, 40}; return both(p) != 83; }",
        ),
    ];
    let dir = directory("pairs", &program);
    for target in TARGETS {
        for level in ["-O2", "-O3", "-Os"] {
            let base = [level, "--verify-each", "--target", target];
            let files = ["a.c", "b.c", "main.c", "--emit-object", "-o", "out.o"];
            keel(&dir, &[&SPLIT[..], &base, &files].concat());
        }
    }
    fs::remove_dir_all(dir).unwrap();
}
