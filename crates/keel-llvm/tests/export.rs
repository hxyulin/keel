#[path = "export/aggregate_va_arg_rejection.rs"]
mod aggregate_va_arg_rejection;
#[path = "export/native.rs"]
mod native;
#[path = "export/raw_div.rs"]
mod raw_div;
#[path = "export/special_entries.rs"]
mod special_entries;
#[path = "export/weak_odr.rs"]
mod weak_odr;
#[path = "export/x86_cx16.rs"]
mod x86_cx16;
#[path = "export/x86_vector_abi.rs"]
mod x86_vector_abi;

use keel_llvm::{TargetProfile, export};
use std::process::Command;
fn translate(src: &str) -> Result<String, String> {
    export(&keel_ir::parse(src).unwrap(), TargetProfile::AppleArm64)
}
#[test]
fn memcmp_builtin_fallback_merges_ordinary_import_and_rejects_conflicts() {
    let body = "func @f(ptr,ptr,i64)->i32 {\nblock0(v0:ptr,v1:ptr,v2:i64):\n v3 = intrinsic memcmp(v0,v1,v2)\n return v3\n}";
    for prefix in ["", "decl @memcmp(ptr,ptr,i64)->i32\n"] {
        let ll = translate(&format!("{prefix}{body}")).unwrap();
        assert_eq!(
            ll.lines().filter(|s| s.starts_with("declare i32")).count(),
            1,
            "{ll}"
        );
        assert!(ll.contains("call i32"), "{ll}");
    }
    assert!(
        translate(&format!("decl @memcmp(ptr,ptr,i64)->i64\n{body}"))
            .unwrap_err()
            .contains("incompatible builtin fallback")
    );
}
#[test]
fn definition_restrict_facts_become_parameter_noalias() {
    let ll = translate("func @read(ptr) -> i32 restrict_params(0) {\nblock0(v0: ptr):\n v1 = load.i32 v0\n return v1\n}\n").unwrap();
    assert!(ll.contains("define i32"));
    assert!(ll.contains("ptr noalias %v0"));
    assert!(!ll.contains("restrict_params"));
}
#[test]
fn cfg_and_semantic_shapes() {
    let ll = translate(include_str!("fixtures/core.keel")).unwrap();
    assert!(ll.contains("phi i64 [ %v1, %edge3_0 ]"));
    assert!(ll.contains("and i64 %v1, 63"));
    assert!(ll.contains("and i8 %t2.amount, 7"));
    assert!(ll.contains("fcmp une double"));
    assert!(ll.contains("zext i1"));
    assert!(!ll.contains("load volatile")); // fixture has volatile store
    assert!(ll.contains("store volatile i64"));
    assert!(ll.contains("llvm.fptosi.sat.i32.f64"));
    assert!(ll.contains("llvm.fptoui.sat.i64.f32"));
    assert!(!ll.contains("inbounds"));
    assert!(!ll.contains("nsw"));
    assert!(!ll.contains("fast "));
}
#[test]
fn reject_division_with_context() {
    for op in ["sdiv", "udiv", "srem"] {
        let src = format!(
            "func @bad(i64, i64) -> i64 {{\nblock0(v0: i64, v1: i64):\n v2 = {op} v0, v1\n return v2\n}}\n"
        );
        let error = translate(&src).unwrap_err();
        assert!(error.contains("function @bad: block0, inst0"), "{error}");
        assert!(error.contains("unsupported binary operation"));
    }
}
#[test]
fn scopes_left_by_the_inliner_are_ignored() {
    let ll = translate(
        "func @f(i32) -> i32 {\n    dscope ds0\n    dscope ds1 in ds0\n\
         block0(v0: i32):\n    v1 = imul v0, v0\n    return v1\n}\n",
    )
    .unwrap();
    assert!(ll.contains("mul i32 %v0, %v0"), "{ll}");
}
#[test]
fn reject_aggregate_signature() {
    let m = keel_ir::Module {
        decls: vec![keel_ir::FuncDecl {
            name: "aggregate".into(),
            attrs: Default::default(),
            sig: keel_ir::Signature {
                params: vec![keel_ir::AbiParam {
                    ty: keel_ir::Type::Ptr,
                    ext: keel_ir::ArgExt::None,
                    purpose: keel_ir::Purpose::ByVal(keel_ir::Layout::Scalar(keel_ir::Type::I64)),
                }],
                ..keel_ir::Signature::new(&[], &[])
            },
        }],
        ..Default::default()
    };
    assert!(
        export(&m, TargetProfile::AppleArm64)
            .unwrap_err()
            .contains("aggregate byval/sret")
    );
}
#[test]
fn reject_debug_and_atomic() {
    let debug = "file f0 = \"x.c\"\n";
    assert!(translate(debug).unwrap_err().contains("debug information"));
    let atomic = "func @bad(ptr) -> i64 {\nblock0(v0: ptr):\n v1 = atomic_load.i64 seq_cst v0\n return v1\n}\n";
    assert!(
        translate(atomic)
            .unwrap_err()
            .contains("unsupported instruction")
    );
}
#[test]
fn failed_export_does_not_publish_output() {
    let dir = std::env::temp_dir().join(format!("keel-llvm-atomic-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("bad.keel");
    let output = dir.join("out.ll");
    std::fs::write(&input,"func @bad(i64, i64) -> i64 {\nblock0(v0: i64, v1: i64):\n v2 = sdiv v0, v1\n return v2\n}\n").unwrap();
    std::fs::write(&output, "sentinel").unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_keel-llvm"))
        .args(["--target", "arm64-apple-macosx11.0.0"])
        .arg(&input)
        .arg("-o")
        .arg(&output)
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    assert_eq!(std::fs::read_to_string(output).unwrap(), "sentinel");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn ordinary_functions_and_calls_are_not_builtins() {
    let ll = translate(include_str!("fixtures/libcall.keel")).unwrap();
    for line in ll.lines().filter(|line| {
        line.starts_with("declare ") || line.starts_with("define ") || line.contains(" = call ")
    }) {
        assert!(line.contains("nobuiltin"), "{line}");
    }
    let core = translate(include_str!("fixtures/core.keel")).unwrap();
    for line in core.lines().filter(|line| line.contains("@llvm.")) {
        assert!(
            !line.contains("nobuiltin"),
            "explicit intrinsic disabled: {line}"
        );
    }
}

#[test]
fn extended_fixtures_export_completely() {
    for source in [
        include_str!("fixtures/extended.keel"),
        include_str!("fixtures/wide.keel"),
    ] {
        let ll = translate(source).unwrap();
        assert!(ll.contains("define "));
        assert!(!ll.contains(" fast "));
    }
}

#[test]
fn rejected_feature_matrix() {
    for (source, expected) in [
        ("decl @bad(i128)", "i128 ABI"),
        ("decl @bad() -> (i64, i64)", "multiple-result"),
        ("decl @bad(i32, ...)", "variadic"),
        ("decl @bad(ptr) -> i32 cc(c) returns_twice", "returns_twice"),
        ("data @tls = thread_local align 8 { i64 0 }", "thread-local"),
        ("decl @bad(ptr sret {i64})", "aggregate byval/sret"),
        (
            "func @bad(i32x4) -> i32x4 {\nblock0(v0: i32x4):\n return v0\n}",
            "vector types",
        ),
        (
            "func @bad() {\nblock0:\n asm \"nop\", \"\"()\n return\n}",
            "unsupported instruction",
        ),
        (
            "decl @personality()\nfunc @bad() cc(c) personality @personality {\nblock0:\n return\n}",
            "exception handling/debug",
        ),
        ("decl @llvm.reserved()", "intrinsic namespace"),
        ("func @bad() {\nblock0:\n jump block0\n}", "entry"),
    ] {
        let error = translate(source).unwrap_err();
        assert!(error.contains(expected), "expected {expected}: {error}");
    }
}

#[test]
fn symbols_are_quoted_by_bytes_and_duplicates_rejected() {
    let mut m = keel_ir::parse("func @placeholder() {\nblock0:\n return\n}\n").unwrap();
    m.functions[0].name = "odd\"\\é".into();
    let ll = export(&m, TargetProfile::AppleArm64).unwrap();
    assert!(ll.contains("@\"\\6F\\64\\64\\22\\5C\\C3\\A9\""), "{ll}");
    m.functions.push(m.functions[0].clone());
    assert!(
        export(&m, TargetProfile::AppleArm64)
            .unwrap_err()
            .contains("more than once")
    );
}

#[test]
fn cli_whole_module_buffering_and_errors() {
    let dir = std::env::temp_dir().join(format!("keel-llvm-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let valid = dir.join("valid.keel");
    let late = dir.join("late.keel");
    let malformed = dir.join("parse.keel");
    std::fs::write(&valid, "func @ok() {\nblock0:\n return\n}\n").unwrap();
    let unsupported = "func @late(ptr) -> i64 {\nblock0(v0: ptr):\n v1 = atomic_load.i64 seq_cst v0\n return v1\n}\n";
    std::fs::write(
        &late,
        format!(
            "{}\n{unsupported}",
            std::fs::read_to_string(&valid).unwrap()
        ),
    )
    .unwrap();
    std::fs::write(&malformed, "invalid syntax").unwrap();
    let exe = env!("CARGO_BIN_EXE_keel-llvm");
    for args in [
        vec![valid.to_str().unwrap()],
        vec!["--target", "wrong", valid.to_str().unwrap()],
        vec!["--target"],
        vec![
            "--target",
            "arm64-apple-macosx11.0.0",
            late.to_str().unwrap(),
        ],
        vec![
            "--target",
            "arm64-apple-macosx11.0.0",
            malformed.to_str().unwrap(),
        ],
        vec![
            "--target",
            "arm64-apple-macosx11.0.0",
            "/nonexistent/keel-llvm-input",
        ],
    ] {
        let result = Command::new(exe).args(args).output().unwrap();
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
        assert!(!result.stderr.is_empty());
    }
    let success = Command::new(exe)
        .args(["--target", "arm64-apple-macosx11.0.0"])
        .arg(&valid)
        .output()
        .unwrap();
    assert!(success.status.success());
    assert!(
        String::from_utf8(success.stdout)
            .unwrap()
            .contains("define ")
    );
    let sentinel = dir.join("sentinel.ll");
    std::fs::write(&sentinel, "sentinel").unwrap();
    let result = Command::new(exe)
        .args(["--target", "arm64-apple-macosx11.0.0"])
        .arg(&late)
        .arg("-o")
        .arg(&sentinel)
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "sentinel");
    // A nonempty directory is an invalid output file. The temporary file must
    // be removed, while its existing contents survive the failed rename.
    let child = Command::new(exe)
        .args(["--target", "arm64-apple-macosx11.0.0"])
        .arg(&valid)
        .arg("-o")
        .arg(&dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let child_pid = child.id();
    let result = child.wait_with_output().unwrap();
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "sentinel");
    let temporary = format!(
        ".{}.{child_pid}.",
        dir.file_name().unwrap().to_string_lossy()
    );
    assert!(!std::fs::read_dir(dir.parent().unwrap()).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(&temporary)
    }));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn low_lane_widening_keeps_the_exporters_explicit_vector_rejection() {
    for op in ["swiden_low", "uwiden_low"] {
        let source = format!(
            "func @widen(ptr, ptr) {{\nblock0(v0: ptr, v1: ptr):\n v2 = load.i8x16 v0\n v3 = {op}.i64x2 v2\n store v3, v1\n return\n}}\n"
        );
        let module = keel_ir::parse(&source).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let error = export(&module, TargetProfile::AppleArm64).unwrap_err();
        assert!(error.contains("vector types are unsupported"), "{error}");
    }
}

#[test]
fn lifecycle_metadata_cannot_be_silently_exported() {
    for attr in ["constructor", "destructor"] {
        let src = format!("func @callback() cc(c) {attr} {{\nblock0:\n return\n}}\n");
        assert!(translate(&src).unwrap_err().contains("lifecycle"));
    }
}

#[test]
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn compiler_used_survives_llvm_optimization_without_linker_retention() {
    let ll = translate("func @emitted() cc(c) used local {\nblock0:\n return\n}\nfunc @main() -> i32 cc(c) {\nblock0:\n v0 = iconst.i32 0\n return v0\n}\n").unwrap();
    let dir = std::env::temp_dir().join(format!("keel-llvm-used-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("used.ll");
    let object = dir.join("used.o");
    let exe = dir.join("used");
    std::fs::write(&input, ll).unwrap();
    for args in [
        vec![
            "-O2",
            "-c",
            input.to_str().unwrap(),
            "-o",
            object.to_str().unwrap(),
        ],
        vec![
            object.to_str().unwrap(),
            "-Wl,-dead_strip",
            "-o",
            exe.to_str().unwrap(),
        ],
    ] {
        let output = Command::new("clang").args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let symbols = Command::new("nm").arg(&object).output().unwrap();
    assert!(symbols.status.success());
    assert!(String::from_utf8_lossy(&symbols.stdout).contains("_emitted"));
    let symbols = Command::new("nm").arg(&exe).output().unwrap();
    assert!(symbols.status.success());
    assert!(!String::from_utf8_lossy(&symbols.stdout).contains("_emitted"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn custom_placement_and_retention_cannot_be_silently_exported() {
    for src in [
        "func @f() retain {\nblock0:\n return\n}\n",
        "func @f() section \".custom\" {\nblock0:\n return\n}\n",
        "data @x = retain align 4 { i32 7 }\n",
        "data @x = section \".custom\" align 4 { i32 7 }\n",
        "data @x = thread_local retain section \".tls_custom\" align 4 { i32 7 }\n",
    ] {
        assert!(
            translate(src)
                .unwrap_err()
                .contains("custom sections or linker retention")
        );
    }
}

#[test]
fn byte_pointer_storage_and_function_alignment_reach_llvm() {
    let ll = translate("data @target = align 1 { b\"abcd\" }\ndata @packed = align 1 { i8 90, ptr @target + 3, i8 85 }\ndecl @external() align 32\nfunc @before() {\nblock0:\n return\n}\nfunc @aligned() align 64 {\nblock0:\n return\n}\n").unwrap();
    assert!(ll.contains("<{ i8, ptr, i8 }>"), "{ll}");
    assert!(
        ll.lines()
            .any(|l| l.starts_with("declare void") && l.ends_with("() nobuiltin align 32")),
        "{ll}"
    );
    assert!(
        ll.lines()
            .any(|l| l.starts_with("define void") && l.ends_with("() nobuiltin align 64 {")),
        "{ll}"
    );
    let dir = std::env::temp_dir().join(format!("keel-llvm-storage-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("storage.ll"), ll).unwrap();
    let output = Command::new("clang")
        .args(["-c", "-x", "ir"])
        .arg(dir.join("storage.ll"))
        .arg("-o")
        .arg(dir.join("storage.o"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn unsigned_remainder_traps_on_zero_before_evaluation() {
    for width in [8, 16, 32, 64] {
        let src = format!(
            "func @rem(i{width}, i{width}) -> i{width} {{\nblock0(v0:i{width},v1:i{width}):\n v2 = urem v0,v1\n return v2\n}}"
        );
        let ll = translate(&src).unwrap();
        assert!(ll.contains(&format!("icmp eq i{width} %v1, 0")), "{ll}");
        assert!(ll.contains("call void @llvm.trap()\n  unreachable"), "{ll}");
        assert!(
            ll.contains(&format!("urem0.ok:\n  %v2 = urem i{width}")),
            "{ll}"
        );
    }
}

#[test]
fn nullable_readable_and_readable_or_null_deduplicate_dereferenceable_or_null() {
    let ll = translate(
        "decl @f(ptr) contract(param(0, readable 8, readable_or_null 16))\n\
         decl @g(ptr) contract(param(0, readable 32, readable_or_null 16))\n\
         decl @h(ptr) contract(param(0, nonnull, readable 8, readable_or_null 16))\n",
    )
    .unwrap();
    let f_line = ll.lines().find(|l| l.contains("@\"\\66\"")).unwrap();
    assert_eq!(
        f_line.matches("dereferenceable_or_null").count(),
        1,
        "{f_line}"
    );
    assert!(f_line.contains("dereferenceable_or_null(16)"), "{f_line}");

    let g_line = ll.lines().find(|l| l.contains("@\"\\67\"")).unwrap();
    assert_eq!(
        g_line.matches("dereferenceable_or_null").count(),
        1,
        "{g_line}"
    );
    assert!(g_line.contains("dereferenceable_or_null(32)"), "{g_line}");

    let h_line = ll.lines().find(|l| l.contains("@\"\\68\"")).unwrap();
    assert!(h_line.contains("dereferenceable(8)"), "{h_line}");
    assert!(h_line.contains("dereferenceable_or_null(16)"), "{h_line}");
}

#[test]
fn fast_calling_convention_exports_fastcc_consistently() {
    let ll = translate(
        "decl @ext_fast(i32) -> i32 cc(fast) noninterposable\n\
         func @helper(i32) -> i32 cc(fast) local {\n\
         block0(v0: i32):\n\
             return v0\n\
         }\n\
         func @caller(i32) -> i32 {\n\
         block0(v0: i32):\n\
             v1 = call @helper(v0)\n\
             v2 = call @ext_fast(v1)\n\
             return v2\n\
         }\n",
    )
    .unwrap();
    assert!(ll.contains("declare fastcc i32"), "{ll}");
    assert!(ll.contains("define internal fastcc i32"), "{ll}");
    assert_eq!(ll.matches("call fastcc i32").count(), 2, "{ll}");
}
