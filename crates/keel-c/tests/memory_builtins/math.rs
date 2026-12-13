use super::*;

#[test]
fn rounding_extremes_and_fused_calls_become_operations() {
    for (name, arity, operation) in [
        ("floor", 1, "ffloor"),
        ("ceil", 1, "fceil"),
        ("trunc", 1, "ftrunc"),
        ("round", 1, "ftrunc"),
        ("fmin", 2, "select"),
        ("fmax", 2, "select"),
        ("fma", 3, "fma"),
    ] {
        for (suffix, ty) in [("", "double"), ("f", "float"), ("l", "long double")] {
            let name = format!("{name}{suffix}");
            let params = vec![ty; arity].join(", ");
            let source = format!(
                "{ty} {name}({params}); {ty} f({ty} x, {ty} y) {{ return {name}({}); }}",
                ["x", "y", "x"][..arity].join(", ")
            );
            for target in Target::NATIVE {
                if ty == "long double" && target != Target::Aarch64AppleDarwin {
                    continue;
                }
                let module = compile(&source, target);
                let expanded = arity == 2 || target != Target::X86_64LinuxGnu;
                assert_eq!(calls(&module, &name), !expanded, "{target:?} {module}");
                assert_eq!(
                    module.to_string().contains(&format!("= {operation} ")),
                    expanded
                );
                keel_codegen::compile(&module, target).unwrap();
            }
        }
    }
    // Only Darwin's libm leaves `errno` alone.
    for name in ["lround", "llroundf"] {
        let (ret, ty) = if name == "lround" {
            ("long", "double")
        } else {
            ("long long", "float")
        };
        let source = format!("{ret} {name}({ty}); {ret} f({ty} x) {{ return {name}(x); }}");
        for target in Target::NATIVE {
            let module = compile(&source, target);
            assert_eq!(calls(&module, name), target != Target::Aarch64AppleDarwin);
        }
    }
}

#[test]
fn strlen_of_a_literal_is_a_constant() {
    let declaration = "unsigned long strlen(const char *);";
    for (argument, length) in [
        ("\"abc\"", Some(3)),
        ("\"ab\\0c\"", Some(2)),
        ("\"abc\" + 1", Some(2)),
        ("\"abc\" + 4", None),
        ("(const char *)L\"abc\"", None),
        ("s", None),
    ] {
        let source = format!(
            "{declaration} unsigned long f(const char *s) {{ return strlen({argument}); }}"
        );
        let module = compile(&source, Target::Aarch64AppleDarwin);
        assert_eq!(calls(&module, "strlen"), length.is_none(), "{module}");
        if let Some(length) = length {
            assert!(
                module
                    .to_string()
                    .contains(&format!("iconst.i64 {length}\n")),
                "{module}"
            );
        }
    }
}

#[test]
fn fmin_fmax_preserve_signed_zero_and_ignore_single_nan() {
    let source = r#"
double fmin(double, double);
double fmax(double, double);
float fminf(float, float);
float fmaxf(float, float);

static unsigned long dbits(double d) {
    unsigned long u;
    __builtin_memcpy(&u, &d, sizeof u);
    return u;
}
static unsigned fbits(float f) {
    unsigned u;
    __builtin_memcpy(&u, &f, sizeof u);
    return u;
}

int test_fmin_fmax(double pz, double nz, double nan, float fpz, float fnz, float fnan) {
    if (dbits(fmin(pz, nz)) != dbits(nz)) return 1;
    if (dbits(fmin(nz, pz)) != dbits(nz)) return 2;
    if (dbits(fmax(nz, pz)) != dbits(pz)) return 3;
    if (dbits(fmax(pz, nz)) != dbits(pz)) return 4;
    if (fmin(nan, 2.5) != 2.5) return 5;
    if (fmin(2.5, nan) != 2.5) return 6;
    if (fmax(nan, 2.5) != 2.5) return 7;
    if (fmax(2.5, nan) != 2.5) return 8;
    if (fbits(fminf(fpz, fnz)) != fbits(fnz)) return 9;
    if (fbits(fminf(fnz, fpz)) != fbits(fnz)) return 10;
    if (fbits(fmaxf(fnz, fpz)) != fbits(fpz)) return 11;
    if (fbits(fmaxf(fpz, fnz)) != fbits(fpz)) return 12;
    if (fminf(fnan, 3.5f) != 3.5f) return 13;
    if (fminf(3.5f, fnan) != 3.5f) return 14;
    if (fmaxf(fnan, 3.5f) != 3.5f) return 15;
    if (fmaxf(3.5f, fnan) != 3.5f) return 16;
    return 0;
}
"#;
    for target in Target::NATIVE {
        let module = compile(source, target);
        let ir = module.to_string();
        assert!(ir.contains("= fmin "), "{target:?}: {ir}");
        assert!(ir.contains("= fmax "), "{target:?}: {ir}");
        let asm = keel_codegen::compile(&module, target).unwrap();
        if Some(target) == Target::host() {
            let dir =
                std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("fmin-fmax-signed-zero");
            std::fs::create_dir_all(&dir).unwrap();
            let asm_path = dir.join("test.s");
            let main_path = dir.join("main.c");
            let exe = dir.join("run");
            std::fs::write(&asm_path, &asm).unwrap();
            std::fs::write(
                &main_path,
                r#"
                int test_fmin_fmax(double, double, double, float, float, float);
                int main(void) {
                    return test_fmin_fmax(0.0, -0.0, __builtin_nan(""), 0.0f, -0.0f, __builtin_nanf(""));
                }
                "#,
            )
            .unwrap();
            let link = std::process::Command::new("clang")
                .arg(&asm_path)
                .arg(&main_path)
                .arg("-o")
                .arg(&exe)
                .output()
                .unwrap();
            assert!(
                link.status.success(),
                "{}",
                String::from_utf8_lossy(&link.stderr)
            );
            let run = std::process::Command::new(&exe).status().unwrap();
            assert!(run.success(), "fmin/fmax signed-zero check failed: {run:?}");
        }
    }
}
