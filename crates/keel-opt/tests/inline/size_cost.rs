//! Native Size costs preserve required inlining and removable private bodies.
use super::calls;
use keel_opt::VectorTarget;

const SMALL: &str = "v1 = iconst.i64 1
 v2 = iadd v0,v1
 v3 = xor v2,v1
 return v3";
const MIDDLE: &str = "v1 = iconst.i64 1311768467463790320
 v2 = xor v0,v1
 return v2";
const LARGE: &str = "v1 = iconst.i64 1311768467463790320
 v2 = xor v0,v1
 v3 = iconst.i64 -81985529216486896
 v4 = imul v2,v3
 return v4";

fn source(body: &str) -> String {
    format!(
        "func @helper(i64) -> i64 inlinehint local {{
block0(v0:i64):
 {body}
}}
func @caller(i64) -> i64 {{
block0(v0:i64):
 v1 = call @helper(v0)
 v2 = call @helper(v1)
 return v2
}}"
    )
}

fn optimize(source: &str, target: VectorTarget) -> keel_ir::Module {
    let mut module = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    keel_opt::run_passes_for_target(&mut module, &["inline-size"], target).unwrap();
    keel_ir::verify_module(&module).unwrap();
    module
}

#[test]
fn duplicated_native_helpers_use_target_byte_costs() {
    for (body, arm_calls, x86_calls) in [(SMALL, 0, 0), (MIDDLE, 2, 0), (LARGE, 2, 2)] {
        for (target, expected) in [
            (VectorTarget::Aarch64Neon, arm_calls),
            (VectorTarget::X86Sse2, x86_calls),
            (VectorTarget::Portable, 0),
        ] {
            let module = optimize(&source(body), target);
            assert_eq!(calls(&module, "caller"), expected, "{target:?}: {body}");
        }
    }
}

#[test]
fn native_size_inlines_integer_updates_to_promotable_stack_arguments() {
    let source = r#"
func @update(ptr, i32, i32) -> i32 cc(c) local {
block0(v0:ptr, v1:i32, v2:i32):
 v3 = load.i32 align 4 v0
 v4 = shl v1, v3
 v5 = iadd v3, v2
 store align 4 v5, v0
 v7 = xor v4, v2
 v8 = imul v7, v1
 return v8
}
func @caller(ptr, i32) -> i32 cc(c) {
 ss0 = stack_slot 4, align 4
block0(v0:ptr, v1:i32):
 v2 = stack_addr ss0
 v3 = iconst.i32 1
 store align 4 v3, v2
 v4 = call @update(v2, v1, v3)
 v5 = call @update(v2, v4, v3)
 v6 = call @update(v0, v5, v3)
 return v6
}
"#;
    for target in [VectorTarget::Aarch64Neon, VectorTarget::X86Sse2] {
        let mut module = optimize(source, target);
        assert_eq!(calls(&module, "caller"), 1);
        keel_opt::run_passes_for_target(
            &mut module,
            &["simplify-cfg", "phi-simplify", "stack-promote-size"],
            target,
        )
        .unwrap();
        let caller = module
            .functions
            .iter()
            .find(|f| f.name == "caller")
            .unwrap();
        assert!(!caller.layout_insts().any(|(_, inst)| {
            matches!(
                caller.inst_data(inst),
                keel_ir::InstData::Load { .. } | keel_ir::InstData::Store { .. }
            )
        }));
        keel_ir::verify_module(&module).unwrap();
        let volatile = source.replace("load.i32 align 4", "load.i32 volatile align 4");
        assert_eq!(calls(&optimize(&volatile, target), "caller"), 3);
    }
}

#[test]
fn native_size_keeps_repeated_wrappers_that_pass_a_stack_copy() {
    let source = r#"
decl @write(ptr, ptr, i64) -> i32 cc(c)
func @write_word(ptr, i32) -> i32 cc(c) inlinehint frame_pointer local {
 ss0 = stack_slot 4, align 4
block0(v0:ptr, v1:i32):
 v2 = stack_addr ss0
 store align 4 notrap v1, v2
 v3 = iconst.i64 4
 v4 = call @write(v0, v2, v3)
 return v4
}
func @caller(ptr, i32) -> i32 cc(c) {
block0(v0:ptr,v1:i32):
 v2 = call @write_word(v0, v1)
 v3 = call @write_word(v0, v2)
 v4 = call @write_word(v0, v3)
 return v4
}
"#;
    for target in [VectorTarget::Aarch64Neon, VectorTarget::X86Sse2] {
        assert_eq!(calls(&optimize(source, target), "caller"), 3);
        let mandatory = source.replace("inlinehint", "alwaysinline");
        let caller = optimize(&mandatory, target)
            .functions
            .into_iter()
            .find(|f| f.name == "caller")
            .unwrap();
        let names: Vec<_> = caller
            .layout_insts()
            .filter_map(|(_, inst)| match caller.inst_data(inst) {
                keel_ir::InstData::Call { func, .. } => Some(caller.callee(*func).name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(names, ["write"; 3]);
    }

    // A hot wrapper must not look single-use when its reference count exceeds u8.
    let mut many = source.to_owned();
    many.push_str("func @more(ptr, i32) -> i32 cc(c) {\nblock0(v0:ptr, v1:i32):\n");
    for i in 2..=255 {
        many.push_str(&format!(" v{i} = call @write_word(v0, v1)\n"));
    }
    many.push_str(" return v255\n}");
    let module = optimize(&many, VectorTarget::Aarch64Neon);
    assert_eq!(module.to_string().matches("call @write_word(").count(), 257);
}

#[test]
fn arm_size_admits_short_predicates_and_two_word_result_leaves() {
    let predicate = r#"
func @test_tag(i64, i64) -> i32 cc(c) inlinehint local {
block0(v0: i64, v1: i64):
 v2 = trunc.i32 v1
 v3 = iconst.i32 6
 v4 = icmp.eq v2, v3
 v5 = uext.i32 v4
 return v5
}
func @caller(i64, i64) -> i32 cc(c) {
block0(v0: i64, v1: i64):
 v2 = call @test_tag(v0, v1)
 v3 = call @test_tag(v1, v0)
 v4 = xor v2, v3
 return v4
}
"#;
    let sret = r#"
func @make(ptr sret {i64,i64}, f64) cc(c) inlinehint local {
block0(v0: ptr, v1: f64):
 v2 = iconst.i64 8
 v3 = iconst.i64 7
 v4 = bitcast.i64 v1
 store trap_ub v4, v0
 v5 = ptradd v0, v2
 store trap_ub v3, v5
 return
}
func @caller(ptr, ptr, f64) cc(c) {
block0(v0: ptr, v1: ptr, v2: f64):
 call @make(v0, v2)
 call @make(v1, v2)
 return
}
"#;
    let target = VectorTarget::Aarch64Neon;
    assert_eq!(calls(&optimize(predicate, target), "caller"), 0);
    assert_eq!(calls(&optimize(sret, target), "caller"), 0);
    let large = sret.replace("{i64,i64}", "{i64,i64,i64}");
    assert_eq!(calls(&optimize(&large, target), "caller"), 2);
}

#[test]
fn x86_size_inlines_repeated_private_scalar_accesses_without_a_hint() {
    let source = r#"
func @read(ptr) -> i16 uext local {
block0(v0:ptr):
 v1 = load.i16 trap_ub v0
 return v1
}
func @write(ptr, i16 uext) local {
block0(v0:ptr,v1:i16):
 store trap_ub v1,v0
 return
}
func @caller(ptr,ptr) -> i16 {
block0(v0:ptr,v1:ptr):
 v2 = call @read(v0)
 v3 = call @read(v1)
 v4 = xor v2,v3
 call @write(v0,v4)
 call @write(v1,v4)
 return v4
}
"#;
    let module = optimize(source, VectorTarget::X86Sse2);
    assert_eq!(calls(&module, "caller"), 0, "{module}");
    let volatile = source.replace("trap_ub", "volatile");
    let module = optimize(&volatile, VectorTarget::X86Sse2);
    assert_eq!(calls(&module, "caller"), 4, "{module}");
}

#[test]
fn required_and_flatten_inlining_bypass_native_byte_costs() {
    let ordinary = source(LARGE);
    for source in [
        ordinary.replace("inlinehint local", "alwaysinline local"),
        ordinary.replace(
            "func @caller(i64) -> i64 {",
            "func @caller(i64) -> i64 flatten {",
        ),
    ] {
        for target in [VectorTarget::Aarch64Neon, VectorTarget::X86Sse2] {
            let module = optimize(&source, target);
            assert_eq!(calls(&module, "caller"), 0, "{target:?}: {source}");
        }
    }
}

#[test]
fn a_single_use_needs_no_byte_allowance_only_when_its_body_can_disappear() {
    let single = source(LARGE).replace(" v2 = call @helper(v1)\n return v2", " return v1");
    let addressed = format!("{single}\ndata @held = align 8 {{ ptr @helper }}");
    for target in [VectorTarget::Aarch64Neon, VectorTarget::X86Sse2] {
        assert_eq!(calls(&optimize(&single, target), "caller"), 0, "{target:?}");
        assert_eq!(
            calls(&optimize(&addressed, target), "caller"),
            1,
            "{target:?}"
        );
    }
}

#[test]
fn removable_native_helpers_get_a_larger_instruction_budget() {
    use std::fmt::Write;

    for (operations, x86_calls, arm_calls) in [(140, 0, 0), (300, 1, 0), (512, 1, 1)] {
        let mut body = String::new();
        for index in 1..=operations {
            writeln!(body, " v{index} = iadd v{},v0", index - 1).unwrap();
        }
        write!(body, " return v{operations}").unwrap();
        let repeated = source(&body);
        let single = repeated.replace(" v2 = call @helper(v1)\n return v2", " return v1");
        let addressed = format!("{single}\ndata @held = align 8 {{ ptr @helper }}");
        for (target, expected) in [
            (VectorTarget::X86Sse2, x86_calls),
            (VectorTarget::Aarch64Neon, arm_calls),
            (VectorTarget::Portable, 1),
        ] {
            let module = optimize(&single, target);
            assert_eq!(
                calls(&module, "caller"),
                expected,
                "{target:?}, {operations}"
            );
            assert_eq!(
                calls(&optimize(&addressed, target), "caller"),
                1,
                "{target:?}"
            );
            assert_eq!(
                calls(&optimize(&repeated, target), "caller"),
                2,
                "{target:?}"
            );
        }
    }
}

#[test]
fn large_dispatch_keeps_the_ordinary_size_budget() {
    use std::fmt::Write;

    let cases = (1..=64)
        .map(|index| format!("{index}: block{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut caller = format!(
        "func @caller(i64) -> i64 {{\nblock0(v0:i64):\n v1 = call @helper(v0)\n switch v0, block65, [{cases}]\n"
    );
    for index in 1..=65 {
        writeln!(caller, "block{index}:\n return v1").unwrap();
    }
    caller.push('}');

    let mut wide = String::new();
    for index in 1..=140 {
        writeln!(wide, " v{index} = iadd v{},v0", index - 1).unwrap();
    }
    wide.push_str(" return v140");
    for (body, expected) in [(SMALL, 0), (wide.as_str(), 1)] {
        let fixture = source(body);
        let (helper, _) = fixture.split_once("func @caller").unwrap();
        let text = format!("{helper}{caller}");
        for target in [VectorTarget::X86Sse2, VectorTarget::Aarch64Neon] {
            assert_eq!(
                calls(&optimize(&text, target), "caller"),
                expected,
                "{target:?}"
            );
        }
    }
}

#[test]
fn size_inlines_small_framed_call_forwarders() {
    use keel_ir::InstData;

    let source = r#"
data @state = align 8 { zero 8 }
decl @update(ptr, i32, i32) -> i32 cc(c)
func @forward(i32) -> i32 cc(c) frame_pointer no_sibling_calls no_semantic_interposition {
block0(v0: i32):
    v1 = symbol_addr @state
    v2 = iconst.i32 0
    v3 = call @update(v1, v0, v2)
    return v3
}
func @caller(i32) -> i32 cc(c) frame_pointer {
block0(v0: i32):
    v1 = call @forward(v0)
    return v1
}
"#;
    let cases = [
        (source.to_owned(), VectorTarget::X86Sse2, "update"),
        (source.to_owned(), VectorTarget::Aarch64Neon, "forward"),
        (
            source.replace("no_semantic_interposition", ""),
            VectorTarget::X86Sse2,
            "forward",
        ),
        (
            source.replace("no_sibling_calls", ""),
            VectorTarget::X86Sse2,
            "forward",
        ),
        (
            source.replace("    return v3", "    store v2, v1\n    return v3"),
            VectorTarget::X86Sse2,
            "forward",
        ),
    ];
    for (source, target, expected) in cases {
        let module = optimize(&source, target);
        let caller = module
            .functions
            .iter()
            .find(|f| f.name == "caller")
            .unwrap();
        let callees: Vec<_> = caller
            .layout_insts()
            .filter_map(|(_, i)| match caller.inst_data(i) {
                InstData::Call { func, .. } => Some(caller.callee(*func).name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(callees, [expected], "{target:?}: {source}");
    }
}

#[test]
fn size_inlines_framed_word_result_forwarders() {
    let source = r#"
decl @read_word(ptr sret [1 x i64], i32, i32) cc(c)
func @forward(ptr sret [1 x i64], i32) cc(c) frame_pointer no_sibling_calls no_semantic_interposition {
    ss0 = stack_slot 8, align 8
block0(v0: ptr, v1: i32):
    v2 = stack_addr ss0
    intrinsic lifetime_start(v2)
    v3 = iconst.i32 16
    call @read_word(v2, v1, v3)
    v4 = load.i64 align 8 notrap v2
    store v4, v0
    return
}
func @caller(ptr sret [1 x i64], i32) cc(c) frame_pointer {
block0(v0: ptr, v1: i32):
    call @forward(v0, v1)
    return
}
"#;
    for (text, target, expected) in [
        (source.to_owned(), VectorTarget::X86Sse2, "read_word"),
        (source.to_owned(), VectorTarget::Aarch64Neon, "forward"),
        (
            source.replace("load.i64 align", "load.i64 volatile align"),
            VectorTarget::X86Sse2,
            "forward",
        ),
    ] {
        let module = optimize(&text, target);
        let caller = module
            .functions
            .iter()
            .find(|f| f.name == "caller")
            .unwrap();
        let callee = caller
            .layout_insts()
            .find_map(|(_, i)| match caller.inst_data(i) {
                keel_ir::InstData::Call { func, .. } => Some(caller.callee(*func).name.as_str()),
                _ => None,
            });
        assert_eq!(callee, Some(expected), "{text}");
    }
}

#[test]
fn late_size_inlining_only_revisits_non_cold_framed_x86_callers() {
    for (target, attributes, expected) in [
        (VectorTarget::X86Sse2, "frame_pointer ", 0),
        (VectorTarget::X86Sse2, "", 2),
        (VectorTarget::X86Sse2, "frame_pointer cold ", 2),
        (VectorTarget::Aarch64Neon, "frame_pointer ", 2),
    ] {
        let source = source(LARGE)
            .replace("inlinehint local", "inlinehint frame_pointer local")
            .replace(
                "func @caller(i64) -> i64 {",
                &format!("func @caller(i64) -> i64 {attributes}{{"),
            );
        let mut module = keel_ir::parse(&source).unwrap();
        keel_opt::run_passes_for_target(&mut module, &["inline-size-framed"], target).unwrap();
        keel_ir::verify_module(&module).unwrap();
        assert_eq!(calls(&module, "caller"), expected, "{target:?}: {source}");
    }
}

#[test]
fn late_size_cleanup_keeps_foldable_addresses_local_after_value_numbering() {
    use keel_ir::InstData;

    let mut module = keel_ir::parse(
        r#"
func @helper(i64) -> i64 local {
block0(v0: i64):
 v1 = iconst.i64 1
 v2 = iadd v0, v1
 return v2
}
func @caller(ptr, i64) -> i64 frame_pointer {
block0(v0: ptr, v1: i64):
 v2 = iconst.i64 24
 v3 = ptradd v0, v2
 v4 = load.i64 v3
 v5 = call @helper(v4)
 brif v1, block1, block2
block1:
 v6 = iconst.i64 24
 v7 = ptradd v0, v6
 store v5, v7
 return v5
block2:
 return v4
}
"#,
    )
    .unwrap();
    keel_opt::run_passes_for_target(&mut module, &["inline-size-framed"], VectorTarget::X86Sse2)
        .unwrap();
    keel_ir::verify_module(&module).unwrap();
    assert_eq!(calls(&module, "caller"), 0);
    let caller = module
        .functions
        .iter()
        .find(|f| f.name == "caller")
        .unwrap();
    let addresses: Vec<_> = caller
        .layout_insts()
        .filter_map(|(_, inst)| match *caller.inst_data(inst) {
            InstData::Load { addr, .. } | InstData::Store { addr, .. } => {
                Some(caller.resolve(addr))
            }
            _ => None,
        })
        .collect();
    let [load, store] = addresses.as_slice() else {
        panic!("expected one load and one store: {caller}");
    };
    assert_ne!(load, store, "{caller}");
}

#[test]
fn framed_x86_size_readonly_cost_ignores_unused_stack_declarations() {
    let source = r#"
func @get(ptr) -> ptr frame_pointer local {
 ss0 = stack_slot 8, align 8
block0(v0: ptr):
 v1 = load.ptr v0
 return v1
}
func @caller(ptr) -> ptr {
block0(v0: ptr):
 v1 = call @get(v0)
 v2 = call @get(v1)
 return v2
}
"#;
    assert_eq!(calls(&optimize(source, VectorTarget::X86Sse2), "caller"), 0);
    assert_eq!(
        calls(&optimize(source, VectorTarget::Aarch64Neon), "caller"),
        2
    );
}
