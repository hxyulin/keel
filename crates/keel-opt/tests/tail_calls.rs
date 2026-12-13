#[path = "tail_calls/internal_fast_calls.rs"]
mod internal_fast_calls;

use keel_ir::{parse, verify_module};

fn optimize(source: &str) -> String {
    let mut module = parse(source).unwrap();
    verify_module(&module).unwrap();
    keel_opt::run_passes(&mut module, &["tail-calls"]).unwrap();
    verify_module(&module).unwrap();
    let result = module.to_string();
    keel_opt::run_passes(&mut module, &["tail-calls"]).unwrap();
    assert_eq!(
        module.to_string(),
        result,
        "tail recognition must be idempotent"
    );
    result
}

const LEAF: &str = "func @leaf(i64) -> i64 noinline local {
block0(v0: i64):
 v1 = iconst.i64 1
 v2 = iadd v0, v1
 return v2
}";

#[test]
fn recognizes_local_scalar_forwarding_and_transitive_calls() {
    let source = format!(
        "{LEAF}
func @middle(i64) -> i64 noinline local {{
block0(v0: i64):
 v1 = call @leaf(v0)
 return v1
}}
func @entry(i64) -> i64 {{
block0(v0: i64):
 v1 = call @middle(v0)
 return v1
}}"
    );
    let result = optimize(&source);
    assert!(result.contains("return_call @leaf(v0)"));
    assert!(result.contains("return_call @middle(v0)"));
}

#[test]
fn recognizes_recursive_scalar_tail() {
    let source = "func @recur(i64) -> i64 local {
block0(v0: i64):
 v1 = iconst.i64 0
 v2 = icmp.eq v0, v1
 brif v2, block1, block2
block1:
 return v0
block2:
 v3 = iconst.i64 1
 v4 = isub v0, v3
 v5 = call @recur(v4)
 return v5
}";
    assert!(optimize(source).contains("return_call @recur(v4)"));
    let mut module = parse(&source.replace(" local", " noinline used local")).unwrap();
    keel_opt::optimize_with_tier(&mut module, keel_opt::OptimizationTier::Full).unwrap();
    verify_module(&module).unwrap();
    assert!(module.to_string().contains("return_call @recur"));
}

#[test]
fn frame_free_callers_branch_to_public_weak_and_unknown_callees() {
    let wrapper = "func @entry(i64) -> i64 {
block0(v0: i64):
 v1 = call @leaf(v0)
 return v1
}";
    for source in [
        format!("{}\n{wrapper}", LEAF.replace(" local", "")),
        format!("{}\n{wrapper}", LEAF.replace(" local", " weak")),
        format!("decl @leaf(i64) -> i64\n{wrapper}"),
        format!("decl @leaf(ptr) -> ptr\n{}", wrapper.replace("i64", "ptr")),
    ] {
        assert!(
            optimize(&source).contains("return_call @leaf(v0)"),
            "{source}"
        );
    }
}

#[test]
fn rejects_post_call_work_frame_addresses_setjmp_and_stack_arguments() {
    let unknown = "decl @leaf(ptr) -> ptr\n";
    for source in [
        format!(
            "{LEAF}\nfunc @entry(i64) -> i64 {{\nblock0(v0: i64):\n v1 = call @leaf(v0)\n v2 = iadd v1, v0\n return v2\n}}"
        ),
        // Any frame address in the caller keeps the frame alive, even one
        // that is not an argument.
        format!(
            "{unknown}func @entry(ptr) -> ptr {{\n ss0 = stack_slot 8, align 8\nblock0(v0: ptr):\n v1 = stack_addr ss0\n v2 = iconst.i64 0\n store v2, v1\n v3 = call @leaf(v0)\n return v3\n}}"
        ),
        format!(
            "{unknown}func @entry(ptr) -> ptr {{\nblock0(v0: ptr):\n v1 = intrinsic frame_address()\n v2 = call @leaf(v1)\n return v2\n}}"
        ),
        format!(
            "{unknown}decl @setjmp(ptr) -> i32 returns_twice\nfunc @entry(ptr) -> ptr {{\nblock0(v0: ptr):\n v1 = call @setjmp(v0)\n v2 = call @leaf(v0)\n return v2\n}}"
        ),
        // The struct-return and by-value conventions are frame contracts.
        format!(
            "{unknown}func @entry(ptr sret {{i64, i64}}) {{\nblock0(v0: ptr):\n v1 = call @leaf(v0)\n return\n}}"
        )
        .replace("decl @leaf(ptr) -> ptr", "decl @leaf(ptr)")
        .replace(" v1 = call @leaf(v0)", " call @leaf(v0)"),
        format!(
            "{unknown}func @entry(ptr byval {{i64, i64}}) -> ptr {{\nblock0(v0: ptr):\n v1 = call @leaf(v0)\n return v1\n}}"
        ),
        // A seventh argument could need the stack.
        "decl @wide(i64,i64,i64,i64,i64,i64,i64) -> i64\nfunc @entry(i64) -> i64 {\nblock0(v0: i64):\n v1 = call @wide(v0,v0,v0,v0,v0,v0,v0)\n return v1\n}".into(),
    ] {
        assert!(!optimize(&source).contains("return_call"), "{source}");
    }
}

#[test]
fn rejects_hidden_frame_observer_and_propagates_through_a_cycle() {
    let source = "func @observer(i64) -> i64 local {
block0(v0: i64):
 v1 = intrinsic frame_address()
 v2 = ptrtoint.i64 v1
 return v2
}
func @a(i64) -> i64 local {
 ss0 = stack_slot 8, align 8
block0(v0: i64):
 v3 = stack_addr ss0
 store v0, v3
 v1 = call @observer(v0)
 v2 = call @b(v1)
 return v2
}
func @b(i64) -> i64 local {
 ss0 = stack_slot 8, align 8
block0(v0: i64):
 v2 = stack_addr ss0
 store v0, v2
 v1 = call @a(v0)
 return v1
}";
    assert!(!optimize(source).contains("return_call"));
}

#[test]
fn rejects_pointer_lifetimes_dynamic_stack_assembly_and_wide_signatures() {
    for source in [
        "func @leaf(ptr) -> ptr local {\nblock0(v0: ptr):\n return v0\n}\nfunc @entry(ptr) -> ptr {\n ss0 = stack_slot 8, align 8\nblock0(v0: ptr):\n v2 = stack_addr ss0\n v1 = call @leaf(v2)\n return v1\n}".into(),
        format!("{LEAF}\nfunc @entry(i64) -> i64 {{\nblock0(v0: i64):\n asm \"nop\", \"\"()\n v1 = call @leaf(v0)\n return v1\n}}"),
        format!("{LEAF}\nfunc @entry(i64) -> i64 {{\nblock0(v0: i64):\n v1 = intrinsic stack_save()\n v2 = call @leaf(v0)\n return v2\n}}"),
        "func @wide(i64,i64,i64,i64,i64,i64,i64) -> i64 local {\nblock0(v0:i64,v1:i64,v2:i64,v3:i64,v4:i64,v5:i64,v6:i64):\n v7 = call @wide(v0,v1,v2,v3,v4,v5,v6)\n return v7\n}".into(),
    ] {
        assert!(!optimize(&source).contains("return_call"), "{source}");
    }
}

#[test]
fn release_tiers_recognize_after_signature_finalization() {
    for (tier, name) in [
        (keel_opt::OptimizationTier::Balanced, "tail-calls"),
        (keel_opt::OptimizationTier::Size, "tail-calls-size"),
        (keel_opt::OptimizationTier::Full, "tail-calls"),
    ] {
        let pipeline = tier.pipeline();
        let finalize = pipeline
            .iter()
            .rposition(|&pass| pass == "internal-fast-calls")
            .unwrap();
        let tail = pipeline.iter().rposition(|&pass| pass == name).unwrap();
        assert_eq!(tail, finalize + 1);
    }
}

#[test]
fn converts_implicit_fma_helpers_but_rejects_mismatched_return_extensions() {
    let source = "func @fused(f64) -> f64 local {
block0(v0:f64):
 v1 = fma v0, v0, v0
 return v1
}
func @wrapper(f64) -> f64 {
block0(v0:f64):
 v1 = call @fused(v0)
 return v1
}";
    // The helper may become a libm call, but `wrapper` has no frame
    // addresses, so it still branches to it.
    assert!(optimize(source).contains("return_call @fused(v0)"));
    let source = "func @leaf(i8) -> i8 sext local {
block0(v0:i8):
 return v0
}
func @wrapper(i8) -> i8 {
block0(v0:i8):
 v1 = call @leaf(v0)
 return v1
}";
    assert!(!optimize(source).contains("return_call"));
}

#[test]
fn recognizes_void_and_mixed_six_register_boundaries() {
    let source = "func @leaf() noinline local {
block0:
 return
}
func @entry() {
block0:
 call @leaf()
 return
}";
    assert!(optimize(source).contains("return_call @leaf()"));
    let source = "func @leaf(i8 sext, f32, i32, f64, i64, i16 uext) -> f64 local {
block0(v0:i8,v1:f32,v2:i32,v3:f64,v4:i64,v5:i16):
 return v3
}
func @entry(i8 sext, f32, i32, f64, i64, i16 uext) -> f64 {
block0(v0:i8,v1:f32,v2:i32,v3:f64,v4:i64,v5:i16):
 v6 = call @leaf(v0,v1,v2,v3,v4,v5)
 return v6
}";
    assert!(optimize(source).contains("return_call @leaf"));
}

#[test]
fn recognizes_different_scalar_argument_lists_and_private_fast_transport() {
    let source = "func @mix(i64,i64) -> i64 noinline local {
block0(v0:i64,v1:i64):
 v2=xor v0,v1
 return v2
}
func @entry(i64) -> i64 {
block0(v0:i64):
 v1=iconst.i64 7
 v2=call @mix(v0,v1)
 return v2
}";
    assert!(optimize(source).contains("return_call @mix(v0, v1)"));
    let mut module = parse(source).unwrap();
    keel_opt::run_passes(&mut module, &["internal-fast-calls", "tail-calls"]).unwrap();
    verify_module(&module).unwrap();
    assert_eq!(module.functions[0].sig.cc, keel_ir::CallConv::Fast);
    assert_eq!(module.functions[1].sig.cc, keel_ir::CallConv::C);
    assert!(module.functions[1].to_string().contains("return_call @mix"));
    let original = parse(source).unwrap();
    for x in [0, 1, 7, i64::MAX as u64, i64::MIN as u64, u64::MAX] {
        let args = [keel_ir_interp::Val::int(keel_ir::Type::I64, x as i128)];
        assert_eq!(
            keel_ir_interp::Interpreter::new(&original).call("entry", &args),
            keel_ir_interp::Interpreter::new(&module).call("entry", &args)
        );
    }
}

#[test]
fn changed_argument_lists_still_require_matching_result_extensions() {
    let source = "func @leaf(i64,i8) -> i8 sext noinline local {
block0(v0:i64,v1:i8):
 return v1
}
func @entry(i8) -> i8 {
block0(v0:i8):
 v1=iconst.i64 7
 v2=call @leaf(v1,v0)
 return v2
}";
    assert!(!optimize(source).contains("return_call"));
}

#[test]
fn size_keeps_x86_epilogues_shared() {
    let source = "decl @leaf(i64) -> i64
func @entry(i64) -> i64 {
block0(v0: i64):
 v1 = call @leaf(v0)
 return v1
}";
    for (target, expected) in [
        (keel_opt::VectorTarget::Aarch64Neon, true),
        (keel_opt::VectorTarget::X86Sse2, false),
    ] {
        let mut module = parse(source).unwrap();
        keel_opt::run_passes_for_target(&mut module, &["tail-calls-size"], target).unwrap();
        assert_eq!(
            module.to_string().contains("return_call @leaf"),
            expected,
            "{target:?}"
        );
    }
}

#[test]
fn rejects_aggregate_va_arg_frame_homes_and_x86_vector_abi_mismatch() {
    let va_arg_caller = "decl @sink(ptr) -> i64
func @entry(ptr) -> i64 {
 ss0 = stack_slot 16, align 8
block0(v0: ptr):
 v1 = va_arg_aggregate [2 x i64], v0, ss0
 v2 = call @sink(v1)
 return v2
}";
    assert!(!optimize(va_arg_caller).contains("return_call"));

    let vec_abi_caller = "decl @sink(i64) -> i64
func @entry(i64) -> i64 x86_vector_abi(gnu) {
block0(v0: i64):
 v1 = call @sink(v0)
 return v1
}";
    assert!(!optimize(vec_abi_caller).contains("return_call"));
}
