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
