//! Operations outside the interpreter's model stop with `Unsupported`.

use super::{module, run};
use keel_ir_interp::{Interpreter, Outcome, Val};

fn unsupported(src: &str, name: &str) -> String {
    match run(src, name, &[]) {
        Outcome::Unsupported(what) => what,
        other => panic!("expected Unsupported, got {other:?}"),
    }
}

#[test]
fn external_calls() {
    let src = "\
decl @putchar(i32) -> i32
func @f() -> i32 {
block0:
    v0 = iconst.i32 65
    v1 = call @putchar(v0)
    return v1
}
";
    assert!(unsupported(src, "f").contains("@putchar"));
    assert!(matches!(run(src, "putchar", &[]), Outcome::Unsupported(_)));
}

#[test]
fn undefined_data() {
    let src = "\
decl data @environ
func @f() -> ptr {
block0:
    v0 = symbol_addr @environ
    return v0
}
";
    assert!(unsupported(src, "f").contains("@environ"));
}

#[test]
fn unresolved_initializers_propagate_through_data_cycles() {
    let root = "data @root = align 8 { ptr @middle }";
    let middle = "data @middle = align 8 { ptr @leaf, rtti_name @root }";
    for objects in [format!("{root}\n{middle}"), format!("{middle}\n{root}")] {
        for defined in [false, true] {
            let leaf = if defined {
                "data @leaf = align 8 { i64 42 }"
            } else {
                "decl data @leaf"
            };
            let m = module(&format!(
                "{objects}\n{leaf}\n\
                 data @tag = align 8 {{ rtti_name @middle }}\n\
                 data @other = align 8 {{ i64 7 }}\n\
                 func @f() -> ptr {{\nblock0:\n\
                     v0 = symbol_addr @root\n\
                     v1 = load.ptr v0\n\
                     v2 = load.ptr v1\n\
                     return v2\n}}\n"
            ));
            let mut interp = Interpreter::new(&m);
            assert!(interp.symbol_addr("other").is_some());
            assert_eq!(interp.symbol_addr("tag").is_some(), defined);
            if defined {
                let addr = interp.symbol_addr("leaf").unwrap();
                assert_eq!(interp.call("f", &[]), Outcome::Return(vec![Val::Ptr(addr)]));
            } else {
                assert!(matches!(interp.call("f", &[]), Outcome::Unsupported(_)));
            }
        }
    }
}

#[test]
fn target_intrinsics_and_f80() {
    let debugtrap = "func @f() {\nblock0:\n    intrinsic debugtrap()\n    return\n}\n";
    assert!(unsupported(debugtrap, "f").contains("debugtrap"));
    let f80 = "func @f() -> f80 {\nblock0:\n    v0 = fconst.f80 16383, 0x8000000000000000\n    return v0\n}\n";
    assert!(unsupported(f80, "f").contains("f80"));
}

#[test]
fn variadic_arguments() {
    let src = "\
func @f(i32, ...) -> i32 {
    ss0 = stack_slot 32, align 8
block0(v0: i32):
    v1 = stack_addr ss0
    intrinsic va_start(v1)
    v2 = va_arg.i32 v1
    return v2
}
func @g() -> i32 {
block0:
    v0 = iconst.i32 1
    v1 = call @f(v0, v0)
    return v1
}
";
    assert!(unsupported(src, "g").contains("va_start"));
}
