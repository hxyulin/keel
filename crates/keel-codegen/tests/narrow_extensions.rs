//! Definition-sensitive upper-bit checks, plus native spill/call correctness.
use keel_codegen::{CodegenPipeline, Pools, SelectionTier, Target, regalloc::AllocationTier};

fn allocators() -> Vec<AllocationTier> {
    #[allow(unused_mut)]
    let mut tiers = vec![AllocationTier::Fast, AllocationTier::Full];
    #[cfg(feature = "experimental-regalloc")]
    tiers.extend([AllocationTier::Local, AllocationTier::Split]);
    tiers
}

fn assembly(
    source: &str,
    target: Target,
    selector: SelectionTier,
    allocator: AllocationTier,
    tiny: bool,
) -> String {
    let module = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let pipeline = CodegenPipeline {
        selector: &selector,
        allocator: &allocator,
    };
    match target {
        keel_ir::Target::Thumbv7emNoneEabi | keel_ir::Target::Wasm32UnknownUnknown => {
            panic!("native-only test target")
        }
        Target::X86_64LinuxGnu => {
            let pools = if tiny {
                Pools {
                    caller_saved: &[6],
                    callee_saved: &[3],
                    float_caller_saved: &[8],
                    float_callee_saved: &[],
                }
            } else {
                keel_codegen::x86_64::REGISTERS
            };
            keel_codegen::x86_64::compile_with_pipeline(&module, &pools, &pipeline).unwrap()
        }
        Target::Aarch64AppleDarwin | Target::Aarch64LinuxGnu => {
            let pools = if tiny {
                Pools {
                    caller_saved: &[9],
                    callee_saved: &[19],
                    float_caller_saved: &[19],
                    float_callee_saved: &[8],
                }
            } else {
                keel_codegen::aarch64::REGISTERS
            };
            if target == Target::Aarch64LinuxGnu {
                keel_codegen::Request::new(keel_codegen::Target::Aarch64LinuxGnu, pipeline)
                    .pools(&pools)
                    .text(&module)
                    .unwrap()
            } else {
                keel_codegen::aarch64::compile_with_pipeline(&module, &pools, &pipeline).unwrap()
            }
        }
    }
}

fn extensions(output: &str, target: Target) -> usize {
    output
        .lines()
        .filter(|line| match target {
            keel_ir::Target::Thumbv7emNoneEabi | keel_ir::Target::Wasm32UnknownUnknown => {
                panic!("native-only test target")
            }
            Target::X86_64LinuxGnu => line.trim_start().starts_with("movzx\t"),
            Target::Aarch64AppleDarwin | Target::Aarch64LinuxGnu => ["uxtb\t", "uxth\t"]
                .iter()
                .any(|op| line.trim_start().starts_with(op)),
        })
        .count()
}

#[test]
fn materialized_loads_need_no_second_extension() {
    for target in Target::NATIVE {
        for allocator in allocators() {
            for selector in [SelectionTier::Baseline, SelectionTier::Full] {
                for ty in ["i8", "i16"] {
                    // The second use keeps the narrow source alive, exercising
                    // a distinct destination as well as coalesced conversions.
                    let source = format!(
                        "func @f(ptr) -> i64 {{
block0(v0: ptr):
\n v1 = load.{ty} v0
\n v2 = uext.i64 v1
\n v3 = uext.i64 v1
\n v4 = iadd v2, v3
\n return v4
}}"
                    );
                    for tiny in [false, true] {
                        let output = assembly(&source, target, selector, allocator, tiny);
                        let expected = usize::from(target == Target::X86_64LinuxGnu);
                        assert_eq!(
                            extensions(&output, target),
                            expected,
                            "{target:?} {allocator:?} {selector:?}: {output}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn x86_reuses_wide_load_conversions_across_a_call() {
    let src = "decl @consume(i64, i64)
func @f(ptr, ptr) -> i64 {
entry(v0: ptr, v1: ptr):
 v2 = load.i8 v0
 v3 = load.ptr v1
 v4 = uext.i64 v2
 v5 = ptrtoint.i64 v3
 call @consume(v4, v5)
 jump use
use:
 v6 = uext.i32 v2
 v7 = ptrtoint.i64 v3
 v8 = uext.i64 v6
 v9 = iadd v7, v8
 v10 = iadd v9, v4
 return v10
}";
    let compile = |src: &str| {
        assembly(
            src,
            Target::X86_64LinuxGnu,
            SelectionTier::Full,
            AllocationTier::Bounded,
            false,
        )
    };
    let text = compile(src);
    assert_eq!(text.matches("= ptrtoint.i64").count(), 1, "{text}");
    assert!(text.contains("= trunc.i32 v4"), "{text}");
    assert!(
        text.find("= uext.i64 v2").unwrap() < text.find("= load.ptr").unwrap(),
        "{text}"
    );

    let single = compile(&src.replace("iadd v9, v4", "iadd v9, v8"));
    assert!(single.contains("= uext.i32 v2"), "{single}");

    // The sign bit of the byte matters to a signed conversion.
    let signed = compile(&src.replace("uext.i32 v2", "sext.i32 v2"));
    assert!(signed.contains("= sext.i32 v2"), "{signed}");
}

#[test]
fn unknown_upper_bits_and_truncations_still_extend() {
    let sources = [
        "func @f(i8) -> i64 {\nblock0(v0: i8):\n v1 = uext.i64 v0\n return v1\n}",
        "func @f(i8, i8) -> i64 {\nblock0(v0: i8, v1: i8):\n v2 = iadd v0, v1\n v3 = uext.i64 v2\n return v3\n}",
        "func @f(ptr) -> i64 {\nblock0(v0: ptr):\n v1 = load.i8 v0\n jump block1(v1)\n block1(v2: i8):\n v3 = uext.i64 v2\n return v3\n}",
        "decl @external() -> i8\nfunc @f() -> i64 {\nblock0:\n v0 = call @external()\n v1 = uext.i64 v0\n return v1\n}",
        "func @f(ptr) -> i64 {\nblock0(v0: ptr):\n v1 = load.i16 v0\n v2 = trunc.i8 v1\n v3 = uext.i64 v2\n return v3\n}",
        "func @f(ptr) -> i64 {\nblock0(v0: ptr):\n v1 = atomic_load.i8 seq_cst v0\n v2 = uext.i64 v1\n return v2\n}",
    ];
    for target in Target::NATIVE {
        for allocator in allocators() {
            for selector in [SelectionTier::Baseline, SelectionTier::Full] {
                for (i, source) in sources.iter().enumerate() {
                    let output = assembly(source, target, selector, allocator, false);
                    // Late cleanup at Full sees the atomic load's clean upper
                    // bits and shortens its extension to a 32-bit move.
                    let atomic_cleaned = i == 5 && selector == SelectionTier::Full;
                    let expected = if target == Target::X86_64LinuxGnu
                        && [2, 4, 5].contains(&i)
                        && !atomic_cleaned
                    {
                        2
                    } else {
                        1
                    };
                    assert_eq!(extensions(&output, target), expected, "{i}: {output}");
                }
            }
        }
    }
}

#[test]
fn cset_is_clean_but_setcc_is_not() {
    let source = "func @f(i64, i64) -> i64 {\nblock0(v0: i64, v1: i64):\n v2 = icmp.ult v0, v1\n v3 = uext.i64 v2\n return v3\n}";
    for target in Target::NATIVE {
        for allocator in allocators() {
            for selector in [SelectionTier::Baseline, SelectionTier::Full] {
                let output = assembly(source, target, selector, allocator, false);
                assert_eq!(
                    extensions(&output, target),
                    usize::from(target == Target::X86_64LinuxGnu),
                    "{output}"
                );
            }
        }
    }
}

#[test]
fn arm_word_arithmetic_is_clean_but_arguments_are_not() {
    for op in ["iadd", "isub", "imul", "shl", "ushr", "sshr"] {
        let source = format!(
            "func @f(i32, i32) -> i64 {{\nblock0(v0: i32, v1: i32):\n v2 = {op} v0, v1\n v3 = uext.i64 v2\n return v3\n}}"
        );
        for (source, expected) in [
            (source.clone(), 0),
            (source.replace("uext.i64 v2", "uext.i64 v0"), 1),
        ] {
            let output = assembly(
                &source,
                Target::Aarch64AppleDarwin,
                SelectionTier::Full,
                AllocationTier::Full,
                false,
            );
            assert_eq!(output.matches("\tmov\tw").count(), expected, "{output}");
        }
    }
}

#[test]
fn unsigned_narrow_compare_reuses_clean_loads_on_arm() {
    for ty in ["i8", "i16"] {
        let source = format!(
            "func @f(ptr, ptr) -> i64 {{\nblock0(v0: ptr, v1: ptr):\n v2 = load.{ty} v0\n v3 = load.{ty} v1\n v4 = icmp.ult v2, v3\n v5 = uext.i64 v4\n return v5\n}}"
        );
        for allocator in allocators() {
            for selector in [SelectionTier::Baseline, SelectionTier::Full] {
                let output = assembly(
                    &source,
                    Target::Aarch64AppleDarwin,
                    selector,
                    allocator,
                    false,
                );
                assert_eq!(
                    extensions(&output, Target::Aarch64AppleDarwin),
                    0,
                    "{output}"
                );
                let signed = source.replace("icmp.ult", "icmp.slt");
                let output = assembly(
                    &signed,
                    Target::Aarch64AppleDarwin,
                    selector,
                    allocator,
                    false,
                );
                assert!(
                    output.contains(if ty == "i8" { "sxtb\t" } else { "sxth\t" }),
                    "{output}"
                );
            }
        }
    }
}

#[test]
fn aliases_follow_the_resolved_definition_including_block_arguments() {
    use keel_ir::{EntityRef, Value};
    let source = "func @f(ptr, i8) -> i64 {\nblock0(v0: ptr, v1: i8):\n v2 = load.i8 v0\n v3 = uext.i64 v2\n return v3\n}";
    for clean in [false, true] {
        let source = if clean {
            source.replace("uext.i64 v2", "uext.i64 v1")
        } else {
            source.to_string()
        };
        let mut module = keel_ir::parse(&source).unwrap();
        let func = &mut module.functions[0];
        if clean {
            // Chain an otherwise unused parameter through a load definition.
            func.replace_all_uses(Value::new(1), Value::new(2));
        } else {
            // A load result aliased to an argument must lose its proof.
            func.replace_all_uses(Value::new(2), Value::new(1));
        }
        keel_ir::verify_module(&module).unwrap();
        for target in Target::NATIVE {
            for allocator in allocators() {
                let output = keel_codegen::compile_with_pipeline(
                    &module,
                    target,
                    &CodegenPipeline {
                        selector: &SelectionTier::Full,
                        allocator: &allocator,
                    },
                )
                .unwrap();
                let expected = usize::from(target == Target::X86_64LinuxGnu) + usize::from(!clean);
                assert_eq!(
                    extensions(&output, target),
                    expected,
                    "clean={clean}: {output}"
                );
            }
        }
    }
}

#[test]
fn distinct_conversion_destination_still_copies_the_value() {
    use keel_codegen::regalloc::{Allocation, AllocationInput, Loc, RegisterAllocator};
    struct Distinct;
    impl RegisterAllocator for Distinct {
        fn name(&self) -> &'static str {
            "distinct-test-registers"
        }
        fn allocate(&self, input: &AllocationInput<'_>) -> Allocation {
            let mut alloc = AllocationTier::Full.allocate(input);
            for (i, loc) in alloc.locs[0].iter_mut().enumerate() {
                *loc = Some(Loc::Reg(input.pools.caller_saved[i]));
            }
            alloc
        }
    }
    let module = keel_ir::parse("func @f(ptr) -> i64 {\nblock0(v0: ptr):\n v1 = load.i8 v0\n v2 = uext.i64 v1\n return v2\n}").unwrap();
    keel_ir::verify_module(&module).unwrap();
    for target in Target::NATIVE {
        let output = keel_codegen::compile_with_pipeline(
            &module,
            target,
            &CodegenPipeline {
                selector: &SelectionTier::Baseline,
                allocator: &Distinct,
            },
        )
        .unwrap();
        // The forced source/destination are rdi/r8 on x86 and w10/w11 on ARM.
        let copy = match target {
            keel_ir::Target::Thumbv7emNoneEabi | keel_ir::Target::Wasm32UnknownUnknown => {
                panic!("native-only test target")
            }
            Target::X86_64LinuxGnu => "mov\tr8d, edi",
            Target::Aarch64AppleDarwin | Target::Aarch64LinuxGnu => "mov\tw11, w10",
        };
        assert!(output.contains(copy), "{output}");
        assert_eq!(
            extensions(&output, target),
            usize::from(target == Target::X86_64LinuxGnu),
            "{output}"
        );
    }
}

/// Register-to-register `mov r32, r32` copies, and how many of them copy a
/// register onto itself (the explicit zero extension).
fn moves32(output: &str, target: Target) -> (usize, usize) {
    let r32 = |r: &str| {
        if target == Target::X86_64LinuxGnu {
            r.starts_with('e') && r.len() == 3 || r.starts_with('r') && r.ends_with('d')
        } else {
            r.strip_prefix('w')
                .is_some_and(|suffix| suffix.parse::<u8>().is_ok())
        }
    };
    let (mut all, mut same) = (0, 0);
    for line in output.lines() {
        let Some(operands) = line.trim_start().strip_prefix("mov\t") else {
            continue;
        };
        if let Some((d, a)) = operands.split_once(", ")
            && r32(d)
            && r32(a)
        {
            all += 1;
            same += usize::from(d == a);
        }
    }
    (all, same)
}

#[test]
fn i32_alu_and_load_results_need_no_explicit_zero_extension() {
    let mut sources: Vec<String> = ["iadd", "isub", "and", "or", "xor", "shl", "ushr", "sshr"]
        .iter()
        .flat_map(|op| {
            [
                format!("func @f(i32, i32) -> i64 {{\nblock0(v0: i32, v1: i32):\n v2 = {op} v0, v1\n v3 = uext.i64 v2\n return v3\n}}"),
                format!("func @f(i32) -> i64 {{\nblock0(v0: i32):\n v1 = iconst.i32 -3\n v2 = {op} v0, v1\n v3 = uext.i64 v2\n return v3\n}}"),
            ]
        })
        .collect();
    sources.push("func @f(ptr) -> i64 {\nblock0(v0: ptr):\n v1 = load.i32 v0\n v2 = uext.i64 v1\n return v2\n}".into());
    for source in &sources {
        for allocator in allocators() {
            for selector in [SelectionTier::Baseline, SelectionTier::Full] {
                for tiny in [false, true] {
                    let output =
                        assembly(source, Target::X86_64LinuxGnu, selector, allocator, tiny);
                    assert_eq!(
                        moves32(&output, Target::X86_64LinuxGnu).1,
                        0,
                        "{source}\n{output}"
                    );
                }
            }
        }
    }
}

#[test]
fn i32_values_from_other_code_or_unproven_operations_still_extend() {
    let sources = [
        "func @f(i32) -> i64 {\nblock0(v0: i32):\n v1 = uext.i64 v0\n return v1\n}",
        "decl @external() -> i32\nfunc @f() -> i64 {\nblock0:\n v0 = call @external()\n v1 = uext.i64 v0\n return v1\n}",
        "func @f(i64) -> i64 {\nblock0(v0: i64):\n v1 = trunc.i32 v0\n v2 = uext.i64 v1\n return v2\n}",
        "func @f(i32, i32) -> i64 {\nblock0(v0: i32, v1: i32):\n v2 = imul v0, v1\n v3 = uext.i64 v2\n return v3\n}",
        "func @f(ptr, i32) -> i64 {\nblock0(v0: ptr, v1: i32):\n v2 = load.i32 v0\n v3 = icmp.eq v1, v2\n brif v3, block1(v1), block1(v2)\nblock1(v4: i32):\n v5 = uext.i64 v4\n return v5\n}",
    ];
    for (i, source) in sources.iter().enumerate() {
        for allocator in allocators() {
            for selector in [SelectionTier::Baseline, SelectionTier::Full] {
                let output = assembly(source, Target::X86_64LinuxGnu, selector, allocator, false);
                assert!(
                    moves32(&output, Target::X86_64LinuxGnu).0 > 0,
                    "{i}: {output}"
                );
            }
        }
    }
}

#[test]
fn arm_i32_loads_and_bitwise_results_are_already_zero_extended() {
    let load = "func @f(ptr) -> i64 {\nblock0(v0: ptr):\n v1 = load.i32 v0\n v2 = uext.i64 v1\n return v2\n}";
    let call = "decl @external() -> i32\nfunc @f() -> i64 {\nblock0:\n v0 = call @external()\n v1 = uext.i64 v0\n return v1\n}";
    let logical = ["and", "or", "xor"].map(|op| format!(
        "func @f(i32,i32) -> i64 {{\nblock0(v0: i32,v1: i32):\n v2 = {op} v0,v1\n v3 = uext.i64 v2\n return v3\n}}"
    ));
    for target in [Target::Aarch64AppleDarwin, Target::Aarch64LinuxGnu] {
        for allocator in allocators() {
            for selector in [SelectionTier::Baseline, SelectionTier::Full] {
                for source in logical.iter().map(String::as_str).chain([load]) {
                    let output = assembly(source, target, selector, allocator, false);
                    assert_eq!(moves32(&output, target).1, 0, "{source}\n{output}");
                }
                let output = assembly(call, target, selector, allocator, false);
                assert!(moves32(&output, target).0 > 0, "{output}");
            }
        }
    }
}

fn pressure_source() -> String {
    let mut source =
        String::from("decl @clobber()\nfunc @pressure(ptr) -> i64 {\nblock0(v0: ptr):\n");
    for i in 0..12 {
        let n = 1 + i * 3;
        source.push_str(&format!(
            "v{n} = iconst.i64 {}\nv{} = ptradd v0, v{n}\nv{} = load.i16 v{}\n",
            i * 2,
            n + 1,
            n + 2,
            n + 1
        ));
    }
    source.push_str("call @clobber()\njump block1\nblock1:\n");
    for i in 0..12 {
        source.push_str(&format!("v{} = uext.i64 v{}\n", 37 + i, 3 + i * 3));
    }
    source.push_str("v49 = iadd v37, v38\n");
    for i in 0..10 {
        source.push_str(&format!("v{} = iadd v{}, v{}\n", 50 + i, 49 + i, 39 + i));
    }
    source.push_str("return v59\n}\n");
    // Wrapped arithmetic and truncation must discard deliberately dirty bits.
    source.push_str("decl @dirty() -> i8\nfunc @call_narrow() -> i64 {\nblock0:\n v0 = call @dirty()\n v1 = uext.i64 v0\n return v1\n}\n");
    source.push_str("func @wrapped(i64, i64) -> i64 {\nblock0(v0: i64, v1: i64):\n v2 = trunc.i8 v0\n v3 = trunc.i8 v1\n v4 = iadd v2, v3\n v5 = uext.i64 v4\n return v5\n}\n");
    source.push_str(
        "func @incoming(i8) -> i64 {\nblock0(v0: i8):\n v1 = uext.i64 v0\n return v1\n}\n",
    );
    source.push_str("func @boolean(i64, i64) -> i64 {\nblock0(v0: i64, v1: i64):\n v2 = icmp.ult v0, v1\n v3 = uext.i64 v2\n return v3\n}\n");
    source.push_str("func @word_pressure(ptr,i32) -> i64 {\nblock0(v0:ptr,v1:i32):\n v2 = load.i32 v0\n v3 = and v2,v1\n call @clobber()\n jump block1\nblock1:\n v4 = uext.i64 v3\n return v4\n}\n");
    source
}

#[test]
fn pressure_loads_remain_clean_on_both_targets() {
    for target in Target::NATIVE {
        for allocator in allocators() {
            for selector in [SelectionTier::Baseline, SelectionTier::Full] {
                for tiny in [false, true] {
                    let output = assembly(&pressure_source(), target, selector, allocator, tiny);
                    assert_eq!(
                        extensions(&output, target),
                        if target == Target::X86_64LinuxGnu {
                            16
                        } else {
                            3
                        },
                        "{output}"
                    );
                }
            }
        }
    }
}

#[test]
fn native_loads_survive_call_spills_and_cross_block_liveness() {
    let Some(target) = Target::host() else { return };
    let source = pressure_source();
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("narrow-extensions");
    std::fs::create_dir_all(&dir).unwrap();
    let driver = dir.join("driver.o");
    std::fs::write(dir.join("driver.c"), r#"
#include <stdint.h>
extern uint64_t pressure(uint16_t *), wrapped(uint64_t,uint64_t), incoming(uint64_t), boolean(uint64_t,uint64_t), call_narrow(void);
extern uint64_t word_pressure(uint32_t *,uint32_t);
uint64_t dirty(void) { return UINT64_C(0xfedcba98765432ab); }
__attribute__((noinline)) void clobber(void) {
#if defined(__x86_64__)
 __asm__ volatile("mov $-1, %%rax\nmov $-1, %%rcx\nmov $-1, %%rdx\nmov $-1, %%rsi\nmov $-1, %%rdi\nmov $-1, %%r8\nmov $-1, %%r9\nmov $-1, %%r10\nmov $-1, %%r11" ::: "rax", "rcx", "rdx", "rsi", "rdi", "r8", "r9", "r10", "r11", "memory");
#elif defined(__aarch64__)
 __asm__ volatile("mov x0, #-1\nmov x1, #-1\nmov x2, #-1\nmov x3, #-1\nmov x4, #-1\nmov x5, #-1\nmov x6, #-1\nmov x7, #-1\nmov x8, #-1\nmov x9, #-1\nmov x10, #-1\nmov x11, #-1\nmov x12, #-1\nmov x13, #-1\nmov x14, #-1\nmov x15, #-1\nmov x16, #-1\nmov x17, #-1" ::: "x0", "x1", "x2", "x3", "x4", "x5", "x6", "x7", "x8", "x9", "x10", "x11", "x12", "x13", "x14", "x15", "x16", "x17", "memory");
#endif
}
int main(void) {
 uint16_t p[12];
 for (unsigned k=0;k<256;k++) {
  uint64_t expected=0;
  for (unsigned i=0;i<12;i++) { p[i]=(uint16_t)(k*313+i*997); expected+=p[i]; }
  if (pressure(p)!=expected) return 1;
  uint64_t a=UINT64_C(0xfedcba9876543200)|k, b=UINT64_C(0x87654321000000ff);
  if (wrapped(a,b)!=(uint8_t)(a+b)) return 2;
  if (incoming(a)!=(uint8_t)a) return 3;
  if (call_narrow()!=171) return 5;
  uint32_t word = (uint32_t)(b + 65537*k);
  if (word_pressure(&word,(uint32_t)a)!=(uint64_t)(word & (uint32_t)a)) return 6;
  if (boolean(a,b)!=(a<b) || boolean(b,a)!=(b<a)) return 4;
 }
 return 0;
}
"#).unwrap();
    let result = std::process::Command::new("clang")
        .arg("-c")
        .arg(dir.join("driver.c"))
        .arg("-o")
        .arg(&driver)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    for allocator in allocators() {
        for selector in [SelectionTier::Baseline, SelectionTier::Full] {
            for tiny in [false, true] {
                let output = assembly(&source, target, selector, allocator, tiny);
                // Every extension in pressure must disappear; x86 retains the
                // twelve memory loads. Its other functions have four movzx.
                let expected = if target == Target::X86_64LinuxGnu {
                    16
                } else {
                    3
                };
                assert_eq!(extensions(&output, target), expected, "{output}");
                let asm = dir.join("test.s");
                let exe = dir.join("run");
                std::fs::write(&asm, output).unwrap();
                let result = std::process::Command::new("clang")
                    .args([&asm, &driver])
                    .arg("-o")
                    .arg(&exe)
                    .output()
                    .unwrap();
                assert!(
                    result.status.success(),
                    "{}",
                    String::from_utf8_lossy(&result.stderr)
                );
                let result = std::process::Command::new(&exe).status().unwrap();
                assert!(
                    result.success(),
                    "{allocator:?} {selector:?} tiny={tiny}: {result}"
                );
            }
        }
    }
}

#[test]
fn a_narrow_callee_without_an_extension_matters_only_while_it_is_used() {
    let source = |call: &str| {
        format!(
            "decl @helper(i8) -> i32 cc(c)
func @entry(i8 uext) -> i32 cc(c) {{
block0(v0: i8):
 v1 = {call}
 return v1
}}"
        )
    };
    // Inlining removes the call and leaves the declaration behind.
    let mut inlined = keel_ir::parse(&source("uext.i32 v0")).unwrap();
    let sig = inlined.decls[0].sig.clone();
    inlined.decls.clear();
    inlined.functions[0].import_function("helper", sig);
    let called = keel_ir::parse(&source("call @helper(v0)")).unwrap();
    for selector in [SelectionTier::Baseline, SelectionTier::Full] {
        let pipeline = CodegenPipeline {
            selector: &selector,
            allocator: &AllocationTier::Fast,
        };
        let request = keel_codegen::Request::new(Target::Aarch64AppleDarwin, pipeline);
        request.text(&inlined).unwrap();
        let error = request.text(&called).unwrap_err();
        assert!(error.message.contains("call to @helper"), "{error}");
    }
}
