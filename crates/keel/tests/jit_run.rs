//! `keel run`: programs compiled and run in process under keel-jit behave
//! as the same programs built by clang.
#![cfg(all(target_arch = "aarch64", target_os = "macos"))]
use keel_test_support::{TempDir, clang, skip};
use std::path::Path;
use std::process::{Command, Output};

fn keel_run(args: &[&str], dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_keel"))
        .arg("run")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("keel runs")
}

/// Every `keel-c/tests/programs/*.c` prints the same output and exits with
/// the same status under `keel run`, unoptimized and with `-O`, as when
/// clang builds it.
#[test]
fn c_programs_match_clang() {
    let Some(clang) = clang() else {
        skip!("clang is required for the reference programs");
    };
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../keel-c/tests/programs");
    let work = TempDir::new("jit-run");
    let mut paths: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "c"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty());
    let mut failures = Vec::new();
    for path in &paths {
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        let reference = work.join(&stem);
        let built = clang
            .command()
            .args(["-std=c11", "-w", "-o"])
            .arg(&reference)
            .arg(path)
            .arg("-lm")
            .output()
            .unwrap();
        assert!(built.status.success(), "clang failed on {stem}");
        let mut want = Command::new(&reference).output().unwrap();
        if stem == "alignment" {
            // Darwin's loader sometimes gives the reference TLS variable
            // 16-byte alignment. The JIT must always honor the requested 32.
            want.stdout = String::from_utf8(want.stdout)
                .unwrap()
                .replace("thread 32 16 9\n", "thread 32 0 9\n")
                .into_bytes();
        }
        for options in [&[][..], &["-O"]] {
            let mut args = options.to_vec();
            args.push(path.to_str().unwrap());
            let got = keel_run(&args, work.path());
            if stem == "alignment" {
                assert!(
                    String::from_utf8_lossy(&got.stdout)
                        .lines()
                        .any(|line| line == "thread 32 0 9")
                );
            }
            if got.status.code() != want.status.code() || got.stdout != want.stdout {
                failures.push(format!(
                    "{stem} {options:?}: exit {:?}, expected {:?}\n--- keel run:\n{}{}--- clang:\n{}",
                    got.status.code(),
                    want.status.code(),
                    String::from_utf8_lossy(&got.stdout),
                    String::from_utf8_lossy(&got.stderr),
                    String::from_utf8_lossy(&want.stdout),
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn option_values_and_program_arguments_can_look_like_inputs() {
    let work = TempDir::new("jit-run-options");
    std::fs::write(work.join("inc.c"), "#define RESULT 31\n").unwrap();
    std::fs::write(
        work.join("main.c"),
        "int main(int argc, char **argv) { return argc == 2 && argv[1][0] == 'x' ? RESULT : 1; }",
    )
    .unwrap();
    for args in [
        &["-include", "inc.c", "main.c", "x.o"][..],
        &["-include", "inc.c", "-L", "unused.a", "main.c", "--", "x.o"],
    ] {
        let out = keel_run(args, work.path());
        assert_eq!(
            out.status.code(),
            Some(31),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn complex_division_resolves_on_both_darwin_routes() {
    let work = TempDir::new("jit-run-complex");
    std::fs::write(work.join("main.c"), r"
        volatile double divisor = 2;
        int main(void) {
            double _Complex d = (6. + 2.i) / (divisor + 2.i);
            float _Complex f = (8.f + 4.fi) / ((float)divisor + 2.fi);
            return __real__ d == 2 && __imag__ d == -1 && __real__ f == 3 && __imag__ f == -1 ? 23 : 1;
        }
    ").unwrap();
    let out = keel_run(&["main.c"], work.path());
    assert_eq!(
        out.status.code(),
        Some(23),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for args in [
        &["cc", "-c", "main.c", "-o", "main.o"][..],
        &["link", "main.o", "-o", "prog"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_keel"))
            .current_dir(work.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(
        Command::new(work.join("prog")).status().unwrap().code(),
        Some(23)
    );
    assert!(
        Command::new(env!("CARGO_BIN_EXE_keel"))
            .current_dir(work.path())
            .args(["archive", "-o", "libcomplex.a", "main.o"])
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(work.join("stub.c"), "int unused;").unwrap();
    for args in [&["libcomplex.a"][..], &["-L.", "-lcomplex", "stub.c"]] {
        let out = keel_run(args, work.path());
        assert_eq!(
            out.status.code(),
            Some(23),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Arguments, environment, constructors, `atexit` handlers and the exit
/// status pass through, and `.o` and `.a` inputs load beside C sources.
#[test]
fn arguments_environment_and_exit_status_pass_through() {
    let Some(clang) = clang() else {
        skip!("clang is required to build the object inputs");
    };
    let work = TempDir::new("jit-run-args");
    std::fs::write(
        work.join("main.c"),
        r#"
        #include <stdio.h>
        #include <stdlib.h>
        int from_object(void);
        int from_archive(void);
        static int ready;
        __attribute__((constructor)) static void init(void) { ready = 1; }
        static void bye(void) { puts("atexit"); }
        int main(int argc, char **argv) {
            atexit(bye);
            for (int i = 0; i < argc; i++) printf("%s|", argv[i]);
            printf("\n%s %d %d %d\n", getenv("KEEL_RUN_TEST"), ready, from_object(), from_archive());
            return argc;
        }
        "#,
    )
    .unwrap();
    std::fs::write(work.join("object.c"), "int from_object(void) { return 7; }").unwrap();
    std::fs::write(
        work.join("member.c"),
        "int from_archive(void) { return 9; }",
    )
    .unwrap();
    for name in ["object", "member"] {
        let out = clang
            .command()
            .args(["-c", "-o", &format!("{name}.o"), &format!("{name}.c")])
            .current_dir(work.path())
            .output()
            .unwrap();
        assert!(out.status.success());
    }
    let member = std::fs::read(work.join("member.o")).unwrap();
    let archive = keel_link::archive::build(
        &[keel_link::Input {
            name: "member.o",
            bytes: &member,
        }],
        keel_codegen::Target::Aarch64AppleDarwin,
    )
    .unwrap();
    std::fs::write(work.join("libmember.a"), archive).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_keel"))
        .args(["run", "main.c", "object.o", "libmember.a", "--", "a b", "c"])
        .env("KEEL_RUN_TEST", "set")
        .current_dir(work.path())
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "main|a b|c|\nset 1 7 9\natexit\n"
    );
    assert_eq!(out.status.code(), Some(3));
    // Without `--`, the first input is the program and the rest are arguments.
    let out = keel_run(&["object.c", "main.c"], work.path());
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no loaded image defines `main`"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A C++ exception thrown and caught in clang-built code from an archive
/// unwinds through a frame keel compiled, all under the JIT.
/// `-l`, `-framework` and `-L` open native libraries as `ld` finds them:
/// `.tbd` stubs for libraries in the dyld shared cache, framework binaries
/// and dylibs in a given directory.
#[test]
fn native_libraries_load_like_ld() {
    let work = TempDir::new("jit-run-libraries");
    std::fs::write(
        work.join("iconv.c"),
        r#"
        #include <iconv.h>
        #include <stdio.h>
        #include <string.h>
        int main(void) {
            iconv_t cd = iconv_open("UTF-16BE", "UTF-8");
            if (cd == (iconv_t)-1) return 1;
            char in[] = "h\xc3\xa9", out[16], *ip = in, *op = out;
            size_t il = strlen(in), ol = sizeof out;
            if (iconv(cd, &ip, &il, &op, &ol) == (size_t)-1) return 2;
            for (char *p = out; p < op; p++) printf("%02x", (unsigned char)*p);
            printf("\n");
            return iconv_close(cd);
        }
        "#,
    )
    .unwrap();
    let out = keel_run(&["-liconv", "iconv.c"], work.path());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "006800e9\n");
    assert_eq!(out.status.code(), Some(0));

    // keel itself links libiconv, so zlib and CoreFoundation show that the
    // libraries are opened rather than already present.
    std::fs::write(
        work.join("zcf.c"),
        r#"
        #include <CoreFoundation/CoreFoundation.h>
        #include <stdio.h>
        #include <zlib.h>
        int main(void) {
            CFStringRef s = CFStringCreateWithCString(NULL, "keel", kCFStringEncodingUTF8);
            printf("%lu %ld\n", crc32(0, (const Bytef *)"keel", 4), (long)CFStringGetLength(s));
            CFRelease(s);
            return 0;
        }
        "#,
    )
    .unwrap();
    let out = keel_run(&["zcf.c"], work.path());
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("undefined symbol"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = keel_run(
        &["-lz", "-framework", "CoreFoundation", "zcf.c"],
        work.path(),
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "3757118532 4\n");
    assert_eq!(out.status.code(), Some(0));

    let out = keel_run(&["-lkeel_no_such_library", "iconv.c"], work.path());
    assert!(!out.status.success());

    let Some(clang) = clang() else {
        skip!("clang is required to build the dylib");
    };
    std::fs::create_dir(work.join("lib")).unwrap();
    std::fs::write(work.join("greet.c"), "int greet(void) { return 42; }").unwrap();
    let out = clang
        .command()
        .args(["-dynamiclib", "-o", "lib/libgreet.dylib", "greet.c"])
        .current_dir(work.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::write(
        work.join("main.c"),
        "int greet(void);\nint main(void) { return greet(); }",
    )
    .unwrap();
    let out = keel_run(&["-L", "lib", "-lgreet", "main.c"], work.path());
    assert_eq!(
        out.status.code(),
        Some(42),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `dladdr` in JIT code names the JIT image and the symbol at or before an
/// address in it, and still describes addresses in system libraries.
#[test]
fn dladdr_describes_jit_code() {
    let work = TempDir::new("jit-run-dladdr");
    std::fs::write(
        work.join("main.c"),
        r#"
        #include <dlfcn.h>
        #include <stdio.h>
        #include <string.h>
        int visible(int x) { return x * 3 + 1; }
        int main(void) {
            Dl_info info;
            int (*volatile f)(int) = visible;
            if (!dladdr((const char *)f + 4, &info)) return 1;
            printf("%s %d %d\n", info.dli_sname, info.dli_saddr == (void *)f,
                   info.dli_fbase != 0 && (char *)info.dli_fbase < (char *)f);
            printf("%s\n", strrchr(info.dli_fname, '/') ? strrchr(info.dli_fname, '/') + 1 : info.dli_fname);
            if (!dladdr((void *)printf, &info)) return 2;
            printf("%s\n", info.dli_sname);
            return 0;
        }
        "#,
    )
    .unwrap();
    for level in ["-O0", "-O"] {
        let out = keel_run(&[level, "main.c"], work.path());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "visible 1 1\nmain.c\nprintf\n",
            "{level}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.code(), Some(0));
    }
}

#[test]
fn cxx_exceptions_unwind_through_jit_frames() {
    let Some(clang) = clang() else {
        skip!("clang is required to build the C++ member");
    };
    let work = TempDir::new("jit-run-cxx");
    std::fs::write(
        work.join("throw.cpp"),
        r#"
        #include <string>
        extern "C" int cxx_throw(int x) { if (x > 2) throw std::string(x, '!'); return x; }
        extern "C" int cxx_catch(int (*f)(int), int x) {
            try { return f(x); } catch (const std::string &s) { return -(int)s.size(); }
        }
        "#,
    )
    .unwrap();
    std::fs::write(
        work.join("main.c"),
        r#"
        #include <stdio.h>
        int cxx_throw(int);
        int cxx_catch(int (*)(int), int);
        static int finished;
        int through(int x) { int r = cxx_throw(x) * 10; finished++; return r; }
        int main(void) {
            int returned = cxx_catch(through, 2);
            int thrown = cxx_catch(through, 5);
            printf("%d %d %d\n", returned, thrown, finished);
            return 0;
        }
        "#,
    )
    .unwrap();
    let out = clang
        .command()
        .args([
            "-x",
            "c++",
            "-std=c++17",
            "-c",
            "-o",
            "throw.o",
            "throw.cpp",
        ])
        .current_dir(work.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let member = std::fs::read(work.join("throw.o")).unwrap();
    let archive = keel_link::archive::build(
        &[keel_link::Input {
            name: "throw.o",
            bytes: &member,
        }],
        keel_codegen::Target::Aarch64AppleDarwin,
    )
    .unwrap();
    std::fs::write(work.join("libthrow.a"), archive).unwrap();
    let out = keel_run(&["main.c", "libthrow.a", "--"], work.path());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "20 -5 1\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0));
}

/// lldb finds JIT code through the GDB JIT interface: it names the JIT
/// functions and backtraces through them into keel.
#[test]
fn lldb_symbolizes_jit_frames() {
    if Command::new("lldb").arg("--version").output().is_err() {
        skip!("lldb is required");
    }
    let work = TempDir::new("jit-run-lldb");
    std::fs::write(
        work.join("trap.c"),
        "int inner(int x) { __builtin_debugtrap(); return x + 1; }\n\
         int outer(int x) { return inner(x * 2) + 1; }\n\
         int main(void) { return outer(20); }\n",
    )
    .unwrap();
    let out = Command::new("lldb")
        .args(["--batch", "--no-lldbinit"])
        .args(["-o", "settings set plugin.jit-loader.gdb.enable on"])
        .args(["-o", "run", "-k", "bt 4", "-k", "process kill"])
        .arg(env!("CARGO_BIN_EXE_keel"))
        .args(["--", "run", "trap.c"])
        .current_dir(work.path())
        // After a stop, lldb reads further commands from its input.
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let backtrace = text.split("(lldb) bt 4").nth(1).unwrap_or("");
    let frames: Vec<_> = backtrace
        .lines()
        .filter(|l| l.contains("frame #"))
        .map(|l| l.split('`').nth(1).unwrap_or(""))
        .collect();
    assert!(
        frames.len() >= 4
            && frames[0].starts_with("inner + ")
            && frames[1].starts_with("outer + ")
            && frames[2].starts_with("main + ")
            && frames[3].contains("run_main"),
        "{text}"
    );
}
