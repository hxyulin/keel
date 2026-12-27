use keel_codegen::thumb::compile;
use object::{Object, ObjectSection};

#[test]
fn word_calls_reserve_an_aligned_outgoing_area_and_restore_the_frame() {
    let module = keel_ir::parse(
        "decl @callee(i32, i32, i32, i32, i32) -> i32 cc(c)
         func @caller(i32) -> i32 cc(c) {
         block0(v0: i32):
             v1 = call @callee(v0, v0, v0, v0, v0)
             v2 = iadd v0, v1
             return v2
         }",
    )
    .unwrap();
    let asm = compile(&module).unwrap();
    assert!(asm.contains("sub sp, #16"));
    assert!(asm.contains("str r4, [sp, #0]"));
    assert!(asm.contains("add sp, #16"));
    let bytes = keel_asm::assemble_source_for(keel_ir::Target::Thumbv7emNoneEabi, &asm).unwrap();
    let object = object::File::parse(bytes.as_slice()).unwrap();
    assert_eq!(
        object
            .section_by_name(".text")
            .unwrap()
            .relocations()
            .count(),
        1
    );
}

#[test]
fn a_wide_comparison_cannot_silently_observe_only_low_words() {
    let module = keel_ir::parse(
        "func @equal(i32) -> i32 cc(c) {
         block0(v0: i32):
             v1 = uext.i64 v0
             v2 = iconst.i64 4294967296
             v3 = icmp.eq v1, v2
             v4 = uext.i32 v3
             return v4
         }",
    )
    .unwrap();
    let diagnostic = compile(&module).unwrap_err();
    assert!(diagnostic.contains("operand i64"), "{diagnostic}");
}

#[test]
fn unsupported_signatures_and_oversized_frames_are_rejected_before_assembly() {
    for declaration in [
        "decl @wide(i64) -> i32 cc(c)",
        "decl @nine(i32, i32, i32, i32, i32, i32, i32, i32, i32) -> i32 cc(c)",
        "decl @floating(f32) -> f32 cc(c)",
    ] {
        let error = compile(&keel_ir::parse(declaration).unwrap()).unwrap_err();
        assert!(error.contains("signature"), "{error}");
    }
    let mut source = String::from("func @large() -> i32 cc(c) {\nblock0:\n");
    for n in 0..127 {
        source.push_str(&format!(" v{n} = iconst.i32 {n}\n"));
    }
    source.push_str(" return v126\n}");
    let error = compile(&keel_ir::parse(&source).unwrap()).unwrap_err();
    assert!(error.contains("exceeds 504 bytes"), "{error}");
}

#[test]
fn hard_float_rejects_wider_types_and_respects_the_last_frame_word() {
    use keel_codegen::thumb::{FloatAbi, compile_with_abi};
    for ty in ["f64", "f32x4"] {
        let module = keel_ir::parse(&format!("decl @wide({ty}) -> {ty} cc(c)")).unwrap();
        let error = compile_with_abi(&module, FloatAbi::Hard).unwrap_err();
        assert!(error.contains("signature"), "{error}");
    }
    let mut source = String::from("func @full(f32) -> f32 cc(c) {\nblock0(v0: f32):\n");
    for n in 1..=126 {
        source.push_str(&format!(" v{n} = fneg v{}\n", n - 1));
        if n >= 125 {
            let module = keel_ir::parse(&format!("{source} return v{n}\n}}")).unwrap();
            let result = compile_with_abi(&module, FloatAbi::Hard);
            if n == 125 {
                let asm = result.unwrap();
                assert!(asm.contains("vldr s0, [sp, #500]"));
                keel_asm::thumb::assemble(&asm).unwrap();
            } else {
                assert!(result.unwrap_err().contains("exceeds 504 bytes"));
            }
        }
    }
}
