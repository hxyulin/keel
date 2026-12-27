//! End-to-end tests: every `tests/programs/*.c` is preprocessed with
//! both Clang and Keel, compiled by keel (as is and with the default optimization
//! pipeline), linked with clang and run. Its output and exit status must be
//! the same as the program built by clang alone, so the programs print
//! what they compute rather than spelling out expected values. When both
//! preprocessors give byte-identical assembly, one image is linked and run.
#[path = "run/computed_goto.rs"]
mod computed_goto;
#[path = "run/generic_overflow.rs"]
mod generic_overflow;

use std::path::Path;
use std::process::{Command, Output};
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};

fn run(cmd: &mut Command) -> Output {
    let out = cmd.output().expect("running a command");
    assert!(
        out.status.success(),
        "{cmd:?} failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn build(i_path: &Path, exe: &Path, optimize: bool, opts: keel_c::Options) -> Result<(), String> {
    build_with_allocator(
        i_path,
        exe,
        optimize,
        opts,
        keel_codegen::regalloc::AllocationTier::Full,
    )
}

fn build_with_allocator(
    i_path: &Path,
    exe: &Path,
    optimize: bool,
    opts: keel_c::Options,
    allocation: keel_codegen::regalloc::AllocationTier,
) -> Result<(), String> {
    let asm = compile_to_asm(i_path, optimize, opts, allocation)?;
    link(&asm, exe, opts)
}

/// Compiles preprocessed C at `i_path` to assembly text.
fn compile_to_asm(
    i_path: &Path,
    optimize: bool,
    opts: keel_c::Options,
    allocation: keel_codegen::regalloc::AllocationTier,
) -> Result<String, String> {
    let src = std::fs::read_to_string(i_path).unwrap();
    let mut module =
        keel_c::compile(&src, i_path.to_str().unwrap(), opts).map_err(|e| e.to_string())?;
    keel_ir::verify_module(&module).map_err(|e| format!("invalid IR: {e:?}"))?;
    if optimize {
        keel_opt::optimize(&mut module).map_err(|e| e.to_string())?;
    }
    keel_codegen::compile_with_pipeline(
        &module,
        opts.target,
        &keel_codegen::CodegenPipeline {
            selector: &keel_codegen::SelectionTier::Baseline,
            allocator: &allocation,
        },
    )
    .map_err(|e| e.to_string())
}

/// Assembles and links `asm` with clang into an executable at `exe`.
fn link(asm: &str, exe: &Path, opts: keel_c::Options) -> Result<(), String> {
    let asm_path = exe.with_extension("s");
    std::fs::write(&asm_path, asm).unwrap();
    let out = Command::new("clang")
        .args(opts.debug_info.then_some("-g"))
        .arg("-o")
        .arg(exe)
        .arg(&asm_path)
        .arg("-lm")
        .output()
        .unwrap();
    // dsymutil warns, rather than fails, on debug info it cannot read.
    if !out.status.success() || String::from_utf8_lossy(&out.stderr).contains("warning") {
        return Err(format!("clang: {}", String::from_utf8_lossy(&out.stderr)));
    }
    Ok(())
}

#[test]
fn programs() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/programs");
    let out_dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("c-programs");
    std::fs::create_dir_all(&out_dir).unwrap();
    let mut paths: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "c"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty());
    let mut failures = Vec::new();
    let sysroot = if cfg!(target_os = "macos") {
        let out = run(Command::new("xcrun").args(["--sdk", "macosx", "--show-sdk-path"]));
        Some(std::path::PathBuf::from(
            String::from_utf8(out.stdout).unwrap().trim(),
        ))
    } else {
        None
    };
    for path in &paths {
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        let reference = out_dir.join(format!("{stem}-clang"));
        run(Command::new("clang")
            .args(
                cfg!(all(target_arch = "aarch64", target_os = "linux"))
                    .then_some("--rtlib=compiler-rt"),
            )
            .args(["-std=c11", "-w", "-o"])
            .arg(&reference)
            .arg(path)
            .arg("-lm"));
        let want = Command::new(&reference).output().unwrap();
        let i_path = out_dir.join(format!("{stem}.i"));
        run(Command::new("clang")
            .args(["-E", "-std=c11", "-o"])
            .arg(&i_path)
            .arg(path));
        let raw = std::fs::read_to_string(path).unwrap();
        let standalone_path = out_dir.join(format!("{stem}-standalone.i"));
        let standalone = keel_c::preprocess(
            &raw,
            path.to_str().unwrap(),
            &keel_c::PreprocessOptions {
                sysroot: sysroot.clone(),
                ..Default::default()
            },
        )
        .unwrap();
        std::fs::write(&standalone_path, standalone).unwrap();
        for optimize in [false, true] {
            let suffix = if optimize { " (-O)" } else { "" };
            let mut images = Vec::new();
            for (preprocessor, preprocessed) in [("clang", &i_path), ("native", &standalone_path)] {
                match compile_to_asm(
                    preprocessed,
                    optimize,
                    keel_c::Options::default(),
                    keel_codegen::regalloc::AllocationTier::Full,
                ) {
                    Ok(asm) => images.push((preprocessor, asm)),
                    Err(e) => failures.push(format!("{stem} ({preprocessor} pp){suffix}: {e}")),
                }
            }
            // Byte-identical assembly from both preprocessors links one image.
            let shared = matches!(images.as_slice(), [(_, a), (_, b)] if a == b);
            if shared {
                images.pop();
            }
            for (preprocessor, asm) in images {
                let name = format!(
                    "{stem} ({} pp){suffix}",
                    if shared {
                        "clang and native"
                    } else {
                        preprocessor
                    }
                );
                let exe = out_dir.join(format!(
                    "{stem}-{preprocessor}{}",
                    if optimize { "-opt" } else { "" }
                ));
                if let Err(e) = link(&asm, &exe, keel_c::Options::default()) {
                    failures.push(format!("{name}: {e}"));
                    continue;
                }
                let got = Command::new(&exe).output().unwrap();
                if got.status.code() != want.status.code() || got.stdout != want.stdout {
                    failures.push(format!(
                        "{name}: exit {:?}, expected {:?}\n--- keel:\n{}--- clang:\n{}",
                        got.status.code(),
                        want.status.code(),
                        String::from_utf8_lossy(&got.stdout),
                        String::from_utf8_lossy(&want.stdout),
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// With `-g`, lldb shows `tests/debug/vars.c` as it does when clang -O0
/// builds it: the same variables in each scope, with the same types and
/// values; changes to them take effect; functions can be called. The
/// same session runs on both builds and its output is compared, less what
/// differs between any two builds (addresses, columns). Also with -O,
/// which leaves stack slots alone.
#[test]
#[cfg(target_os = "macos")]
fn debugger() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/debug/vars.c");
    let out_dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("c-debug");
    let i_path = out_dir.join("vars.i");
    let commands = [
        "b stop",
        "b area",
        "b sum",
        "run",
        "up",
        "frame variable",
        "p *a.next",
        "p arr[1] + *ptr",
        "p counter + scale",
        "p per_thread",
        "expr d = 10.5",
        "continue",
        "frame variable n",
        "expr total = 100",
        "continue",
        "up",
        // In the loop: `i` and `sq` are in scope.
        "frame variable",
        "continue",
        "up",
        // In the block after it: the inner `total`, not `i`.
        "frame variable",
        "p total",
        "finish",
        "continue",
        "frame variable p k",
        "p sum(4)",
        "continue",
    ];
    let mut sessions = Vec::new();
    use keel_codegen::regalloc::AllocationTier::{Fast, Full};
    for (build_, allocation, optimize) in [
        ("clang", Full, false),
        ("keel", Full, false),
        ("keel-opt", Full, true),
        ("keel-fast", Fast, false),
        ("keel-fast-opt", Fast, true),
    ] {
        let dir = out_dir.join(build_);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("vars");
        if build_ == "clang" {
            run(Command::new("clang")
                .args(["-g", "-O0", "-w", "-std=c11", "-o"])
                .arg(&exe)
                .arg(&path));
            run(Command::new("clang")
                .args(["-E", "-std=c11", "-o"])
                .arg(&i_path)
                .arg(&path));
        } else {
            let opts = keel_c::Options {
                debug_info: true,
                target: Default::default(),
                ..Default::default()
            };
            if let Err(e) = build_with_allocator(&i_path, &exe, optimize, opts, allocation) {
                panic!("building vars.c: {e}");
            }
        }
        let mut lldb = Command::new("lldb");
        lldb.arg("--batch").current_dir(&dir);
        for command in commands {
            lldb.arg("-o").arg(command);
        }
        // LLDB reports physical executable paths. The target directory may be a
        // symlink, so normalize the resolved per-build directory as well.
        let physical_dir = dir.canonicalize().unwrap();
        let out = run_with_timeout(lldb.arg("vars"))
            .replace(physical_dir.to_str().unwrap(), "DIR")
            .replace(dir.to_str().unwrap(), "DIR");
        sessions.push((build_, normalize(&out)));
    }
    let (_, clang) = &sessions[0];
    // So that the comparison is not between two sessions that both fail.
    for want in [
        "(point_t) p = (x = 3, y = 4)",
        "(color) c = GREEN",
        "(size_t) len = 16",
        "(const char *) greeting = 0x",
        "next = NULL",
        "(int) 8\n",
        "(int) sq = 4",
        "(int) total = 99",
        "Return value: (int) $",
        "(int) 6\n",
        // 21 + 24 + 10 + 5 + 1 + 16 + 1 + 8, with `d` changed.
        "exited with status = 86",
    ] {
        assert!(
            clang.contains(want),
            "clang's session lacks `{want}`:\n{clang}"
        );
    }
    for (build_, session) in &sessions[1..] {
        if session != clang {
            let diff: Vec<String> = clang
                .lines()
                .zip(session.lines())
                .filter(|(a, b)| a != b)
                .map(|(a, b)| format!("clang: {a}\n{build_}: {b}"))
                .collect();
            panic!(
                "lldb on the {build_} build differs from clang's:\n{}\n\n{session}",
                diff.join("\n")
            );
        }
    }
}

/// lldb output without what differs between two correct builds:
/// addresses, process ids, offsets into functions (where a breakpoint
/// goes after the prologue), columns and the column markers (`^`) under
/// source lines.
#[cfg(target_os = "macos")]
fn normalize(out: &str) -> String {
    let mut lines = Vec::new();
    for line in out.lines() {
        if line.trim() == "^" {
            continue;
        }
        let mut s = String::new();
        let mut rest = line;
        while let Some(c) = rest.chars().next() {
            if let Some(after) = rest.strip_prefix("0x") {
                s.push_str("0x");
                rest = after.trim_start_matches(|c: char| c.is_ascii_hexdigit());
            } else if let Some(after) = rest.strip_prefix("Process ") {
                s.push_str("Process N");
                rest = after.trim_start_matches(|c: char| c.is_ascii_digit());
            } else if let Some(after) = rest.strip_prefix(" + ")
                && after.starts_with(|c: char| c.is_ascii_digit())
            {
                rest = after.trim_start_matches(|c: char| c.is_ascii_digit());
            } else if let Some(after) = rest.strip_prefix(".c:") {
                // `vars.c:12:5`: keep the line.
                let line_end = after
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(after.len());
                s.push_str(".c:");
                s.push_str(&after[..line_end]);
                rest = &after[line_end..];
                if let Some(col) = rest.strip_prefix(':') {
                    rest = col.trim_start_matches(|c: char| c.is_ascii_digit());
                }
            } else {
                s.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
        lines.push(s);
    }
    lines.join("\n")
}

/// Runs `cmd` for at most a minute, giving its stdout and stderr.
#[cfg(target_os = "macos")]
fn run_with_timeout(cmd: &mut Command) -> String {
    use std::process::Stdio;
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("running lldb");
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(60) {
            child.kill().unwrap();
            panic!("{cmd:?} still running after a minute");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}

fn compile(src: &str) -> Result<keel_ir::Module, String> {
    keel_c::compile(src, "test.c", keel_c::Options::default()).map_err(|e| e.to_string())
}

/// Pointer updates remain one seq_cst RMW on both targets, with and
/// without optimization, rather than a separate load and store.
#[test]
fn atomic_pointer_updates_are_seq_cst_rmw() {
    let src = "int *post_inc(_Atomic(int *) *p) { return (*p)++; }\n\
               int *pre_inc(_Atomic(int *) *p) { return ++*p; }\n\
               int *post_dec(_Atomic(int *) *p) { return (*p)--; }\n\
               int *pre_dec(_Atomic(int *) *p) { return --*p; }\n";
    for target in keel_ir::Target::NATIVE {
        let mut module = keel_c::compile(
            src,
            "test.c",
            keel_c::Options {
                target,
                ..Default::default()
            },
        )
        .unwrap();
        for optimize in [false, true] {
            if optimize {
                keel_opt::optimize(&mut module).unwrap();
            }
            keel_ir::verify_module(&module).unwrap();
            let text = module.to_string();
            assert_eq!(text.matches("atomic_rmw.add seq_cst").count(), 2, "{text}");
            assert_eq!(text.matches("atomic_rmw.sub seq_cst").count(), 2, "{text}");
            assert!(!text.contains("atomic_load"), "{text}");
            assert!(!text.contains("atomic_store"), "{text}");
            keel_codegen::compile(&module, target).unwrap();
        }
    }
}

/// Dispatch sites must share both the jump table and the SSA merge for
/// locals changed by different handlers, including backward jumps.
#[test]
fn computed_gotos_share_dispatch() {
    let src = "int run(int n) {\n\
        static void *table[] = { &&add, &&sub, &&done };\n\
        int value = 0;\n\
        goto *table[n % 3];\n\
        add: value += n; n--; goto *table[n % 3];\n\
        sub: value -= n; n--; goto *table[n % 3];\n\
        done: return value; }";
    for debug_info in [false, true] {
        for target in [
            keel_ir::Target::Aarch64AppleDarwin,
            keel_ir::Target::X86_64LinuxGnu,
        ] {
            let module = keel_c::compile(
                src,
                "dispatch.c",
                keel_c::Options {
                    debug_info,
                    target,
                    ..Default::default()
                },
            )
            .unwrap();
            keel_ir::verify_module(&module).unwrap();
            for optimize in [false, true] {
                let mut module = module.clone();
                if optimize {
                    keel_opt::optimize(&mut module).unwrap();
                }
                let text = module.to_string();
                assert_eq!(text.matches("switch ").count(), 1, "{text}");
                keel_codegen::compile(&module, target).unwrap();
            }
        }
    }
}

/// Locals live in SSA values unless their address is taken; arrays and
/// address-taken scalars get stack slots.
#[test]
fn locals_become_ssa_values() {
    let module = compile(
        "int sum(int n) { int s = 0; for (int i = 0; i < n; i++) s += i; return s; }\n\
         void g(int *);\n\
         int f(void) { int x = 1; int a[2] = { 0 }; g(&x); g(a); return x; }\n",
    )
    .unwrap();
    let text = module.to_string();
    let sum = text.split("func @f").next().unwrap();
    assert!(!sum.contains("stack_slot"), "{sum}");
    // The loop header takes `i` and `s` as block parameters.
    let header = sum.lines().find(|l| l.starts_with("block1(")).unwrap();
    assert_eq!(header.matches(": i32").count(), 2, "{sum}");
    let f = text.split("func @f").nth(1).unwrap();
    assert_eq!(f.matches("stack_slot").count(), 2, "{f}");
}

/// An argument snapshot lives from its copy to the end of its call, so two
/// calls' snapshots can share frame bytes. With debug information every
/// slot keeps its own home and gets no markers.
#[test]
fn argument_snapshots_live_for_their_call() {
    let src = "struct S { long a[4]; };\n\
               int use(struct S, int);\n\
               int bump(struct S *p) { return ++p->a[0]; }\n\
               int f(struct S *p) { return use(*p, bump(p)) + use(*p, bump(p)); }\n";
    for debug_info in [false, true] {
        let module = keel_c::compile(
            src,
            "snapshot.c",
            keel_c::Options {
                debug_info,
                ..Default::default()
            },
        )
        .unwrap();
        keel_ir::verify_module(&module).unwrap();
        let text = module.to_string();
        let f = text.split("func @f").nth(1).unwrap();
        let markers = if debug_info { 0 } else { 2 };
        assert_eq!(
            f.matches("intrinsic lifetime_start").count(),
            markers,
            "{f}"
        );
        assert_eq!(f.matches("intrinsic lifetime_end").count(), markers, "{f}");
        if !debug_info {
            // Each end follows its call.
            let lines: Vec<_> = f.lines().map(str::trim).collect();
            for (i, line) in lines.iter().enumerate() {
                if line.contains("lifetime_end") {
                    assert!(lines[i - 1].contains("call "), "{f}");
                }
            }
        }
    }
}

/// A call result lives to the end of its full expression: an expression
/// statement, an initializer, a condition or a return. A single test ends
/// its temporaries just before its branch; with `&&` they end at the head
/// of each target. A return needs no end. A statement expression's value
/// belongs to the enclosing full expression.
#[test]
fn call_results_live_to_the_end_of_their_full_expression() {
    let src = "struct S { long a[4]; };\n\
               struct S make(long);\n\
               long f(long n) {\n\
                 long s = make(n).a[0];\n\
                 s += make(s).a[1];\n\
                 if (make(s).a[2]) s++;\n\
                 while (make(s).a[0] && s < 9) s++;\n\
                 return s + make(s).a[3]; }\n\
               long g(long n) { long s = ({ make(n); }).a[0]; return s; }\n";
    let module = compile(src).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let text = module.to_string();
    let starts = |f: &str| f.matches("intrinsic lifetime_start").count();
    let ends = |f: &str| f.matches("intrinsic lifetime_end").count();
    let f = text
        .split("func @f")
        .nth(1)
        .unwrap()
        .split("func @g")
        .next()
        .unwrap();
    assert_eq!((starts(f), ends(f)), (5, 5), "{f}");
    let lines: Vec<_> = f.lines().map(str::trim).collect();
    let before_branch = lines
        .windows(2)
        .filter(|w| w[0].contains("lifetime_end") && w[1].starts_with("brif"))
        .count();
    assert_eq!(before_branch, 1, "{f}");
    let g = text.split("func @g").nth(1).unwrap();
    assert_eq!((starts(g), ends(g)), (1, 1), "{g}");
    // The end follows the load from the statement expression's value.
    let load = g.find(" = load").unwrap();
    assert!(g.find("lifetime_end").unwrap() > load, "{g}");
}

/// A local declared in a loop without an initializer is a new object each
/// iteration: what it held last time round is not carried over, so it is
/// not a parameter of the loop header (it was, live through the whole
/// loop, before declarations started a new value).
#[test]
fn uninitialized_locals_do_not_live_across_iterations() {
    let module = compile(
        "double f(int n, double *a) {\n\
         double s = 0;\n\
         for (int i = 0; i < n; i++) { double x; if (a[i] > 0) x = a[i]; s += x; }\n\
         return s; }\n",
    )
    .unwrap();
    let text = module.to_string();
    let header = text.lines().find(|l| l.starts_with("block1(")).unwrap();
    assert_eq!(header.matches(": f64").count(), 1, "only `s`:\n{text}");
}

/// GNU inference keeps an outer name visible until the initializer ends.
/// Clang rejects this shadowing case, so check the folded result directly.
#[test]
fn auto_type_initializer_uses_outer_scope() {
    let mut module =
        compile("int f(void) { int x = 40; { __auto_type x = x + 2; return x; } }").unwrap();
    keel_opt::optimize(&mut module).unwrap();
    let text = module.to_string();
    assert!(text.contains("iconst.i32 42"), "{text}");
}

/// An explicit atomic qualifier applies to the inferred type, including
/// pointers, while an atomic initializer is read as its underlying type.
#[test]
fn auto_type_atomic_qualifier_applies_to_inferred_type() {
    let src = "int *f(int *a) { _Atomic __auto_type p = a; return p++; }\n\
               int g(_Atomic(int) *a) { __auto_type x = *a; return x + 1; }";
    for target in keel_ir::Target::NATIVE {
        let mut module = keel_c::compile(
            src,
            "test.c",
            keel_c::Options {
                target,
                ..Default::default()
            },
        )
        .unwrap();
        keel_ir::verify_module(&module).unwrap();
        keel_opt::optimize(&mut module).unwrap();
        keel_codegen::compile(&module, target).unwrap();
        let text = module.to_string();
        assert_eq!(text.matches("atomic_rmw.add seq_cst").count(), 1, "{text}");
        assert_eq!(text.matches("atomic_load.i32 seq_cst").count(), 1, "{text}");
    }
}

/// Only what is used is emitted: unused `static` and `inline` functions
/// and unused declarations leave nothing behind.
#[test]
fn unused_internal_definitions_are_dropped() {
    let module = compile(
        "int puts(const char *);\nint unused_decl(void);\n\
         static int helper(void) { return 1; }\n\
         inline int inl(void) { return 2; }\n\
         static int used(void) { return puts(\"x\"); }\n\
         int main(void) { return used(); }\n",
    )
    .unwrap();
    let names: Vec<&str> = module.functions.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["main", "used"]);
    let decls: Vec<&str> = module.decls.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(decls, ["puts"]);
}

/// With the option, functions keep the order of their definitions, whatever
/// calls or declares them first.
#[test]
fn definition_order_does_not_depend_on_calls() {
    let names = |body: &str, definition_order| {
        let module = keel_c::compile_with_language(
            &format!(
                "static int c(void);\nint main(void);\n\
                 static int a(void) {{ return 1; }}\n\
                 static int b(void) {{ return c(); }}\n\
                 int main(void) {{ {body} }}\n\
                 static int c(void) {{ return 3; }}\n"
            ),
            "order.c",
            keel_c::Options::default(),
            keel_c::FunctionBinding::default(),
            keel_c::LibraryBuiltins::hosted(),
            keel_c::LanguageOptions {
                definition_order,
                ..Default::default()
            },
        )
        .unwrap();
        let names = module.functions.into_iter().map(|f| f.name);
        names.collect::<Vec<_>>()
    };
    for body in ["return a() + b() + c();", "return c() + b() + a();"] {
        assert_eq!(names(body, true), ["a", "b", "main", "c"], "{body}");
        assert_eq!(names(body, false)[0], "main", "{body}");
    }
}

/// All fixed-type overflow families preserve the result store on both
/// backends, even when optimization runs.
#[test]
fn overflow_builtins_compile_on_both_targets() {
    let mut src = String::new();
    for (prefix, signed) in [("s", true), ("u", false)] {
        for (suffix, width) in [("", "int"), ("l", "long"), ("ll", "long long")] {
            let ty = if signed {
                width.to_string()
            } else {
                format!("unsigned {width}")
            };
            for operation in ["add", "sub", "mul"] {
                src.push_str(&format!(
                    "_Bool {prefix}{operation}{suffix}({ty} a, {ty} b, {ty} *r) {{ \
                     return __builtin_{prefix}{operation}{suffix}_overflow(a, b, r); }}\n"
                ));
            }
        }
    }
    for target in keel_ir::Target::NATIVE {
        let mut module = keel_c::compile(
            &src,
            "test.c",
            keel_c::Options {
                target,
                ..Default::default()
            },
        )
        .unwrap();
        for optimize in [false, true] {
            if optimize {
                keel_opt::optimize(&mut module).unwrap();
            }
            keel_ir::verify_module(&module).unwrap();
            keel_codegen::compile(&module, target).unwrap();
            let text = module.to_string();
            for operation in ["sadd", "uadd", "ssub", "usub", "smul", "umul"] {
                assert_eq!(
                    text.matches(&format!("{operation}_overflow")).count(),
                    3,
                    "{text}"
                );
            }
            assert_eq!(text.matches("store ").count(), 18, "{text}");
        }
    }
}

/// Erasing hint metadata must preserve calls in every runtime argument.
#[test]
fn hint_argument_calls_survive_optimization() {
    let src = "long value(void); long expected(void); void *pointer(void); unsigned long offset(void);\n\
               long plain(void) { return __builtin_expect(value(), expected()); }\n\
               long probability(void) { return __builtin_expect_with_probability(value(), expected(), 0.75); }\n\
               void *aligned(void) { return __builtin_assume_aligned(pointer(), 8, offset()); }";
    for target in keel_ir::Target::NATIVE {
        let mut module = keel_c::compile(
            src,
            "test.c",
            keel_c::Options {
                target,
                ..Default::default()
            },
        )
        .unwrap();
        for optimize in [false, true] {
            if optimize {
                keel_opt::optimize(&mut module).unwrap();
            }
            keel_ir::verify_module(&module).unwrap();
            keel_codegen::compile(&module, target).unwrap();
            let text = module.to_string();
            for (name, count) in [("value", 2), ("expected", 2), ("pointer", 1), ("offset", 1)] {
                assert_eq!(
                    text.matches(&format!("call @{name}(")).count(),
                    count,
                    "{text}"
                );
            }
        }
    }
}

/// A debugger trap is pinned but permits later instructions and return.
#[test]
fn debugtrap_preserves_continuation_on_both_targets() {
    let src = "int f(void) { __builtin_debugtrap(); return 42; }";
    for target in keel_ir::Target::NATIVE {
        let mut module = keel_c::compile(
            src,
            "test.c",
            keel_c::Options {
                target,
                ..Default::default()
            },
        )
        .unwrap();
        for optimize in [false, true] {
            if optimize {
                keel_opt::optimize(&mut module).unwrap();
            }
            keel_ir::verify_module(&module).unwrap();
            let text = module.to_string();
            assert_eq!(text.matches("intrinsic debugtrap()").count(), 1, "{text}");
            assert!(text.contains("return "), "{text}");
            let asm = keel_codegen::compile(&module, target).unwrap();
            let breakpoint = match target {
                keel_ir::Target::Thumbv7emNoneEabi | keel_ir::Target::Wasm32UnknownUnknown => {
                    panic!("native-only test target")
                }
                keel_ir::Target::Aarch64AppleDarwin | keel_ir::Target::Aarch64LinuxGnu => {
                    "brk\t#61440"
                }
                keel_ir::Target::X86_64LinuxGnu => "int3",
            };
            assert!(asm.contains(breakpoint), "{asm}");
        }
    }
}

/// `break`, `continue` and `goto` have an instruction to stop at, even where
/// their target comes next.
#[test]
fn jumps_have_their_own_line() {
    let src = "int g(int);
int f(void) {
    int s = 0;
    for (int i = 0; i < 5; i++) {
        if (g(i) == 3)
            continue;
        if (g(i) == 4) {
            s++;
            break;
        }
        s += i;
    }
    if (s)
        goto out;
    s = 1;
out:
    return s;
}
";
    for target in keel_ir::Target::NATIVE {
        let options = keel_c::Options {
            target,
            debug_info: true,
            ..Default::default()
        };
        let module = keel_c::compile(src, "jumps.c", options).unwrap();
        let asm = keel_codegen::compile(&module, target).unwrap();
        let branch = if target == keel_ir::Target::X86_64LinuxGnu {
            "jmp"
        } else {
            "b\t"
        };
        for line in [6, 9, 14] {
            let row = format!("\t.loc\t1 {line} ");
            let (_, code) = asm
                .split_once(&row)
                .unwrap_or_else(|| panic!("{row}: {asm}"));
            let first = code
                .lines()
                .skip(1)
                .find(|l| !l.ends_with(':') && !l.trim_start().starts_with([';', '/', '#']));
            assert!(
                first.is_some_and(|l| l.trim_start().starts_with(branch)),
                "line {line}: {first:?}\n{asm}"
            );
        }
    }
}

#[test]
fn debug_info_describes_static_locals_and_function_types() {
    let src = "int n = 100;
        struct Ops { int (*add)(int, int); double (*half)(const char *, ...); void (*old)(); } ops;
        int f(void) { static int n = 1; { static int n = 2; n++; } return n; }";
    let options = keel_c::Options {
        debug_info: true,
        ..Default::default()
    };
    let module = keel_c::compile(src, "statics.c", options).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let mut places: Vec<_> = module
        .debug_globals
        .iter()
        .filter(|g| g.name == "n")
        .map(|g| (g.function.as_deref(), g.scope.map(|s| s.to_string())))
        .collect();
    places.sort();
    let inner = Some("ds0".to_string());
    assert_eq!(
        places,
        [(None, None), (Some("f"), None), (Some("f"), inner)]
    );
    let text = module.to_string();
    for ty in [
        "= function dt0 (dt0, dt0)",
        "base \"double\"",
        ", ...)",
        "= function void (...)",
    ] {
        assert!(text.contains(ty), "{ty}: {text}");
    }
}

/// Aligned debug locations survive optimization and textual IR round trips.
#[test]
fn alignment_and_indirect_debug_locations_round_trip() {
    let src = "_Alignas(64) long global;\n\
               struct S { char c; int x __attribute__((aligned(16))); };\n\
               int f(int value) { _Alignas(32) int x = value; struct S s = { 0 };\n\
               s.x = x; return ((unsigned long)&x & 31) + __alignof__(x) + s.x; }";
    for target in keel_ir::Target::NATIVE {
        let mut module = keel_c::compile(
            src,
            "alignment.c",
            keel_c::Options {
                target,
                debug_info: true,
                ..Default::default()
            },
        )
        .unwrap();
        for optimize in [false, true] {
            if optimize {
                keel_opt::optimize(&mut module).unwrap();
            }
            keel_ir::verify_module(&module).unwrap();
            assert!(
                module.functions[0]
                    .debug_vars
                    .iter()
                    .any(|v| v.name == "x" && v.indirect)
            );
            let text = module.to_string();
            assert!(text.contains("align 64"), "{text}");
            let reparsed = keel_ir::parse(&text).unwrap();
            keel_ir::verify_module(&reparsed).unwrap();
            let canonical = reparsed.to_string();
            assert_eq!(keel_ir::parse(&canonical).unwrap().to_string(), canonical);
            keel_codegen::compile(&reparsed, target).unwrap();
        }
        // A location that dereferences a partial pointer must be rejected.
        let func = &mut module.functions[0];
        let too_small = func.create_stack_slot(4, 4);
        func.debug_vars
            .iter_mut()
            .find(|v| v.indirect)
            .unwrap()
            .slot = too_small;
        let errors = keel_ir::verify_module(&module).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.message.contains("pointer-sized stack slot")),
            "{errors:?}"
        );
    }
}

/// Debug metadata must not change the actual addresses or values of
/// over-aligned objects. Linking also checks that dsymutil accepts it.
#[test]
fn aligned_objects_with_debug_info() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/programs/alignment.c");
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("alignment-debug");
    std::fs::create_dir_all(&dir).unwrap();
    let reference = dir.join("clang");
    run(Command::new("clang")
        .args(["-std=c11", "-w", "-o"])
        .arg(&reference)
        .arg(&source));
    let expected = Command::new(reference).output().unwrap();
    let input = dir.join("alignment.i");
    run(Command::new("clang")
        .args(["-E", "-std=c11", "-o"])
        .arg(&input)
        .arg(&source));
    for optimize in [false, true] {
        let exe = dir.join(if optimize { "keel-opt-g" } else { "keel-g" });
        build(
            &input,
            &exe,
            optimize,
            keel_c::Options {
                debug_info: true,
                ..Default::default()
            },
        )
        .unwrap();
        let actual = Command::new(exe).output().unwrap();
        assert_eq!(actual.status.code(), expected.status.code());
        assert_eq!(actual.stdout, expected.stdout);
    }
}

/// Unsupported by-value layouts must fail rather than lose their size or
/// SysV MEMORY classification when translated into the IR layout.
#[test]
fn alignment_abi_limits_are_diagnosed() {
    for target in keel_ir::Target::NATIVE {
        for src in [
            "struct __attribute__((aligned(32))) S { int x; }; int f(struct S s) { return s.x; }",
            "struct __attribute__((aligned(32))) S { int x; }; struct S f(void) { return (struct S){ 1 }; }",
        ] {
            let error = keel_c::compile(
                src,
                "test.c",
                keel_c::Options {
                    target,
                    ..Default::default()
                },
            )
            .unwrap_err();
            assert!(
                error
                    .message
                    .contains("aligned above 16 bytes passed by value"),
                "{error}"
            );
        }
    }
}

/// Programs keel-c does not compile get an error at the right place.
#[test]
fn rejected() {
    let cases = [
        (
            "int f(x) { return x; }",
            "1:7: error: old-style parameter needs an explicit type declaration",
        ),
        (
            "_Complex long double z;",
            "1:22: error: `z`: objects of type `_Complex long double` are not supported",
        ),
        (
            "int f(void) { return g(); }",
            "1:22: error: `g` is not declared",
        ),
        (
            "struct s; int f(struct s *p) { return p->x; }",
            "error: member of an incomplete struct",
        ),
        (
            "int a[1]; int a[2];",
            "1:15: error: incompatible types in redeclaration",
        ),
        (
            "extern struct A *p; extern struct B *p;",
            "error: incompatible types in redeclaration",
        ),
        (
            "extern int *p; extern int p[2];",
            "error: incompatible types in redeclaration",
        ),
        (
            "typedef int T[2]; typedef int T[3];",
            "error: incompatible types in typedef redeclaration",
        ),
        (
            "int x; static int x;",
            "1:19: error: static and non-static declarations conflict",
        ),
        (
            "static int x; int x;",
            "error: static and non-static declarations conflict",
        ),
        (
            "int f(void); static int f(void) { return 1; }",
            "error: static and non-static declarations conflict",
        ),
        (
            "extern int x = 1; int x = 2;",
            "error: `x` is already initialized",
        ),
        (
            "void f(void) { static int a; static int a; }",
            "error: redeclaration of a static local",
        ),
        (
            "typedef int T; int T;",
            "error: `T` is already another kind of name in this scope",
        ),
        (
            "enum E { A }; enum F { A = 3 };",
            "1:24: error: enumerator `A` is already declared in this scope",
        ),
        (
            "struct S { int a; }; struct S { int b; };",
            "error: `S` is already defined",
        ),
        (
            "struct S { struct S { int b; } a; };",
            "error: a record is defined inside itself",
        ),
        ("struct S { int a; }; union S *p;", "error: `S` is a struct"),
        (
            "struct S { int a; struct { int b, a; }; };",
            "error: duplicate member `a`",
        ),
        (
            "struct S { int a[]; int b; };",
            "error: a flexible array member must be the last member",
        ),
        (
            "struct S { int a : 0; };",
            "error: a named bit-field cannot have no width",
        ),
        (
            "struct S; struct S s;",
            "1:20: error: `s` has an incomplete type",
        ),
        ("void x;", "error: `x` has an incomplete type"),
        (
            "struct S { int a; }; int f(void) { struct S; struct S b; return 0; }",
            "error: `b` has an incomplete type",
        ),
        (
            "int f(int x) { return _Generic(x, default: 1, default: 2); }",
            "error: more than one `default` association",
        ),
        (
            "struct S { const int a; }; void f(struct S *p, struct S *q) { *p = *q; }",
            "error: cannot assign a record that has a const member",
        ),
        (
            "int x = 1; int y = x;",
            "1:20: error: initializer is not a constant",
        ),
        (
            "struct E {}; struct E e[3]; long n = &e[2] - &e[0];",
            "error: initializer is not a constant",
        ),
        (
            "int a[2][0]; enum { N = &a[1] - &a[0] };",
            "error: expected an integer constant enumerator",
        ),
        (
            "int a, b; int c = &a < &b;",
            "error: initializer is not a constant",
        ),
        (
            "int c = \"abc\"[4];",
            "error: initializer is not a constant",
        ),
        (
            "extern int w __attribute__((weak)); int c = &w != 0;",
            "error: initializer is not a constant",
        ),
        (
            "int a[2] = { 1, 2, 3 };",
            "1:20: error: too many initializers",
        ),
        (
            "int a[] = 5;",
            "1:11: error: array initializer must be an initializer list or string literal",
        ),
        (
            "int b[2] = 7;",
            "1:12: error: array initializer must be an initializer list or string literal",
        ),
        (
            "unsigned short c[] = \"hi\";",
            "1:22: error: string literal of the wrong width",
        ),
        (
            "struct f { int n; int a[]; } f = { 1, 5 };",
            "1:39: error: array initializer must be an initializer list or string literal",
        ),
        (
            "int f(int x) { switch (x) { case 1: case 1: return 0; } }",
            "error: duplicate case 1",
        ),
        (
            "int f(void) { return 1 + ; }",
            "1:26: error: expected an expression, found `;`",
        ),
        (
            "struct s; void f(_Atomic(struct s *) *p) { (*p)++; }",
            "error: arithmetic on a pointer to an incomplete type",
        ),
        (
            "void f(_Atomic(int (*)(void)) *p) { --*p; }",
            "error: arithmetic on a function pointer",
        ),
        (
            "void f(void) { __auto_type x; }",
            "error: `__auto_type` needs an initializer and a plain identifier",
        ),
        (
            "void f(void) { __auto_type *x = 0; }",
            "error: expected an identifier",
        ),
        (
            "void f(void) { __auto_type x = 1, y = 2; }",
            "error: `__auto_type` declares only one variable",
        ),
        (
            "void f(void) { __auto_type x = x; }",
            "error: `x` is not declared",
        ),
        (
            "void g(void); void f(void) { __auto_type x = g(); }",
            "error: `__auto_type` initializer has an incomplete type",
        ),
        (
            "struct s { unsigned x:3; }; void f(struct s s) { __auto_type x = s.x; }",
            "error: `__auto_type` cannot infer from a bit-field",
        ),
        (
            "void f(__auto_type x) {}",
            "error: `__auto_type` cannot declare a parameter",
        ),
        (
            "struct s { __auto_type x; };",
            "error: `__auto_type` cannot declare a struct member",
        ),
        (
            "int f(void) { return sizeof(__auto_type); }",
            "error: `__auto_type` is only allowed in variable declarations",
        ),
        (
            "typedef __auto_type T;",
            "error: `__auto_type` cannot declare a typedef",
        ),
        (
            "void f(void) { unsigned __auto_type x = 1; }",
            "error: invalid combination of type specifiers",
        ),
        (
            "int f(void) { return __builtin_sadd_overflow(1, 2, 3); }",
            "error: overflow result must be a pointer",
        ),
        (
            "int f(double *r) { return __builtin_sadd_overflow(1, 2, r); }",
            "error: overflow result pointer has an incompatible type",
        ),
        (
            "int f(int *a, int *r) { return __builtin_sadd_overflow(a, 2, r); }",
            "error: overflow operands must be arithmetic values",
        ),
        (
            "long f(int x, double p) { return __builtin_expect_with_probability(x, 1, p); }",
            "error: probability must be a constant floating-point expression",
        ),
        (
            "long f(int x) { return __builtin_expect_with_probability(x, 1, 1.5); }",
            "error: probability must be between 0 and 1",
        ),
        (
            "long f(int x) { return __builtin_expect_with_probability(x, 1, -0.1); }",
            "error: probability must be between 0 and 1",
        ),
        (
            "long f(int x) { return __builtin_expect_with_probability(x, 1, __builtin_nan(\"\")); }",
            "error: probability must be between 0 and 1",
        ),
        (
            "int g(void); long f(int x) { return __builtin_expect_with_probability(x, 1, (g(), 0.5)); }",
            "error: probability must be a constant floating-point expression",
        ),
        (
            "int g(void); long f(int x) { return __builtin_expect_with_probability(x, 1, 0.5 + (g(), 0.0)); }",
            "error: probability must be a constant floating-point expression",
        ),
        (
            "void *f(void *p, int n) { return __builtin_assume_aligned(p, n); }",
            "error: alignment must be a constant integer",
        ),
        (
            "void *f(void *p) { return __builtin_assume_aligned(p, 0); }",
            "error: alignment must be a nonzero power of two",
        ),
        (
            "void *f(void *p) { return __builtin_assume_aligned(p, 3); }",
            "error: alignment must be a nonzero power of two",
        ),
        (
            "void *f(void *p) { return __builtin_assume_aligned(p, 8.0); }",
            "error: alignment must be a constant integer",
        ),
        (
            "void *f(void *p) { return __builtin_assume_aligned(p, 8, p); }",
            "error: alignment offset must be an integer",
        ),
        (
            "void *f(void *p) { return __builtin_assume_aligned(p); }",
            "error: `__builtin_assume_aligned` takes 2 or 3 arguments",
        ),
        (
            "void *f(void *p) { return __builtin_assume_aligned(p, 8, 0, 0); }",
            "error: `__builtin_assume_aligned` takes 2 or 3 arguments",
        ),
        (
            "void *f(void) { return __builtin_assume_aligned(3, 8); }",
            "error: alignment hint needs a pointer",
        ),
        (
            "int g(void); void *f(void *p) { return __builtin_assume_aligned(p, (g(), 8)); }",
            "error: alignment must be a constant integer",
        ),
        (
            "void f(void) { __builtin_debugtrap(1); }",
            "error: builtin takes 0 argument(s)",
        ),
        (
            "struct __attribute__((packed)) S { char c; _Atomic int x; };",
            "error: unaligned atomic members are not supported",
        ),
        (
            "_Alignas(0) int f(void);",
            "error: `_Alignas` cannot apply to a function",
        ),
        (
            "_Alignas(1) int x;",
            "error: `_Alignas` cannot weaken natural alignment",
        ),
        (
            "int x __attribute__((aligned(3)));",
            "error: alignment must be a power of two",
        ),
        (
            "int x __attribute__((aligned(0)));",
            "error: alignment must be a power of two",
        ),
        (
            "_Alignas(-16) int x;",
            "error: alignment must be a power of two",
        ),
        (
            "_Alignas(131072) int x;",
            "error: alignment above 65536 is not supported",
        ),
        (
            "int n; _Alignas(n) int x;",
            "error: alignment must be an integer constant",
        ),
        (
            "_Alignas(16) typedef int I;",
            "error: `_Alignas` cannot apply to a typedef",
        ),
        (
            "typedef int Wide __attribute__((aligned(16))); Wide xs[2];",
            "error: array element size is not a multiple of its alignment",
        ),
        (
            "int f(int c) { if (c) goto missing; return 7; }",
            "1:28: error: undefined label `missing`",
        ),
        (
            "void *f(void) { { __label__ a; a:; } return &&a; }",
            "1:45: error: undefined label `a`",
        ),
        (
            "void f(void) { a:; a:; }",
            "1:20: error: duplicate label `a`",
        ),
        (
            "int f(void) { goto a; return sizeof(({ a: 1; })); }",
            "error: goto enters an unevaluated operand",
        ),
        (
            "int f(void) { goto a; return ({ a: 1; }); }",
            "error: goto enters a statement expression",
        ),
        (
            "int f(int n) { switch (n) { default: return ({ case 1:; 2; }); } }",
            "error: switch enters a statement expression",
        ),
        (
            "int f(int n) { (void)sizeof(({ goto end; 1; })); int a[n]; end:return 0; }",
            "error: goto enters the scope of a variably modified declaration",
        ),
        (
            "int f(int n) { (void)_Generic(n, int:1, default:({ goto *&&end; 1; })); typedef int Row[n]; end:return 0; }",
            "error: goto enters the scope of a variably modified declaration",
        ),
        (
            "void c(int *); int f(void) { (void)__builtin_choose_expr(1, 0, ({ goto end; 1; })); int x __attribute__((cleanup(c)))=1; end:return 0; }",
            "error: goto bypasses initialization of a cleanup local",
        ),
        (
            "int f(void) { void *p=&&end; (void)sizeof(({ goto *p; 1; })); end:return 0; }",
            "error: computed goto across",
        ),
        (
            "void f(void) { break; }",
            "error: `break` outside a loop or switch",
        ),
        (
            "void f(void) { for (;;) ; switch (1) { continue; } }",
            "error: `continue` outside a loop",
        ),
        (
            "struct S { _Alignas(16) unsigned x:3; };",
            "error: `_Alignas` cannot apply to a bit-field",
        ),
    ];
    let mut failures = Vec::new();
    for (src, want) in cases {
        match compile(src) {
            Ok(_) => failures.push(format!("`{src}` compiled")),
            Err(e) if !e.contains(want) => failures.push(format!("`{src}`: {e}")),
            Err(_) => {}
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Reserved Intel names must survive both assembler implementations, including
/// TLS references in debug info and symbol differences in function sizes.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn intel_symbol_names_with_debug_info_and_gnu_assembler() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/programs/asm_symbol_names.c");
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("intel-symbol-names");
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("names.i");
    run(Command::new("clang")
        .args(["-E", "-std=c11", "-o"])
        .arg(&input)
        .arg(&source));
    for optimize in [false, true] {
        let exe = dir.join(if optimize { "keel-O" } else { "keel" });
        build(
            &input,
            &exe,
            optimize,
            keel_c::Options {
                debug_info: true,
                ..Default::default()
            },
        )
        .unwrap();
        let gas = exe.with_extension("gas");
        run(Command::new("clang")
            .args(["-g", "-fno-integrated-as", "-o"])
            .arg(&gas)
            .arg(exe.with_extension("s")));
        for path in [&exe, &gas] {
            let result = run(&mut Command::new(path));
            assert_eq!(result.stdout, b"10 14 19\n");
        }
    }
}

#[test]
fn a_file_of_data_gets_a_compile_unit() {
    use keel_ir::Target;
    use object::{Object, ObjectSection};
    let source = "struct S { int a; struct S *next; }; struct S table[2] = {{1, 0}, {2, 0}};";
    for target in [
        Target::X86_64LinuxGnu,
        Target::Aarch64LinuxGnu,
        Target::Aarch64AppleDarwin,
    ] {
        let module = keel_c::compile(
            source,
            "table.c",
            keel_c::Options {
                target,
                debug_info: true,
                ..Default::default()
            },
        )
        .unwrap();
        let program = keel_codegen::compile_program(&module, target).unwrap();
        let bytes = keel_asm::assemble_program_for(target, &program).unwrap();
        let text = keel_codegen::compile(&module, target).unwrap();
        assert_eq!(
            bytes,
            keel_asm::assemble_source_for(target, &text).unwrap(),
            "{target:?}"
        );
        let object = object::File::parse(bytes.as_slice()).unwrap();
        let info = object.section_by_name(".debug_info").unwrap();
        let info = info.data().unwrap();
        for name in [&b"table.c\0"[..], b"table\0", b"next\0"] {
            assert!(
                info.windows(name.len()).any(|window| window == name),
                "{target:?}"
            );
        }
    }
}
