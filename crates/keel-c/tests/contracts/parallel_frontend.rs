use keel_c::{Diagnostic, LanguageOptions, LibraryBuiltins, Options};
use keel_ir::{Module, Target};
use std::{fmt::Write, num::NonZeroUsize};

fn large_unit(source: &str) -> String {
    // Use enough typed body nodes to pass the worker cutoff. These static
    // definitions also exercise the discard path.
    let mut unit = source.to_owned();
    let statements = "x += x ^ 17;\n".repeat(320);
    for i in 0..64 {
        writeln!(
            unit,
            "static int pad_{i}(int x) {{ {statements} return x; }}"
        )
        .unwrap();
    }
    unit
}

fn compile(
    source: &str,
    workers: usize,
    debug_info: bool,
    language: LanguageOptions,
) -> (Result<Module, Diagnostic>, Vec<Diagnostic>) {
    let mut warnings = Vec::new();
    let module = keel_c::compile_with_diagnostics_and_workers(
        source,
        "parallel.c",
        Options {
            target: Target::X86_64LinuxGnu,
            debug_info,
            ..Default::default()
        },
        Default::default(),
        LibraryBuiltins::hosted(),
        language,
        &mut warnings,
        NonZeroUsize::new(workers).unwrap(),
    );
    (module, warnings)
}

fn diagnostic_text(diagnostics: &[Diagnostic]) -> Vec<String> {
    diagnostics.iter().map(ToString::to_string).collect()
}

#[test]
fn validation_reports_the_same_first_error_after_parse_warnings() {
    let source = large_unit(
        r#"
__attribute__((ms_abi)) int foreign(void);
# 1 "warnings.c"
int warn_a(void) { return 1; }
int warn_b(void) { return 2; }
int warn_c(void) { return 3; }
# 1 "first-error.c"
static int rejected_even_if_unused(void) { return foreign(); }
# 1 "second-error.c"
int second_error(void) { return foreign(); }
"#,
    );
    let language = LanguageOptions {
        warn_missing_prototypes: true,
        ..Default::default()
    };
    let (serial, serial_warnings) = compile(&source, 1, false, language);
    let serial = serial.unwrap_err();
    assert_eq!(serial.file, "first-error.c");
    assert!(serial.message.contains("Microsoft x64"));
    assert_eq!(serial_warnings.len(), 4);
    assert_eq!(
        serial_warnings
            .iter()
            .take(3)
            .map(|w| w.line)
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
    let (parallel, parallel_warnings) = compile(&source, 4, false, language);
    assert_eq!(parallel.unwrap_err().to_string(), serial.to_string());
    assert_eq!(
        diagnostic_text(&parallel_warnings),
        diagnostic_text(&serial_warnings)
    );
}

#[test]
fn worklist_emission_preserves_data_debug_types_and_lowering_warnings() {
    let source = large_unit(
        r#"
typedef struct { int field; } Record;
int use_data(char *, const char *);
int old();
static int a(int);
# 1 "b.c"
static int b(int n) {
    char local[] = "first initializer";
    static Record kept = { 3 };
    if (n) return use_data(local, "shared literal") + kept.field;
}
# 1 "a.c"
static int a(int n) {
    char local[] = "second initializer";
    if (n) return b(n) + use_data(local, "shared literal");
}
# 1 "root.c"
int (*address(void))() { return old; }
int root(int n) { return a(n) + old(n); }
int another(int n) {
    char local[] = "first initializer";
    return use_data(local, "another literal");
}
"#,
    );
    let language = LanguageOptions {
        warn_return_type: true,
        ..Default::default()
    };
    for debug in [false, true] {
        let (serial, serial_warnings) = compile(&source, 1, debug, language);
        let serial = serial.unwrap();
        assert_eq!(
            serial_warnings
                .iter()
                .map(|w| w.file.as_str())
                .collect::<Vec<_>>(),
            ["a.c", "b.c"]
        );
        assert_eq!(
            serial
                .data
                .iter()
                .filter(|d| d.name.starts_with(".init."))
                .count(),
            2
        );
        let (parallel, parallel_warnings) = compile(&source, 4, debug, language);
        let parallel = parallel.unwrap();
        keel_ir::verify_module(&parallel).unwrap();
        assert_eq!(parallel.to_string(), serial.to_string());
        assert_eq!(
            diagnostic_text(&parallel_warnings),
            diagnostic_text(&serial_warnings)
        );
    }
}

#[test]
fn an_unprototyped_call_uses_the_signature_of_the_first_reached_call() {
    let source = large_unit(
        r#"
int old();
# 1 "reached-second.c"
static int second(void) { return old(1.0); }
# 1 "reached-first.c"
static int first(void) { return old(1); }
int root(void) { return second() + first(); }
"#,
    );
    let (serial, _) = compile(&source, 1, false, Default::default());
    let serial = serial.unwrap_err();
    assert_eq!(serial.file, "reached-second.c");
    assert!(serial.message.contains("unprototyped call arguments"));
    let (parallel, _) = compile(&source, 4, false, Default::default());
    assert_eq!(parallel.unwrap_err().to_string(), serial.to_string());
}
