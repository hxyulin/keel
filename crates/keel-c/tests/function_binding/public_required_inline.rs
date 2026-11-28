use keel_ir::{InstData, Target};
use std::{fs, process::Command};

const SOURCE: &str = r#"
inline __attribute__((gnu_inline, always_inline)) int public_body(int x) {
    asm volatile("" : "+r"(x));
    return x + 5;
}
int direct(int x) { return public_body(x); }
int (*address(void))(int) { return public_body; }
int (*stored)(int) = public_body;
"#;
const RUNNER: &str = r#"
int public_body(int), direct(int);
int (*address(void))(int);
extern int (*stored)(int);
int main(void) { return direct(3)!=8 || public_body(3)!=8 || address()(3)!=8 || stored(3)!=8; }
"#;

#[test]
fn public_required_body_keeps_its_symbol_and_binding() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("public-required-inline");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("source.c"), SOURCE).unwrap();
    fs::write(dir.join("main.c"), RUNNER).unwrap();
    for target in Target::NATIVE {
        let source = if matches!(target, Target::Aarch64AppleDarwin | Target::X86_64LinuxGnu) {
            SOURCE.to_owned()
        } else {
            SOURCE.replace("asm volatile(\"\" : \"+r\"(x));", "")
        };
        for debug_info in [false, true] {
            let module = keel_c::compile(
                &source,
                "public-required.c",
                keel_c::Options {
                    target,
                    debug_info,
                    ..Default::default()
                },
            )
            .unwrap();
            keel_ir::verify_module(&module).unwrap();
            let body = module
                .functions
                .iter()
                .find(|f| f.name == "public_body")
                .unwrap();
            assert!(
                !body.local
                    && !body.attrs.weak
                    && !body.attrs.noninterposable
                    && !body.attrs.no_semantic_interposition
            );
            let direct = module
                .functions
                .iter()
                .find(|f| f.name == "direct")
                .unwrap();
            assert!(!direct.layout_insts().any(|(_, i)| matches!(direct.inst_data(i), InstData::Call { func, .. } if direct.callee(*func).name == "public_body")));
            for optimize in [false, true] {
                let mut module = module.clone();
                if optimize {
                    keel_opt::optimize(&mut module).unwrap();
                }
                let assembly = keel_codegen::compile(&module, target).unwrap();
                let stem = format!("generated-{target:?}-{debug_info}-{optimize}");
                let source = dir.join(format!("{stem}.s"));
                fs::write(&source, assembly).unwrap();
                if Some(target) == Target::host() {
                    let executable = dir.join(&stem);
                    let output = Command::new("clang")
                        .arg(&source)
                        .arg(dir.join("main.c"))
                        .arg("-o")
                        .arg(&executable)
                        .output()
                        .unwrap();
                    assert!(
                        output.status.success(),
                        "{}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                    assert_eq!(Command::new(executable).status().unwrap().code(), Some(0));
                }
            }
        }
    }
}

#[test]
fn weak_required_definitions_keep_the_binding_gate() {
    let error = keel_c::compile(
        "inline __attribute__((gnu_inline,always_inline,weak)) int f(int x) { asm volatile(\"\" : \"+r\"(x)); return x; } int g(int x) { return f(x); }",
        "weak-inline.c", keel_c::Options { target: Target::X86_64LinuxGnu, debug_info: false, ..Default::default() },
    ).unwrap_err();
    assert!(error.to_string().contains("public_definition"), "{error}");
}

#[test]
fn required_wrapper_preserves_ordinary_recursive_calls() {
    let source = r#"
int slow(int);
static __attribute__((always_inline)) inline int wrap(int x) { return slow(x); }
int slow(int x) { return x ? wrap(x - 1) + 1 : 0; }
__attribute__((always_inline)) int trigger(int x) { return x; }
int main(void) { return wrap(4) != 4; }
"#;
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("recursive-required-inline");
    fs::create_dir_all(&dir).unwrap();
    for target in Target::NATIVE {
        let mut module = keel_c::compile(
            source,
            "recursive-required.c",
            keel_c::Options {
                target,
                debug_info: false,
                ..Default::default()
            },
        )
        .unwrap();
        keel_ir::verify_module(&module).unwrap();
        for function in &module.functions {
            assert!(!function.layout_insts().any(|(_, inst)| matches!(
                function.inst_data(inst),
                InstData::Call { func, .. } if function.callee(*func).name == "wrap"
            )));
        }
        keel_opt::optimize(&mut module).unwrap();
        keel_ir::verify_module(&module).unwrap();
        if Some(target) == Target::host() {
            let assembly = dir.join("recursive.s");
            fs::write(&assembly, keel_codegen::compile(&module, target).unwrap()).unwrap();
            let executable = dir.join("recursive");
            let output = Command::new("clang")
                .arg(assembly)
                .arg("-o")
                .arg(&executable)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(Command::new(executable).status().unwrap().code(), Some(0));
        }
    }
}

#[test]
fn size_shares_guarded_and_cold_regions_and_retains_mandatory_inlining() {
    let guarded_body = "x = x * 3u + *input++;\n".repeat(128);
    let hot_body = "state = state * 7u + input[0];\n".repeat(48);
    let cold_body = "state = state * 3u + *input++;\n".repeat(104);
    let source = format!(
        r#"
static inline __attribute__((always_inline))
int guarded(const volatile unsigned *input, int n) {{
    if (!input || n < 0) return -1;
    unsigned x = n;
    {guarded_body}
    return (int)(x & 0x7fffffff);
}}
static inline __attribute__((always_inline))
unsigned rare(const volatile unsigned *input, unsigned mode) {{
    volatile unsigned state = 17;
    if (__builtin_expect(mode == 1, 0)) {{
        state += 19;
        goto shared;
    }}
    if (__builtin_expect(mode == 2, 0)) goto shared;
    {hot_body}
    return state;
shared:
    {cold_body}
    return state;
}}
unsigned run(const volatile unsigned *input, unsigned mode) {{
    unsigned a = guarded(input, (int)mode) + (unsigned)guarded(input + 1, -1);
    unsigned b = guarded(input + 2, (int)mode) + (unsigned)guarded(input + 3, 8);
    return a ^ b ^ rare(input,mode) ^ rare(input+1,mode+1)
        ^ rare(input+2,mode+2) ^ rare(input+3,mode+3);
}}
"#
    );
    let target = Target::X86_64LinuxGnu;
    let observes_frame = source.replace(
        "unsigned x = n;",
        "unsigned x = n; if (!__builtin_frame_address(0)) return -1;",
    );
    for (input, share, can_share_guarded) in [
        (&source, false, false),
        (&source, true, true),
        (&observes_frame, true, false),
    ] {
        let module = keel_c::compile_with_language(
            input,
            "shared-regions.c",
            keel_c::Options {
                target,
                ..Default::default()
            },
            keel_c::FunctionBinding::default(),
            keel_c::LibraryBuiltins::hosted(),
            keel_c::LanguageOptions {
                share_inline_regions: share,
                ..Default::default()
            },
        )
        .unwrap();
        keel_ir::verify_module(&module).unwrap();
        let names = module
            .functions
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>();
        assert!(
            !names.contains(&"guarded") && !names.contains(&"rare"),
            "{names:?}"
        );
        assert_eq!(
            names.contains(&"guarded.outlined"),
            can_share_guarded,
            "{names:?}"
        );
        assert_eq!(names.contains(&"rare.outlined"), share, "{names:?}");
        if can_share_guarded {
            let asm = keel_codegen::compile(&module, target).unwrap();
            keel_test_support::native_program!("mandatory-inline-shared-regions")
                .file("optimized.s", asm)
                .file(
                    "reference.c",
                    source.replace("unsigned run(", "unsigned reference("),
                )
                .file(
                    "driver.c",
                    r#"
unsigned run(const volatile unsigned *, unsigned);
unsigned reference(const volatile unsigned *, unsigned);
int main(void) {
    unsigned values[150];
    for (unsigned i = 0; i < 150; i++) values[i] = i * 19 + 367;
    for (unsigned i = 0; i < 7; i++) {
        if (run(values, i) != reference(values, i)) return 1;
    }
    return 0;
}
"#,
                )
                .link(["optimized.s", "reference.c", "driver.c"])
                .check();
        }
    }
}
