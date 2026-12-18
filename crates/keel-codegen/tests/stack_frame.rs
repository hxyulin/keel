//! Frame storage is independent of declared slot identity and allocation tier.
#[path = "stack_frame/leaf.rs"]
mod leaf;
#[path = "stack_frame/lifetime.rs"]
mod lifetime;
#[path = "common/native_oracle.rs"]
mod native_oracle;
#[path = "stack_frame/returns.rs"]
mod returns;

use keel_codegen::{
    CodegenPipeline, SelectionTier, Target,
    regalloc::{AllocationTier, CallSiteAllocator, RegisterAllocator},
};

#[test]
fn x86_eight_byte_calls_preserve_stronger_local_alignment() {
    use keel_codegen::x86_64::StackAlignment;
    use keel_test_support::native_program;

    let module = keel_ir::parse(
        "decl @inspect(ptr, i64) -> i64 cc(c)
        func @ordinary(i64) -> i64 cc(c) {
            ss0 = stack_slot 8, align 8
        block0(v0: i64):
            v1 = stack_addr ss0
            store v0, v1
            v2 = iconst.i64 7
            v3 = call @inspect(v1, v2)
            return v3
        }
        func @aligned(i64) -> i64 cc(c) {
            ss0 = stack_slot 8, align 16
        block0(v0: i64):
            v1 = stack_addr ss0
            store v0, v1
            v2 = iconst.i64 15
            v3 = call @inspect(v1, v2)
            return v3
        }
        func @dynamic(i64) -> i64 cc(c) {
        block0(v0: i64):
            v1 = intrinsic stack_alloc(v0)
            store v0, v1
            v2 = iconst.i64 15
            v3 = call @inspect(v1, v2)
            return v3
        }",
    )
    .unwrap();
    let target = Target::X86_64LinuxGnu;
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Full,
    };
    let request = |alignment| {
        let mut emission = keel_codegen::EmissionOptions::default();
        emission.x86_stack_alignment = Some(alignment);
        keel_codegen::Request::new(target, pipeline).emission(emission)
    };
    let default = request(StackAlignment::Align16).text(&module).unwrap();
    assert!(default.contains("\tsub\trsp, 16\n"), "{default}");
    let request = request(StackAlignment::Align8);
    let text = request.text(&module).unwrap();
    assert!(text.contains("\tsub\trsp, 8\n"), "{text}");
    assert_eq!(text.matches("\tand\trsp, -16\n").count(), 2, "{text}");
    let bytes = keel_asm::assemble_source_for(target, &text).unwrap();
    assert_eq!(
        bytes,
        keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap()
    );

    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        keel_test_support::skip!("requires x86-64 Linux");
    }
    // Each bridge enters with rsp == 8 mod 16 and calls without pushing
    // anything. The callee therefore enters at rsp == 0 mod 16.
    let oracle = r#"
        .macro bridge target
        .globl run_\target
        run_\target:
            mov $33, %edi
            call \target
            ret
        .endm
        bridge ordinary
        bridge aligned
        bridge dynamic
        .globl inspect
        inspect:
            mov $-1, %rax
            test %rsi, %rdi
            jnz 1f
            mov %rsp, %rax
            and $15, %eax
            add (%rdi), %rax
        1:  ret
        .section .note.GNU-stack,"",@progbits
    "#;
    native_program!("x86-eight-byte-calls")
        .file("oracle.S", oracle)
        .file(
            "main.c",
            "extern long run_ordinary(void), run_aligned(void), run_dynamic(void);\n\
             int main(void) { return run_ordinary() != 41 || run_aligned() != 41 || run_dynamic() != 41; }",
        )
        .file("frame.o", bytes)
        .link(["-O2", "main.c", "oracle.S", "frame.o"])
        .check();
}

#[test]
fn x86_tail_call_cannot_raise_the_incoming_eight_byte_boundary() {
    let module = keel_ir::parse(
        "decl @callee(ptr byval {i32x4,i64}) cc(c)
        func @tail(ptr byval [4 x i64]) cc(c) {
        block0(v0: ptr):
            return_call @callee(v0)
        }",
    )
    .unwrap();
    let target = Target::X86_64LinuxGnu;
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Full,
    };
    let request = keel_codegen::Request::new(target, pipeline);
    assert!(request.text(&module).is_ok());
    let mut emission = keel_codegen::EmissionOptions::default();
    emission.x86_stack_alignment = Some(keel_codegen::x86_64::StackAlignment::Align8);
    let error = request.emission(emission).text(&module).unwrap_err();
    assert!(
        error.message.contains("stack alignment 16 (received 8)"),
        "{error}"
    );
}

#[test]
fn x86_local_frame_query_matches_the_out_of_line_frame_after_dynamic_allocation() {
    use keel_test_support::native_program;

    let module = keel_ir::parse(
        "func @physical() -> i64 noinline local {
        block0:
            v0 = intrinsic frame_address()
            v1 = ptrtoint.i64 v0
            return v1
        }
        func @folded() -> i64 local {
        block0:
            v0 = intrinsic frame_address()
            v1 = ptrtoint.i64 v0
            return v1
        }
        decl @confirm(ptr) -> i32
        func @check_frame(i64) -> i32 {
            ss0 = stack_slot 8, align 8
        block0(v0: i64):
            v1 = intrinsic stack_alloc(v0)
            v2 = call @physical()
            v3 = call @folded()
            v4 = icmp.eq v2, v3
            v5 = stack_addr ss0
            brif v4, block1(v5), block2
        block1(v6: ptr):
            v7 = call @confirm(v6)
            return v7
        block2:
            v8 = iconst.i32 0
            return v8
        }",
    )
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    let target = Target::X86_64LinuxGnu;
    let adapter = CallSiteAllocator {
        base: AllocationTier::Bounded,
    };
    let oracle = "extern int check_frame(unsigned long);\n\
                  int confirm(long *slot) { *slot = 1; return *slot; }\n\
                  int main(void) {\n\
                    for (unsigned long n = 0; n <= 256; n += 17)\n\
                      if (!check_frame(n)) return 1;\n\
                    return 0;\n\
                  }\n";
    for allocator in [&AllocationTier::Bounded as &dyn RegisterAllocator, &adapter] {
        let pipeline = CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator,
        };
        let request = keel_codegen::Request::new(target, pipeline);
        let text = request.text(&module).unwrap();
        assert!(text.contains("\tcall\t\"physical\""), "{text}");
        assert!(!text.contains("\tcall\t\"folded\""), "{text}");
        assert!(!text.contains("\tsete\t"), "{text}");
        let bytes = keel_asm::assemble_source_for(target, &text).unwrap();
        assert_eq!(
            bytes,
            keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap()
        );

        native_program!(format!("x86-local-frame-query-{}", allocator.name()))
            .file("oracle.c", oracle)
            .file("frame.o", bytes)
            .link(["-O2", "oracle.c", "frame.o"])
            .check();
    }
}

#[test]
fn sparse_escaping_slots_assemble_on_both_targets() {
    let module = keel_ir::parse(include_str!("programs/compact_frame.keel")).unwrap();
    keel_ir::verify_module(&module).unwrap();
    for target in Target::NATIVE {
        for allocator in [
            AllocationTier::Fast,
            AllocationTier::Full,
            #[cfg(feature = "experimental-regalloc")]
            AllocationTier::Local,
            #[cfg(feature = "experimental-regalloc")]
            AllocationTier::Split,
        ] {
            for selector in [SelectionTier::Baseline, SelectionTier::Full] {
                let asm = keel_codegen::compile_with_pipeline(
                    &module,
                    target,
                    &CodegenPipeline {
                        selector: &selector,
                        allocator: &allocator,
                    },
                )
                .unwrap();
                let object = keel_asm::assemble_source_for(target, &asm).unwrap();
                assert!(!object.is_empty());
            }
        }
    }
}

#[test]
fn unused_slots_do_not_consume_frames_or_frame_limits() {
    let plain = keel_ir::parse("func @f() {\nblock0:\n return\n}").unwrap();
    let dead = keel_ir::parse(
        "func @f() {
            ss0 = stack_slot 2147483647, align 16
            ss1 = stack_slot 2147483647, align 16
        block0:
            return
        }",
    )
    .unwrap();
    let live = keel_ir::parse(
        "func @f() -> ptr {
            ss0 = stack_slot 2147483647, align 16
        block0:
            v0 = stack_addr ss0
            return v0
        }",
    )
    .unwrap();
    let debug = keel_ir::parse(
        "file f0 = \"frame.c\"\nfunc @f() {
            ss0 = stack_slot 2147483647, align 16
        block0:
            return
        }",
    )
    .unwrap();
    let tiers = [
        AllocationTier::Fast,
        AllocationTier::Full,
        #[cfg(feature = "experimental-regalloc")]
        AllocationTier::Local,
        #[cfg(feature = "experimental-regalloc")]
        AllocationTier::Split,
    ];
    for target in Target::NATIVE {
        for allocator in tiers {
            for selector in [SelectionTier::Baseline, SelectionTier::Full] {
                let pipeline = CodegenPipeline {
                    selector: &selector,
                    allocator: &allocator,
                };
                let compile =
                    |module| keel_codegen::compile_with_pipeline(module, target, &pipeline);
                assert_eq!(compile(&plain).unwrap(), compile(&dead).unwrap());
                for module in [&live, &debug] {
                    let err = compile(module).unwrap_err();
                    assert!(err.to_string().contains("too large"), "{err}");
                }
            }
        }
    }
}

fn large_arguments() -> (String, String) {
    let count = 686;
    let types = format!("{}, i8 uext", vec!["i64"; count].join(", "));
    let params = format!(
        "{}, v686: i8",
        (0..count)
            .map(|i| format!("v{i}: i64"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let args = format!("{}, v1", vec!["v0"; count].join(", "));
    let source = format!(
        "decl @c_receive({types}) -> i64
func @k_direct() -> i64 {{
block0:
 v0 = iconst.i64 7
 v1 = iconst.i8 123
 v2 = call @c_receive({args})
 return v2
}}
func @k_indirect(ptr) -> i64 {{
block0(v3: ptr):
 v0 = iconst.i64 7
 v1 = iconst.i8 123
 v2 = call_indirect v3({args}) : ({types}) -> i64
 return v2
}}
func @k_receive({types}) -> i64 {{
block0({params}):
 v687 = uext.i64 v686
 v688 = iadd v0, v685
 v689 = iadd v688, v687
 return v689
}}"
    );
    let c_params = format!(
        "{}, unsigned char tail",
        (0..count)
            .map(|i| format!("unsigned long a{i}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let c_args = format!("{}, 123", vec!["7"; count].join(", "));
    let c = format!("unsigned long c_receive({c_params}) {{ return a0 + a685 + tail; }}
extern unsigned long k_receive({c_params});
extern unsigned long k_direct(void);
extern unsigned long k_indirect(void *);
int main(void) {{ return k_direct() != 137 || k_indirect((void *)c_receive) != 137 || k_receive({c_args}) != 137; }}");
    (source, c)
}

#[test]
fn large_aarch64_arguments_assemble_and_match_native_c() {
    use std::{fs, process::Command};
    let (source, c) = large_arguments();
    let module = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let dir =
        std::env::temp_dir().join(format!("keel-large-stack-arguments-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    for target in [Target::Aarch64AppleDarwin, Target::Aarch64LinuxGnu] {
        let asm = keel_codegen::compile(&module, target).unwrap();
        let object = keel_asm::assemble_source_for(target, &asm)
            .unwrap_or_else(|error| panic!("{target:?}: {error}\n{asm}"));
        if Target::host() == Some(target) {
            let obj = dir.join("large.o");
            let driver = dir.join("driver.c");
            let exe = dir.join("run");
            fs::write(&obj, object).unwrap();
            fs::write(&driver, &c).unwrap();
            let output = Command::new("clang")
                .arg("-w")
                .arg(&driver)
                .arg(&obj)
                .arg("-o")
                .arg(&exe)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(Command::new(&exe).status().unwrap().success());
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn aarch64_far_spills_survive_calls_and_dynamic_stack() {
    use std::fmt::Write as _;

    // More than 4095 distinct values remain live across a call. The final
    // vector needs both halves preserved, and the dynamic slot moves sp.
    const COUNT: usize = 4112;
    let mut source = String::from(
        "decl @clobber()\nfunc @far(ptr, ptr) -> i64 {\nblock0(v0:ptr,v1:ptr):\n \
         v2 = iconst.i64 32\n v3 = intrinsic stack_alloc(v2)\n v4 = iconst.i64 8\n",
    );
    let mut values = Vec::with_capacity(COUNT);
    let mut pointer = 0;
    let mut next = 5;
    for _ in 0..COUNT {
        writeln!(source, " v{next} = load.i64 v{pointer}").unwrap();
        values.push(next);
        writeln!(source, " v{} = ptradd v{pointer}, v4", next + 1).unwrap();
        pointer = next + 1;
        next += 2;
    }
    let vector = next;
    let mut sum = next + 1;
    let first = values[0];
    writeln!(
        source,
        " v{vector} = load.i64x2 v{pointer}\n store v{first}, v3\n call @clobber()\n \
         store v{vector}, v1\n v{sum} = load.i64 v3"
    )
    .unwrap();
    for value in values {
        writeln!(source, " v{} = iadd v{sum}, v{value}", sum + 1).unwrap();
        sum += 1;
    }
    writeln!(source, " return v{sum}\n}}").unwrap();

    let module = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let driver = format!(
        r#"#include <stdint.h>
         extern uint64_t far(const uint64_t *, uint64_t *);
         void clobber(void) {{
             __asm__ volatile("mov x0, #0\n\tmovi v0.16b, #0" ::: "x0", "v0");
         }}
         int main(void) {{
             _Alignas(16) uint64_t input[{COUNT} + 2];
             uint64_t output[2] = {{0, 0}};
             uint64_t expected = 17;
             for (unsigned i = 0; i < {COUNT}; ++i) {{
                 input[i] = i + 17;
                 expected += input[i];
             }}
             input[{COUNT}] = 12345;
             input[{COUNT} + 1] = 67890;
             register uint64_t saved __asm__("x28") = UINT64_C(0x46af186f079eb229);
             __asm__ volatile("" : "+r"(saved));
             uint64_t sum = far(input, output);
             __asm__ volatile("" : "+r"(saved));
             return !(sum == expected && output[0] == 12345 && output[1] == 67890 &&
                      saved == UINT64_C(0x46af186f079eb229));
         }}"#
    );
    let oracle = native_oracle::PreparedOracle::new("arm-far-spills", &driver, &["-O2"]);
    for target in [Target::Aarch64AppleDarwin, Target::Aarch64LinuxGnu] {
        let pipeline = CodegenPipeline {
            selector: &SelectionTier::Baseline,
            allocator: &AllocationTier::Full,
        };
        let request = keel_codegen::Request::new(target, pipeline);
        let asm = request.text(&module).unwrap();
        for instruction in ["str\tx", "ldr\tx", "str\tq", "ldr\tq"] {
            assert!(
                asm.lines()
                    .any(|line| line.trim_start().starts_with(instruction)
                        && line.ends_with("[x28]")),
                "{target:?} did not emit far {instruction}"
            );
        }
        let text_object = keel_asm::assemble_source_for(target, &asm).unwrap();
        let object =
            keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap();
        assert!(text_object == object, "{target:?} object paths differ");
        if target == Target::Aarch64AppleDarwin {
            oracle.run(&object, "far spill frame");
        }
    }
}

#[test]
fn aarch64_inline_aggregate_copies_pair_words_and_keep_exact_tail() {
    let module = keel_ir::parse(
        r#"
decl @consume_63(ptr byval { [63 x i8] }) -> i32 cc(c)
func @pass_63(ptr) -> i32 cc(c) {
block0(v0: ptr):
 v1 = call @consume_63(v0)
 return v1
}
"#,
    )
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    let oracle = native_oracle::PreparedOracle::new(
        "arm-aggregate-pairs",
        r#"
#include <stdint.h>
struct bytes_63 { uint8_t bytes[63]; };
extern int pass_63(const uint8_t *);
int consume_63(struct bytes_63 value) {
    for (unsigned i = 0; i < sizeof(value.bytes); ++i)
        if (value.bytes[i] != (uint8_t)(i * 37 + 5)) return 1;
    return 0;
}
int main(void) {
    uint8_t source[64];
    for (unsigned i = 0; i < 63; ++i)
        source[i + 1] = (uint8_t)(i * 37 + 5);
    return pass_63(source + 1);
}
"#,
        &["-O2"],
    );
    for target in [Target::Aarch64AppleDarwin, Target::Aarch64LinuxGnu] {
        let request = keel_codegen::Request::new(
            target,
            CodegenPipeline {
                selector: &SelectionTier::Full,
                allocator: &AllocationTier::Full,
            },
        );
        let text = request.text(&module).unwrap();
        assert_eq!(text.matches("\tldp\tx17, x8,").count(), 3, "{text}");
        assert_eq!(text.matches("\tstp\tx17, x8,").count(), 3, "{text}");
        for instruction in ["\tldr\tx17,", "\tldr\tw17,", "\tldrh\tw17,", "\tldrb\tw17,"] {
            assert!(text.contains(instruction), "{text}");
        }
        let object =
            keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap();
        assert_eq!(
            object,
            keel_asm::assemble_source_for(target, &text).unwrap()
        );
        if target == Target::Aarch64AppleDarwin {
            oracle.run(&object, "63-byte aggregate with an unaligned source");
        }
    }
}

#[test]
fn aarch64_inline_copy_switches_to_scalars_past_the_pair_offset_limit() {
    // With the byval pointer, 62 arguments use stack slots. The copy starts
    // at 496 and only its first pair fits the signed scaled offset.
    let params = "i64, ".repeat(69);
    let args = "v1, ".repeat(69);
    let module = keel_ir::parse(&format!(
        "decl @take({params}ptr byval {{ [32 x i8] }}) cc(c)
        func @pass(ptr) cc(c) {{
        block0(v0: ptr):
            v1 = iconst.i64 7
            call @take({args}v0)
            return
        }}"
    ))
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    for target in [Target::Aarch64AppleDarwin, Target::Aarch64LinuxGnu] {
        let asm = keel_codegen::compile_with_options(
            &module,
            target,
            keel_codegen::SelectionOptions::ALL,
        )
        .unwrap();
        assert!(asm.contains("\tstp\tx17, x8, [sp, #496]"), "{asm}");
        for offset in [512, 520] {
            assert!(
                asm.contains(&format!("\tstr\tx17, [sp, #{offset}]")),
                "{asm}"
            );
        }
        keel_asm::assemble_source_for(target, &asm).unwrap();
    }
}

#[test]
fn aarch64_large_incoming_offsets_and_aggregate_copy_tails_assemble() {
    let count = 4105;
    let types = vec!["i64"; count].join(", ");
    let params = (0..count)
        .map(|i| format!("v{i}: i64"))
        .collect::<Vec<_>>()
        .join(", ");
    let prefix = vec!["i64"; 686].join(", ");
    let args = vec!["v1"; 686].join(", ");
    let source = format!(
        "decl @consume({prefix}, ptr byval {{[4097 x i8]}})
func @copy(ptr) {{
block0(v0: ptr):
 v1 = iconst.i64 7
 call @consume({args}, v0)
 return
}}
func @last({types}) -> i64 {{
block0({params}):
 return v4104
}}"
    );
    let pointer_params = (0..686)
        .map(|i| format!("v{i}: i64"))
        .collect::<Vec<_>>()
        .join(", ");
    let source = format!(
        "{source}\nfunc @pointer_tail({prefix}, ptr) -> ptr {{\nblock0({pointer_params}, v686: ptr):\n return v686\n}}\n"
    );
    let module = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    for target in [Target::Aarch64AppleDarwin, Target::Aarch64LinuxGnu] {
        let asm = keel_codegen::compile(&module, target).unwrap();
        let object = keel_asm::assemble_source_for(target, &asm)
            .unwrap_or_else(|error| panic!("{target:?}: {error}\n{asm}"));
        assert!(!object.is_empty());
    }
}

#[test]
fn invoke_without_plain_calls_reserves_aggregate_storage() {
    let module = keel_ir::parse(
        "decl @personality()
 decl @callee(ptr sret {i64, i64}, ptr byval {i64, i64, i64})
 func @invoke_only(ptr, ptr) personality @personality {
 block0(v0: ptr, v1: ptr):
     invoke @callee(v0, v1), block1, block2
 block1:
     return
 block2:
     v2, v3 = landingpad cleanup
     trap
 }",
    )
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    let asm = keel_codegen::compile(&module, Target::Aarch64AppleDarwin).unwrap();
    assert!(!keel_asm::assemble_object(&asm).unwrap().is_empty());
}

fn assemble_aarch64(source: &str) {
    let module = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    for target in [Target::Aarch64AppleDarwin, Target::Aarch64LinuxGnu] {
        let asm = keel_codegen::compile(&module, target).unwrap();
        let object = keel_asm::assemble_source_for(target, &asm)
            .unwrap_or_else(|error| panic!("{target:?}: {error}\n{asm}"));
        assert!(!object.is_empty());
    }
}

#[test]
fn aarch64_stack_alloc_above_large_outgoing_arguments_assembles() {
    let count = 530;
    let types = vec!["i64"; count].join(", ");
    let args = vec!["v0"; count].join(", ");
    assemble_aarch64(&format!(
        "decl @many({types}) -> i64
func @f(i64) -> i64 {{
block0(v0: i64):
 v1 = intrinsic stack_alloc(v0)
 v2 = call @many({args})
 store v2, v1
 return v2
}}"
    ));
}

#[test]
fn aarch64_float_struct_register_areas_above_large_copies_assemble() {
    assemble_aarch64(
        "decl @sink(ptr byval [16800 x i8]) -> f32
func @param(ptr byval [3 x f32], ptr byval [16800 x i8]) -> f32 {
block0(v0: ptr, v1: ptr):
 v2 = load.f32 v0
 v3 = call @sink(v1)
 v4 = fadd v2, v3
 return v4
}
func @ret(ptr sret [3 x f32], ptr byval [16800 x i8]) {
block0(v0: ptr, v1: ptr):
 v2 = call @sink(v1)
 store v2, v0
 return
}",
    );
}

#[test]
fn aarch64_save_areas_above_large_copies_assemble() {
    assemble_aarch64(
        "decl @sink(ptr byval [4200 x i64]) -> i64 cc(c)
decl @pair(ptr sret {i64, i64}, i64) cc(c)
func @result(ptr, ptr byval [4200 x i64]) cc(c) {
block0(v0: ptr, v1: ptr):
 v2 = call @sink(v1)
 call @pair(v0, v2)
 return
}",
    );
    // Linux saves the argument registers of a variadic function in its frame.
    let module = keel_ir::parse(
        "decl @sink(ptr byval [4200 x i64]) -> i64 cc(c)
func @variadic(ptr, ptr, ...) -> i64 cc(c) {
block0(v0: ptr, v1: ptr):
 intrinsic va_start(v1)
 v2 = call @sink(v0)
 return v2
}",
    )
    .unwrap();
    let target = Target::Aarch64LinuxGnu;
    let asm = keel_codegen::compile(&module, target).unwrap();
    keel_asm::assemble_source_for(target, &asm).unwrap_or_else(|error| panic!("{error}\n{asm}"));
}

#[test]
fn aarch64_epilogue_resets_sp_only_when_the_frame_moved_it() {
    let module = keel_ir::parse(
        "decl @g(i64) -> i64
func @plain(i32, i32) -> i32 cc(c) {
block0(v0: i32, v1: i32):
 v2 = iadd v0, v1
 return v2
}
func @framed(i64) -> i64 cc(c) {
    ss0 = stack_slot 8, align 8
block0(v0: i64):
 v1 = stack_addr ss0
 store v0, v1
 v2 = ptrtoint.i64 v1
 v3 = call @g(v2)
 return v3
}",
    )
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    let asm = keel_codegen::compile(&module, Target::Aarch64AppleDarwin).unwrap();
    let (plain, framed) = asm.split_once("_framed:").unwrap();
    assert!(plain.contains("\tldp\tx29, x30, [sp], #16\n"), "{asm}");
    assert!(!plain.contains("\tsp, "), "{asm}");
    assert!(framed.contains("\tadd\tsp, sp, #16\n"), "{asm}");
}

#[test]
fn darwin_epilogues_address_the_frame_from_a_fixed_sp() {
    // Each function keeps v0 in x19 across the call; `body` sets the frame.
    let epilogue = |body: &str, target, goal| {
        let module = keel_ir::parse(&format!(
            "decl @g(ptr) -> i64
func @f(i64, i64) -> i64 cc(c) {{
{body}
 v3 = call @g(v2)
 v4 = iadd v3, v0
 return v4
}}"
        ))
        .unwrap();
        keel_ir::verify_module(&module).unwrap();
        let pipeline = CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Full,
        };
        let mut options = keel_codegen::EmissionOptions::default();
        options.goal = goal;
        let request = keel_codegen::Request::new(target, pipeline).emission(options);
        let text = request.text(&module).unwrap();
        let end = text
            .find("\tldp\tx29, x30, [sp], #16\n")
            .or_else(|| text.find("\tret\n"))
            .expect(&text);
        let lines = text[..end].lines().filter(|line| !line.contains(".cfi"));
        let lines: Vec<_> = lines.map(|line| line.trim().replace('\t', " ")).collect();
        if lines[lines.len() - 2].starts_with("ldp x29, x30") {
            assert!(
                lines.contains(&lines[lines.len() - 2].replacen("ldp", "stp", 1)),
                "{text}"
            );
            assert!(
                lines.contains(&lines[lines.len() - 1].replacen("add", "sub", 1)),
                "{text}"
            );
            lines[lines.len() - 3..].join("; ")
        } else {
            lines[lines.len() - 2..].join("; ")
        }
    };
    let slot = |size: usize, align: usize| {
        format!(
            " ss0 = stack_slot {size}, align {align}\nblock0(v0: i64, v1: i64):\n v2 = stack_addr ss0"
        )
    };
    let dynamic = "block0(v0: i64, v1: i64):\n v2 = intrinsic stack_alloc(v1)";
    let (darwin, linux) = (Target::Aarch64AppleDarwin, Target::Aarch64LinuxGnu);
    let (speed, size) = (
        keel_codegen::CodegenGoal::Speed,
        keel_codegen::CodegenGoal::Size,
    );
    let from_x29 = "ldp x20, x19, [x29, #-16]; mov sp, x29";
    for (body, target, goal, expected) in [
        (
            slot(16, 8),
            darwin,
            speed,
            "ldp x20, x19, [sp, #16]; ldp x29, x30, [sp, #32]; add sp, sp, #48",
        ),
        // The last aligned frame record in range of a pair load.
        (
            slot(480, 8),
            darwin,
            speed,
            "ldp x20, x19, [sp, #480]; ldp x29, x30, [sp, #496]; add sp, sp, #512",
        ),
        // The last offset a pair load encodes, and the first it does not.
        (
            slot(496, 8),
            darwin,
            speed,
            "ldp x20, x19, [sp, #496]; add sp, sp, #512",
        ),
        (
            slot(512, 8),
            darwin,
            speed,
            "ldp x20, x19, [x29, #-16]; add sp, sp, #528",
        ),
        // The last frame one `add` releases, and the first it does not.
        (
            slot(4064, 8),
            darwin,
            speed,
            "ldp x20, x19, [x29, #-16]; add sp, sp, #4080",
        ),
        (slot(4080, 8), darwin, speed, from_x29),
        // `sp` moves by an amount the epilogue does not know.
        (slot(64, 64), darwin, speed, from_x29),
        (dynamic.to_owned(), darwin, speed, from_x29),
        (slot(16, 8), darwin, size, from_x29),
        (
            slot(16, 8),
            linux,
            speed,
            "ldr x19, [x29, #-16]; mov sp, x29",
        ),
    ] {
        assert_eq!(epilogue(&body, target, goal), expected, "{body}");
    }
}

#[test]
fn unused_entry_parameters_take_no_callee_saved_registers() {
    // Nine arguments, three read: the six unread ones would otherwise be
    // copied into callee-saved registers that the frame must save.
    let module = keel_ir::parse(
        "func @f(i64, i64, i64, i64, i64, i64, i64, i64, i64) -> i64 {
        block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64, v5: i64, v6: i64, v7: i64, v8: i64):
            v9 = iadd v0, v4
            v10 = iadd v9, v8
            return v10
        }",
    )
    .unwrap();
    for target in Target::NATIVE {
        for allocator in [AllocationTier::Fast, AllocationTier::Full] {
            let pipeline = CodegenPipeline {
                selector: &SelectionTier::Full,
                allocator: &allocator,
            };
            let asm = keel_codegen::compile_with_pipeline(&module, target, &pipeline).unwrap();
            for saved in ["rbx", "r12", "r13", "r14", "r15", "x19", "x20"] {
                assert!(
                    !asm.contains(saved),
                    "{target:?} {allocator:?} saves {saved}:\n{asm}"
                );
            }
        }
    }
}

/// Slots aligned above 16 get aligned addresses on AArch64, which rounds `sp`
/// down in the prologue. The C caller varies the incoming `sp` modulo 64, and
/// the cases cover stack arguments, which are addressed from x29, and dynamic
/// allocation, which addresses the frame from x19.
#[test]
fn slots_aligned_above_sixteen_have_aligned_addresses() {
    let source = "decl @check(ptr, ptr) -> i64
func @aligned(i64) -> i64 {
    ss0 = stack_slot 8, align 8
    ss1 = stack_slot 64, align 64
    ss2 = stack_slot 32, align 32
block0(v0: i64):
    v1 = stack_addr ss0
    store v0, v1
    v2 = stack_addr ss1
    v3 = stack_addr ss2
    store v0, v2
    v4 = call @check(v2, v3)
    v5 = load.i64 v1
    v6 = load.i64 v2
    v7 = iadd v4, v5
    v8 = iadd v7, v6
    return v8
}
func @many(i64, i64, i64, i64, i64, i64, i64, i64, i64, i64) -> i64 {
    ss0 = stack_slot 64, align 64
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64, v5: i64, v6: i64, v7: i64, v8: i64, v9: i64):
    v10 = stack_addr ss0
    store v9, v10
    v11 = call @check(v10, v10)
    v12 = load.i64 v10
    v13 = iadd v11, v12
    v14 = iadd v13, v8
    return v14
}
func @shared(i64) -> i64 {
    ss0 = stack_slot 64, align 64
    ss1 = stack_slot 8, align 8
    ss2 = stack_slot 16, align 16
block0(v0: i64):
    v1 = stack_addr ss0
    v2 = stack_addr ss1
    v3 = stack_addr ss2
    intrinsic lifetime_start(v1)
    store v0, v1
    v4 = call @check(v1, v1)
    v5 = load.i64 v1
    intrinsic lifetime_end(v1)
    intrinsic lifetime_start(v2)
    intrinsic lifetime_start(v3)
    store v0, v2
    store v0, v3
    v6 = call @check(v1, v3)
    v7 = load.i64 v2
    v8 = load.i64 v3
    intrinsic lifetime_end(v2)
    intrinsic lifetime_end(v3)
    v9 = iadd v4, v6
    v10 = iadd v9, v5
    v11 = iadd v10, v7
    v12 = iadd v11, v8
    return v12
}
func @dynamic(i64) -> i64 {
    ss0 = stack_slot 64, align 64
block0(v0: i64):
    v1 = intrinsic stack_alloc(v0)
    v2 = stack_addr ss0
    store v0, v2
    store v0, v1
    v3 = call @check(v2, v1)
    v4 = load.i64 v2
    v5 = load.i64 v1
    v6 = iadd v3, v4
    v7 = iadd v6, v5
    return v7
}
";
    let module = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let debug = keel_ir::parse(&format!("file f0 = \"frame.c\"\n{source}")).unwrap();
    let oracle = r#"
#include <alloca.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
long aligned(long), many(long, long, long, long, long, long, long, long, long, long), dynamic(long);
/* ss2 of shared, a 16-aligned slot, takes the bytes of its 64-aligned ss0. */
long shared(long);
/* Misalignment is reported as a large value, so sums cannot hide it. */
long check(void *a, void *b) {
    return ((uintptr_t)a & 63 ? 1000000 : 0) + ((uintptr_t)b & 15 ? 1000000 : 0);
}
static long run(int pad) {
    volatile char *p = alloca(pad + 1);
    p[0] = 0;
    return aligned(7) - 14 + many(0, 0, 0, 0, 0, 0, 0, 0, 5, 9) - 14 + dynamic(24) - 48 +
           shared(5) - 15;
}
int main(void) {
    for (int pad = 0; pad < 128; pad += 16)
        if (run(pad)) { fprintf(stderr, "pad %d: %ld\n", pad, run(pad)); return 1; }
    return 0;
}
"#;
    let dir = std::env::temp_dir().join(format!("keel-aligned-slots-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("oracle.c"), oracle).unwrap();
    for allocator in [AllocationTier::Fast, AllocationTier::Full] {
        for selector in [SelectionTier::Baseline, SelectionTier::Full] {
            let pipeline = CodegenPipeline {
                selector: &selector,
                allocator: &allocator,
            };
            for target in [Target::Aarch64AppleDarwin, Target::Aarch64LinuxGnu] {
                for m in [&module, &debug] {
                    let asm = keel_codegen::compile_with_pipeline(m, target, &pipeline).unwrap();
                    keel_asm::assemble_source_for(target, &asm).unwrap();
                }
            }
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            {
                let asm = keel_codegen::compile_with_pipeline(
                    &module,
                    Target::Aarch64AppleDarwin,
                    &pipeline,
                )
                .unwrap();
                assert!(asm.contains("and\tsp, x16, #0xffffffffffffffc0"), "{asm}");
                std::fs::write(dir.join("frame.s"), asm).unwrap();
                let status = std::process::Command::new("clang")
                    .arg(dir.join("oracle.c"))
                    .arg(dir.join("frame.s"))
                    .arg("-o")
                    .arg(dir.join("frame"))
                    .status()
                    .unwrap();
                assert!(status.success());
                let run = std::process::Command::new(dir.join("frame"))
                    .output()
                    .unwrap();
                assert!(
                    run.status.success(),
                    "{selector:?}/{allocator:?}: {}",
                    String::from_utf8_lossy(&run.stderr)
                );
            }
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn x86_register_only_wrapper_keeps_call_alignment_and_unwind_rows() {
    use keel_test_support::native_program;

    let source = "decl @probe(ptr, ptr) -> i64
func @wrapper(ptr, ptr, ptr) -> ptr local {
block0(v0:ptr, v1:ptr, v2:ptr):
    v3 = symbol_addr @wrapper
    v4 = call @probe(v0, v3)
    brif v4, block1, block2
block1:
    v8 = symbol_addr @wrapper
    v5 = call @probe(v0, v8)
    store v2, v1
    return v0
block2:
    v9 = symbol_addr @wrapper
    v6 = call @probe(v0, v9)
    store v1, v2
    return v0
}
func @expose() -> ptr {
block0:
    v0 = symbol_addr @wrapper
    return v0
}";
    let module = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let target = Target::X86_64LinuxGnu;
    let adapter = CallSiteAllocator {
        base: AllocationTier::Bounded,
    };
    let oracle = r#"
#include <stdlib.h>
#include <stdint.h>
#include <unwind.h>
static unsigned calls;
static _Unwind_Reason_Code check_frame(struct _Unwind_Context *ctx, void *ptr) {
    const uintptr_t ip = _Unwind_GetIP(ctx) - 1;
    uintptr_t *entry = ptr;
    if (ip >= *entry && ip - *entry < 160)
        *entry = 0;
    return _URC_NO_REASON;
}
long probe_impl(void *selector, void *wrapper) {
    uintptr_t entry = (uintptr_t)wrapper;
    _Unwind_Backtrace(check_frame, &entry);
    if (entry)
        abort();
    ++calls;
    return *(int *)selector;
}
extern void *expose(void);
int main(void) {
    void *(*wrapper)(void *, void **, void **) = expose();
    void *left = 0, *right = 0;
    int selector = 1;
    if (wrapper(&selector, &left, &right) != &selector || left != &right)
        return 1;
    selector = 0;
    if (wrapper(&selector, &left, &right) != &selector || right != &left)
        return 2;
    return calls == 4 ? 0 : 3;
}
"#;
    let probe = r#"
.text
.globl probe
.type probe,@function
probe:
    mov %rsp, %rax
    and $15, %eax
    cmp $8, %eax
    jne 1f
    jmp probe_impl
1:  ud2
.section .note.GNU-stack,"",@progbits
"#;
    for allocator in [&AllocationTier::Bounded as &dyn RegisterAllocator, &adapter] {
        let pipeline = CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator,
        };
        let request = keel_codegen::Request::new(target, pipeline);
        let text = request.text(&module).unwrap();
        let body = text
            .split_once("\"wrapper\":\n")
            .unwrap()
            .1
            .split_once(".Lwrapper_end:")
            .unwrap()
            .0;
        assert!(!body.contains("rbp"), "{body}");
        assert_eq!(body.matches("push\t").count(), 3, "{body}");
        assert_eq!(body.matches("pop\t").count(), 6, "{body}");
        assert!(body.contains(".cfi_def_cfa_offset 32"), "{body}");

        let framed = source.replace(
            "    v3 = symbol_addr @wrapper",
            "    v7 = intrinsic frame_address()\n    v3 = symbol_addr @wrapper",
        );
        let framed = request.text(&keel_ir::parse(&framed).unwrap()).unwrap();
        assert!(
            framed
                .split_once("\"wrapper\":\n")
                .unwrap()
                .1
                .contains("push\trbp")
        );

        let program = request.program(&module).unwrap();
        let object = keel_asm::assemble_program_for(target, &program).unwrap();
        assert_eq!(
            object,
            keel_asm::assemble_source_for(target, &text).unwrap()
        );

        native_program!(format!("x86-register-only-wrapper-{}", allocator.name()))
            .file("oracle.c", oracle)
            .file("probe.S", probe)
            .file("wrapper.o", object)
            .link(["-O2", "oracle.c", "probe.S", "wrapper.o"])
            .check();
    }
}

#[test]
fn x86_size_recenters_unobserved_frames_and_unwinds_past_them() {
    use keel_test_support::{native, native_program};
    use std::fmt::Write;

    let mut source = String::from(
        "decl @walk(ptr) -> i64\nfunc @frame_window(i64) -> i64 {\n ss0 = stack_slot 640, align 16\nblock0(v0: i64):\n v1 = stack_addr ss0\n",
    );
    for i in 0..8 {
        let offset = 288 + 8 * i;
        let constant = 2 + 3 * i;
        let address = constant + 1;
        let value = constant + 2;
        writeln!(
            source,
            " v{constant} = iconst.i64 {offset}\n v{address} = ptradd v1, v{constant}\n v{value} = iadd v0, v{constant}\n store volatile v{value}, v{address}",
        )
        .unwrap();
    }
    source.push_str(
        " v32 = iconst.i64 32\n v26 = intrinsic stack_alloc(v32)\n store volatile v0, v26\n v27 = call @walk(v1)\n v28 = load.i64 volatile v3\n v29 = load.i64 volatile v24\n v30 = iadd v28, v29\n v31 = iadd v27, v30\n return v31\n}\n",
    );
    let target = Target::X86_64LinuxGnu;
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Compact,
    };
    let mut options = keel_codegen::EmissionOptions::default();
    options.goal = keel_codegen::CodegenGoal::Size;
    let request = keel_codegen::Request::new(target, pipeline).emission(options);
    let module = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let text = request.text(&module).unwrap();
    assert!(text.contains("lea\trbp, [rsp + -"), "{text}");
    assert!(text.contains(".cfi_def_cfa 6,"), "{text}");
    assert!(text.contains(".cfi_def_cfa 7, 8"), "{text}");

    let explicit_frame = source.replace("-> i64 {", "-> i64 frame_pointer {");
    let explicit = request
        .text(&keel_ir::parse(&explicit_frame).unwrap())
        .unwrap();
    assert!(explicit.contains("mov\trbp, rsp"), "{explicit}");

    let bytes = keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap();
    assert_eq!(bytes, keel_asm::assemble_source_for(target, &text).unwrap());
    if !native::active() {
        return;
    }

    let oracle = r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdint.h>
#include <stdlib.h>
#include <unwind.h>
extern long frame_window(long);
int main(void);
static _Unwind_Reason_Code check(struct _Unwind_Context *ctx, void *data) {
    Dl_info info;
    uintptr_t ip = _Unwind_GetIP(ctx);
    if (ip && dladdr((void *)(ip - 1), &info)) {
        if (info.dli_saddr == (void *)frame_window) *(unsigned *)data |= 1;
        if (info.dli_saddr == (void *)main) *(unsigned *)data |= 2;
    }
    return _URC_NO_REASON;
}
long walk(const long *slot) {
    for (int i = 0; i < 8; ++i)
        if (slot[36 + i] != 7 + 288 + 8 * i) abort();
    unsigned seen = 0;
    _Unwind_Backtrace(check, &seen);
    if (seen != 3) abort();
    return 7;
}
int main(void) {
    return frame_window(7) != 653;
}
"#;
    native_program!("x86-recentered-frame")
        .file("oracle.c", oracle)
        .file("window.o", bytes)
        .link(["-O2", "-rdynamic", "oracle.c", "window.o", "-ldl"])
        .check();
}
