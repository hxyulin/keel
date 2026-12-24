use keel_codegen::{
    CodegenPipeline,
    regalloc::{Pools, RegisterAllocator},
};
use keel_codegen::{SelectionTier, regalloc::AllocationTier};
use keel_test_support::native_program;

const SOURCE: &str = r#"
func @plain(i64) -> i64 {
entry(v0:i64):
 asm "nop", "~{memory},~{cc}"()
 v1 = iconst.i64 7
 v2 = iadd v0, v1
 return v2
}
func @clobber(i64, i64) -> i64 {
entry(v0:i64, v1:i64):
 asm "xorq %%rcx, %%rcx; xorq %%rbx, %%rbx; xorq %%r12, %%r12", "~{rcx},~{rbx},~{r12},~{cc}"()
 v2 = iadd v0, v1
 return v2
}
func @tied_live(i64, i64) -> i64 {
entry(v0:i64, v1:i64):
 v2 = asm "addq %q2, %q0", "=r,0,r,~{cc}"(v0, v1) -> i64
 v3 = iadd v0, v1
 v4 = iadd v2, v3
 return v4
}
func @memory(ptr, i64) -> i64 {
entry(v0:ptr, v1:i64):
 asm "addq %q1, %0", "mreadwrite,r,~{cc}"(v0, v1)
 v2 = load.i64 v0
 v3 = iadd v1, v2
 return v3
}
func @equal(i64, i64) -> i64 {
entry(v0:i64, v1:i64):
 v2 = asm "cmpq %q1, %q2", "=@ccz,r,r,~{cc}"(v0, v1) -> i8
 v3 = uext.i64 v2
 v4 = iadd v0, v1
 v5 = iadd v3, v4
 return v5
}
func @constant_live(i64) -> i64 {
entry(v0:i64):
 v1 = iconst.i64 1234605616436508552
 v2 = asm "addq %q2, %q0", "=r,0,r,~{cc}"(v0, v1) -> i64
 v3 = iadd v1, v2
 return v3
}
"#;

/// Links a clobber object with the C harness and the callee-saved register
/// observer, then runs it on x86-64 Linux or exports it.
fn clobber_program(name: &str, object: Vec<u8>) {
    native_program!(name)
        .file("harness.c", include_str!("x86_asm_clobbers/harness.c"))
        .file("observer.S", include_str!("x86_asm_clobbers/observer.S"))
        .file("clobber.o", object)
        .link(["-O2", "harness.c", "observer.S", "clobber.o"])
        .check();
}

#[test]
fn selective_preservation_keeps_transport_parity_and_exports_runtime_cases() {
    for selector in [
        SelectionTier::Baseline,
        SelectionTier::Trees,
        SelectionTier::Full,
    ] {
        for allocator in [AllocationTier::Fast, AllocationTier::Full] {
            for spilled in [false, true] {
                let (bytes, text) = compile(selector, &allocator, spilled);
                let plain = text
                    .split_once("\"plain\":\n")
                    .unwrap()
                    .1
                    .split_once(".Lplain_end:")
                    .unwrap()
                    .0;
                assert!(plain.contains("nop"), "{plain}");
                assert!(
                    !plain.contains("push r12") && !plain.contains("push rbx"),
                    "operand-free asm must not force callee saves: {plain}"
                );
                if !spilled {
                    assert!(
                        !plain.contains("[rbp -"),
                        "operand-free asm must not allocate staging: {plain}"
                    );
                }
                let clobber = text
                    .split_once("\"clobber\":\n")
                    .unwrap()
                    .1
                    .split_once(".Lclobber_end:")
                    .unwrap()
                    .0;
                assert!(
                    !clobber.contains("push r13")
                        && !clobber.contains("push r14")
                        && !clobber.contains("push r15"),
                    "undeclared callee saves: {clobber}"
                );
                clobber_program(&format!("{selector:?}-{allocator:?}-{spilled}"), bytes);
            }
        }
    }
}

#[test]
fn size_memory_flag_asm_branches_and_preserves_live_inputs() {
    use keel_codegen::{CodegenGoal, EmissionOptions, Request, Target};

    let source = r#"
func @bit_test(ptr, i64) -> i64 {
entry(v0: ptr, v1: i64):
 v2 = asm " btq  %2,%1\n\t/* output condition code c*/\n", "=@ccb,m,rI,~{memory}"(v0, v1) -> i8
 v3 = uext.i64 v2
 v4 = iadd v1, v3
 return v4
}
func @bit_test_branch(ptr, i64) -> i64 {
entry(v0: ptr, v1: i64):
 v2 = iconst.i64 1
 v3 = iadd v1, v2
 v5 = iconst.i8 0
 v4 = asm "btq %2,%1", "=@ccb,m,rI,~{memory}"(v0, v1) -> i8
 v6 = icmp.eq v4, v5
 brif v6, done(v1), done(v3)
done(v7: i64):
 return v7
}
func @subtract_and_select(ptr, i32, i64, i64) -> i64 {
entry(v0: ptr, v1: i32, v2: i64, v3: i64):
 v4 = asm "subl %2, %1", "=@cce,mreadwrite,re,~{memory}"(v0, v1) -> i8
 brif v4, done(v2), done(v3)
done(v5: i64):
 return v5
}
"#;
    let module = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let empty = Pools {
        caller_saved: &[],
        callee_saved: &[],
        float_caller_saved: &[],
        float_callee_saved: &[],
    };
    let target = Target::X86_64LinuxGnu;
    let mut options = EmissionOptions::default();
    options.goal = CodegenGoal::Size;
    for (name, pools) in [
        ("registers", &keel_codegen::x86_64::REGISTERS),
        ("spills", &empty),
    ] {
        let request = Request::new(
            target,
            CodegenPipeline {
                selector: &SelectionTier::Full,
                allocator: &AllocationTier::Compact,
            },
        )
        .emission(options)
        .pools(pools);
        let text = request.text(&module).unwrap();
        assert!(
            text.lines()
                .any(|line| line.contains("setb") && !line.contains("ptr")),
            "{text}"
        );
        let (_, branch) = text.split_once("\"bit_test_branch\":").unwrap();
        let (branch, _) = branch.split_once(".size").unwrap();
        assert!(
            branch.contains("\tjae\t") || branch.contains("\tjb\t"),
            "{branch}"
        );
        assert!(
            !branch.contains("\tset") && !branch.contains("\ttest"),
            "{branch}"
        );
        let (_, subtract) = text.split_once("\"subtract_and_select\":").unwrap();
        let (subtract, _) = subtract.split_once(".size").unwrap();
        assert!(
            subtract.contains("\tje\t") || subtract.contains("\tjne\t"),
            "{subtract}"
        );
        assert!(
            !subtract.contains("\tset") && !subtract.contains("\ttest"),
            "{subtract}"
        );
        let bytes =
            keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap();
        assert_eq!(bytes, keel_asm::assemble_source_for(target, &text).unwrap());
        native_program!(name)
            .file("bit.o", bytes)
            .file(
                "driver.c",
                "\
extern long bit_test(unsigned long *, long);
extern long bit_test_branch(unsigned long *, long);
extern long subtract_and_select(int *, int, long, long);
int main(void) {
    unsigned long words[] = {1UL << 63, 1};
    for (long bit = -64; bit < 64; ++bit)
        if (bit_test_branch(words + 1, bit) != bit_test(words + 1, bit)) return 1;
    int counters[] = {9, 7};
    if (subtract_and_select(counters, 2, 119, 121) != 121 || counters[0] != 7 ||
        subtract_and_select(counters, 7, 119, 121) != 119 || counters[0] != 0 ||
        counters[1] != 7) return 1;
    return !(bit_test(words, 0) == 0 && bit_test(words, 63) == 64 &&
             bit_test(words, 64) == 65 && bit_test(words, 65) == 65 &&
             bit_test(words + 1, -1) == 0);
}",
            )
            .link(["driver.c", "bit.o"])
            .check();
    }
}

#[test]
fn size_asm_materializes_only_the_register_uses_of_literals() {
    use keel_codegen::{CodegenGoal, EmissionOptions, Request, Target};

    let source = r#"
func @literal_immediate() -> i64 {
entry:
 v0 = iconst.i64 19
 v1 = asm "movq %1, %0", "=r,rI"(v0) -> i64
 return v1
}
func @literal_mixed() -> i64 {
entry:
 v0 = iconst.i64 19
 v1 = asm "leaq %c2(%1), %0", "=r,r,rI"(v0, v0) -> i64
 return v1
}
"#;
    let module = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let target = Target::X86_64LinuxGnu;
    let mut options = EmissionOptions::default();
    options.goal = CodegenGoal::Size;
    let request = Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Compact,
        },
    )
    .emission(options);
    let text = request.text(&module).unwrap();
    let (_, immediate) = text.split_once("\"literal_immediate\":").unwrap();
    let (immediate, _) = immediate.split_once(".Lliteral_immediate_end:").unwrap();
    assert!(immediate.contains("movq $19,"), "{immediate}");
    assert!(
        !immediate.lines().any(|line| line.ends_with(", 19")),
        "{immediate}"
    );
    let bytes = keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap();
    assert_eq!(bytes, keel_asm::assemble_source_for(target, &text).unwrap());
    native_program!("literal-immediate")
        .file("literal.o", bytes)
        .file(
            "driver.c",
            "long literal_immediate(void), literal_mixed(void);\n\
             int main(void) { return literal_immediate() != 19 || literal_mixed() != 38; }",
        )
        .link(["driver.c", "literal.o"])
        .check();
}

#[test]
fn size_scalar_inputs_swap_fixed_registers_from_preserved_homes() {
    use keel_codegen::{CodegenGoal, EmissionOptions, Request, Target};

    let source = r#"
func @fixed_swap(i64, i64) -> i64 {
entry(v0:i64, v1:i64):
 v2 = asm "subq %q2, %q0", "={rdi},0,{rsi},~{cc}"(v1, v0) -> i64
 v3 = iadd v2, v1
 return v3
}
"#;
    let module = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let target = Target::X86_64LinuxGnu;
    let mut options = EmissionOptions::default();
    options.goal = CodegenGoal::Size;
    let allocator = keel_codegen::regalloc::CallSiteAllocator {
        base: AllocationTier::Compact,
    };
    let request = Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &allocator,
        },
    )
    .emission(options);
    let text = request.text(&module).unwrap();
    assert!(
        text.contains("mov\trdi, qword ptr") && text.contains("mov\trsi, qword ptr"),
        "{text}"
    );
    let object =
        keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap();
    assert_eq!(
        object,
        keel_asm::assemble_source_for(target, &text).unwrap()
    );
    native_program!("size-asm-fixed-swap")
        .file("fixed.o", object)
        .file(
            "oracle.c",
            "\
extern unsigned long fixed_swap(unsigned long, unsigned long);
int main(void) {
    return !(fixed_swap(2, 17) == 32 && fixed_swap(~0UL, 0) == 1);
}",
        )
        .link(["oracle.c", "fixed.o"])
        .check();
}

#[test]
fn speed_asm_operands_use_their_allocated_registers() {
    use keel_codegen::{Request, Target};

    let source = r#"
func @select(i32, i32, ptr, ptr) -> ptr {
entry(v0:i32, v1:i32, v2:ptr, v3:ptr):
 v4 = asm "cmpl %1, %2; cmovaq %3, %0", "=r,r,r,r,0,~{cc}"(v0, v1, v3, v2) -> ptr
 return v4
}
func @tied_input_stays_live(i64, i64) -> i64 {
entry(v0:i64, v1:i64):
 v2 = asm "subq %q2, %q0", "=r,0,r,~{cc}"(v0, v1) -> i64
 v3 = imul v0, v1
 v4 = iadd v2, v3
 return v4
}
func @tied_and_plain_share_a_value(i64) -> i64 {
entry(v0:i64):
 v1 = asm "addq $1, %q0; addq %q2, %q0", "=&r,0,r,~{cc}"(v0, v0) -> i64
 return v1
}
func @exchange(i64, i64) -> i64 {
entry(v0:i64, v1:i64):
 v2, v3 = asm "xchgq %q0, %q1", "=r,=r,1,0"(v0, v1) -> (i64, i64)
 v4 = isub v2, v3
 return v4
}
func @early(i64, i64) -> i64 {
entry(v0:i64, v1:i64):
 v2 = asm "movq $5, %q0; addq %q1, %q0; xorq %q2, %q0", "=&r,r,r,~{cc}"(v0, v1) -> i64
 return v2
}
func @fixed_pair(i64, i64) -> i64 {
entry(v0:i64, v1:i64):
 v2, v3 = asm "mulq %q3", "={rax},={rdx},0,r,~{cc}"(v0, v1) -> (i64, i64)
 v4 = isub v3, v2
 return v4
}
func @flag_and_clobbers(i64, i64) -> i64 {
entry(v0:i64, v1:i64):
 v2, v3 = asm "xorl %%eax, %%eax; xorl %%ecx, %%ecx; subq %q3, %q0", "=r,=@ccb,0,r,~{rax},~{rcx},~{cc}"(v0, v1) -> (i64, i8)
 v4 = uext.i64 v3
 v5 = iadd v2, v4
 v6 = iadd v5, v1
 return v6
}
"#;
    let module = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let empty = Pools {
        caller_saved: &[],
        callee_saved: &[],
        float_caller_saved: &[],
        float_callee_saved: &[],
    };
    let target = Target::X86_64LinuxGnu;
    for (name, pools) in [
        ("speed-asm-registers", &keel_codegen::x86_64::REGISTERS),
        ("speed-asm-spills", &empty),
    ] {
        let request = Request::new(
            target,
            CodegenPipeline {
                selector: &SelectionTier::Full,
                allocator: &AllocationTier::Full,
            },
        )
        .pools(pools);
        let text = request.text(&module).unwrap();
        if name == "speed-asm-registers" {
            assert!(!text.contains("qword ptr ["), "{text}");
        }
        let object =
            keel_asm::assemble_program_for(target, &request.program(&module).unwrap()).unwrap();
        assert_eq!(
            object,
            keel_asm::assemble_source_for(target, &text).unwrap()
        );
        native_program!(name)
            .file("operands.o", object)
            .file(
                "driver.c",
                "\
typedef unsigned long u;
extern char *select(unsigned, unsigned, char *, char *);
extern u tied_input_stays_live(u, u), tied_and_plain_share_a_value(u), exchange(u, u);
extern u early(u, u), fixed_pair(u, u), flag_and_clobbers(u, u);
int main(void) {
    const u values[] = {0, 1, 7, 1UL << 63, ~0UL, 0x9e3779b97f4a7c15};
    char bytes[2];
    if (select(1, 2, bytes, bytes + 1) != bytes + 1 || select(2, 1, bytes, bytes + 1) != bytes)
        return 1;
    for (int i = 0; i < 6; ++i)
        for (int j = 0; j < 6; ++j) {
            u x = values[i], y = values[j];
            unsigned __int128 product = (unsigned __int128)x * y;
            if (tied_input_stays_live(x, y) != x - y + x * y) return 2;
            if (tied_and_plain_share_a_value(x) != 2 * x + 1) return 3;
            if (exchange(x, y) != x - y) return 4;
            if (early(x, y) != ((x + 5) ^ y)) return 5;
            if (fixed_pair(x, y) != (u)(product >> 64) - (u)product) return 6;
            if (flag_and_clobbers(x, y) != x + (x < y)) return 7;
        }
    return 0;
}",
            )
            .link(["driver.c", "operands.o"])
            .check();
    }
}

struct RematConstants;
impl RegisterAllocator for RematConstants {
    fn name(&self) -> &'static str {
        "asm-clobber-remat"
    }
    fn allocate(
        &self,
        input: &keel_codegen::regalloc::AllocationInput<'_>,
    ) -> keel_codegen::regalloc::Allocation {
        use keel_ir::EntityRef;
        let mut allocation = AllocationTier::Fast.allocate(input);
        for (_, inst) in input.func.layout_insts() {
            if matches!(input.func.inst_data(inst), keel_ir::InstData::Iconst { .. }) {
                for &value in input.func.inst_results(inst) {
                    allocation.locs[0][value.index()] =
                        Some(keel_codegen::regalloc::Loc::Remat(value));
                }
            }
        }
        allocation
    }
}

struct CalleeHomes;
impl RegisterAllocator for CalleeHomes {
    fn name(&self) -> &'static str {
        "asm-clobber-callee-homes"
    }
    fn allocate(
        &self,
        input: &keel_codegen::regalloc::AllocationInput<'_>,
    ) -> keel_codegen::regalloc::Allocation {
        let pools = Pools {
            caller_saved: &[],
            callee_saved: &[3, 12],
            float_caller_saved: &[],
            float_callee_saved: &[],
        };
        AllocationTier::Fast.allocate(&keel_codegen::regalloc::AllocationInput {
            pools: &pools,
            ..*input
        })
    }
}

#[test]
fn staging_preserves_rematerialized_inputs_and_live_clobbered_homes() {
    for selector in [
        SelectionTier::Baseline,
        SelectionTier::Trees,
        SelectionTier::Full,
    ] {
        for allocator in [&RematConstants as &dyn RegisterAllocator, &CalleeHomes] {
            let (bytes, _) = compile(selector, allocator, false);
            clobber_program(&format!("{selector:?}-{}", allocator.name()), bytes);
        }
    }
}

fn compile(
    selector: SelectionTier,
    allocator: &dyn RegisterAllocator,
    spilled: bool,
) -> (Vec<u8>, String) {
    compile_source(SOURCE, selector, allocator, spilled, Default::default())
}

fn compile_source(
    source: &str,
    selector: SelectionTier,
    allocator: &dyn RegisterAllocator,
    spilled: bool,
    features: keel_asm_ir::x86::Features,
) -> (Vec<u8>, String) {
    let mut module = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    if selector == SelectionTier::Full {
        keel_opt::optimize(&mut module).unwrap();
    }
    let selector = keel_codegen::x86_features::FeatureSelector {
        inner: &selector,
        features,
    };
    let pipeline = CodegenPipeline {
        selector: &selector,
        allocator,
    };
    let empty = Pools {
        caller_saved: &[],
        callee_saved: &[],
        float_caller_saved: &[],
        float_callee_saved: &[],
    };
    let pools = if spilled {
        &empty
    } else {
        &keel_codegen::x86_64::REGISTERS
    };
    let text = keel_codegen::x86_64::compile_with_pipeline(&module, pools, &pipeline).unwrap();
    let program =
        keel_codegen::x86_64::compile_program_with_pipeline(&module, pools, &pipeline).unwrap();
    let bytes = keel_asm::x86::assemble_program_object_with_features(&program, features).unwrap();
    assert_eq!(
        bytes,
        keel_asm::x86::assemble_object_with_features(&text, features).unwrap()
    );
    let mut chunks = keel_asm_ir::Program::default();
    keel_codegen::x86_64::compile_program_chunks_with_pipeline(
        &module,
        pools,
        &pipeline,
        &mut |p| chunks.append(p),
    )
    .unwrap();
    assert_eq!(
        bytes,
        keel_asm::x86::assemble_program_object_with_features(&chunks, features).unwrap()
    );
    (bytes, text)
}

fn simd_source() -> String {
    let mut source = String::new();
    for (name, ty, instruction) in [
        ("simd_f32", "f32", "addss %1,%0"),
        ("simd_f64", "f64", "addsd %1,%0"),
        ("simd_64", "i32x2", "paddd %1,%0"),
        ("simd_128", "i32x4", "paddd %1,%0"),
        ("simd_256", "i32x8", "vpaddd %1,%0,%0"),
        ("simd_barrier", "i32x4", "/* opaque %0 */"),
    ] {
        source += &format!(
            "func @{name}(ptr,ptr,ptr) {{\nentry(v0:ptr,v1:ptr,v2:ptr):\n v3 = load.{ty} align 1 v0\n v4 = asm \"{instruction}\", \"=w,0,~{{xmm4}},~{{memory}},~{{cc}}\"(v3) -> {ty}\n store align 1 v4,v1\n store align 1 v3,v2\n return\n}}\n"
        );
    }
    source += "func @simd_clobber(ptr,ptr,ptr) {\nentry(v0:ptr,v1:ptr,v2:ptr):\n v3 = load.i32x8 align 1 v0\n asm \"vpxor %%ymm4,%%ymm4,%%ymm4\", \"~{ymm4},~{memory}\"()\n store align 1 v3,v1\n store align 1 v3,v2\n return\n}\n";
    source += "func @simd_mixed(ptr,ptr,ptr) {\nentry(v0:ptr,v1:ptr,v2:ptr):\n v3 = load.f32 align 1 v0\n v4 = load.f64 align 1 v0\n v5 = load.i32x8 align 1 v0\n v6 = load.i64 align 1 v0\n v7,v8,v9,v10 = asm \"/*mixed %0 %1 %2 %3*/\", \"=w,=w,=w,=r,0,1,2,3,~{memory}\"(v3,v4,v5,v6) -> (f32,f64,i32x8,i64)\n store align 1 v7,v1\n store align 1 v3,v2\n v11 = iconst.i64 8\n v12 = ptradd v1,v11\n v13 = ptradd v2,v11\n store align 1 v8,v12\n store align 1 v4,v13\n v14 = iconst.i64 16\n v15 = ptradd v1,v14\n v16 = ptradd v2,v14\n store align 1 v9,v15\n store align 1 v5,v16\n v17 = iconst.i64 48\n v18 = ptradd v1,v17\n v19 = ptradd v2,v17\n store align 1 v10,v18\n store align 1 v6,v19\n return\n}\n";
    source
}

struct SimdClobberHome;
impl RegisterAllocator for SimdClobberHome {
    fn name(&self) -> &'static str {
        "simd-clobbered-home"
    }
    fn allocate(
        &self,
        input: &keel_codegen::regalloc::AllocationInput<'_>,
    ) -> keel_codegen::regalloc::Allocation {
        let pools = Pools {
            float_caller_saved: if input.pools.float_caller_saved.is_empty() {
                &[]
            } else {
                &[4]
            },
            ..*input.pools
        };
        AllocationTier::Full.allocate(&keel_codegen::regalloc::AllocationInput {
            pools: &pools,
            ..*input
        })
    }
}

#[test]
fn simd_operands_preserve_live_values_spills_and_upper_halves() {
    use keel_codegen::x86_features::{CpuLevel, Features};
    for selector in [SelectionTier::Baseline, SelectionTier::Full] {
        for allocator in [
            &AllocationTier::Fast as &dyn RegisterAllocator,
            &AllocationTier::Full,
            &SimdClobberHome,
        ] {
            for spilled in [false, true] {
                let (object, text) = compile_source(
                    &simd_source(),
                    selector,
                    allocator,
                    spilled,
                    Features::for_level(CpuLevel::V3),
                );
                assert!(text.contains("opaque %xmm"), "{text}");
                assert!(text.contains("vpaddd %ymm"), "{text}");
                native_program!(format!("{selector:?}-{}-{spilled}", allocator.name()))
                    .requires(&["avx2"])
                    .file("runner.c", include_str!("x86_asm_clobbers/simd_runner.c"))
                    .file("simd.o", object)
                    .link(["-O2", "runner.c", "simd.o"])
                    .check();
            }
        }
    }
}

#[test]
fn simd_register_constraints_reject_overlap_mismatched_ties_and_bad_views() {
    let module = |constraints: &str, template: &str, output: &str| {
        keel_ir::parse(&format!("func @f(i32x4) -> {output} {{\nentry(v0:i32x4):\n v1 = asm \"{template}\", \"{constraints}\"(v0) -> {output}\n return v1\n}}" )).unwrap()
    };
    for (constraints, template, message) in [
        ("=&{xmm0},{xmm0}", "", "overlaps"),
        ("={xmm0},0,~{ymm0}", "", "overlaps"),
        ("={xmm16},0", "", "reserved"),
        ("=w,0", "%q0", "SIMD register modifier"),
        ("=w,0", "%t0", "256-bit operand"),
    ] {
        let m = module(constraints, template, "i32x4");
        keel_ir::verify_module(&m).unwrap();
        let error = keel_codegen::x86_64::compile(&m).unwrap_err();
        assert!(
            error.to_string().contains(message),
            "{constraints}: {error}"
        );
    }
    for constraints in ["={r16},0", "=r,0,~{r16}"] {
        let m = keel_ir::parse(&format!("func @g(i64) -> i64 {{\nentry(v0:i64):\n v1 = asm \"\", \"{constraints}\"(v0) -> i64\n return v1\n}}")).unwrap();
        keel_ir::verify_module(&m).unwrap();
        assert!(
            keel_codegen::x86_64::compile(&m)
                .unwrap_err()
                .to_string()
                .contains("reserved")
        );
    }
    let m = module("=w,0", "", "f32x4");
    assert!(keel_ir::verify_module(&m).is_err());
    let m = module("=&{xmm0},0", "", "i32x4");
    keel_ir::verify_module(&m).unwrap();
    keel_codegen::x86_64::compile(&m).unwrap();
    let m = keel_ir::parse(&simd_source()).unwrap();
    assert!(
        keel_codegen::x86_64::compile(&m).is_err(),
        "256-bit operands require AVX"
    );
}

#[test]
fn unique_operand_encodes_the_module_function_index() {
    // Only the later functions have inline assembly, at the same instruction
    // index, so their `%=` values must differ by module position alone.
    let source = r##"
func @none(i64) -> i64 {
entry(v0:i64):
 return v0
}
func @first() {
entry:
 asm "# id %=", ""()
 return
}
func @second() {
entry:
 asm "# id %=", ""()
 return
}
"##;
    let module = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let text = keel_codegen::compile(&module, keel_codegen::Target::X86_64LinuxGnu).unwrap();
    for index in [1u64, 2] {
        assert!(text.contains(&format!("# id {}\n", index << 32)), "{text}");
    }
}

fn zmm_source() -> String {
    let mut source = String::new();
    for (name, ty, template, constraints) in [
        ("zmm_add", "i32x16", "vpaddd %1,%0,%0", "=w,0"),
        (
            "zmm_fixed",
            "i32x16",
            "vpaddd %1,%0,%0",
            "={zmm31},0,~{xmm16}",
        ),
        (
            "zmm_early",
            "i32x16",
            "vpaddd %1,%1,%0",
            "=&{zmm31},{zmm16}",
        ),
        (
            "high_xmm",
            "i32x4",
            "vmovdqa64 %%zmm16,%%zmm31",
            "={xmm31},{xmm16}",
        ),
        (
            "high_ymm",
            "i32x8",
            "vmovdqa64 %%zmm16,%%zmm31",
            "={ymm31},{ymm16}",
        ),
    ] {
        source += &format!(
            "func @{name}(ptr,ptr,ptr) target_features(\"avx512f\") {{\nentry(v0:ptr,v1:ptr,v2:ptr):\n v3 = load.{ty} align 1 v0\n v4 = asm \"{template}\", \"{constraints}\"(v3) -> {ty}\n store align 1 v4,v1\n store align 1 v3,v2\n return\n}}\n"
        );
    }
    for (name, template, clobber) in [
        ("zmm_xmm_clobber", "pxor %%xmm4,%%xmm4", "xmm4"),
        ("zmm_ymm_clobber", "vxorps %%ymm4,%%ymm4,%%ymm4", "ymm4"),
        ("zmm_zmm_clobber", "vpxord %%zmm4,%%zmm4,%%zmm4", "zmm4"),
    ] {
        source += &format!(
            "func @{name}(ptr,ptr,ptr) target_features(\"avx512f\") {{\nentry(v0:ptr,v1:ptr,v2:ptr):\n v3 = load.i32x16 align 1 v0\n asm \"{template}\", \"~{{{clobber}}}\"()\n store align 1 v3,v1\n store align 1 v3,v2\n return\n}}\n"
        );
    }
    source += "func @zmm_mixed(ptr,ptr,ptr) target_features(\"avx512f\") {\nentry(v0:ptr,v1:ptr,v2:ptr):\n v3 = load.i32x4 align 1 v0\n v4 = load.i32x8 align 1 v0\n v5 = load.i32x16 align 1 v0\n v6,v7,v8 = asm \"/* mixed %x0 %t1 %g2 */\", \"={xmm0},={ymm1},={zmm31},0,1,2,~{xmm16},~{ymm17},~{zmm18}\"(v3,v4,v5) -> (i32x4,i32x8,i32x16)\n store align 1 v6,v1\n store align 1 v3,v2\n v9 = iconst.i64 16\n v10 = ptradd v1,v9\n v11 = ptradd v2,v9\n store align 1 v7,v10\n store align 1 v4,v11\n v12 = iconst.i64 48\n v13 = ptradd v1,v12\n v14 = ptradd v2,v12\n store align 1 v8,v13\n store align 1 v5,v14\n return\n}\n";
    source
}

#[test]
fn zmm_inline_asm_exact_transport_high_registers_and_aliases() {
    use keel_codegen::x86_features::Features;
    let features = Features::NONE.with_features("avx512f").unwrap();
    assert!(!features.avx512vl && !features.avx2);
    let dir = std::env::temp_dir().join(format!("keel-zmm-asm-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("runner.c"),
        include_str!("x86_asm_clobbers/zmm_runner.c"),
    )
    .unwrap();
    for selector in [SelectionTier::Baseline, SelectionTier::Full] {
        for allocator in [
            &AllocationTier::Fast as &dyn RegisterAllocator,
            &AllocationTier::Full,
            &SimdClobberHome,
        ] {
            for spilled in [false, true] {
                let (object, text) =
                    compile_source(&zmm_source(), selector, allocator, spilled, features);
                assert!(text.contains("zmm31") && text.contains("zmm16"), "{text}");
                let name = format!("{selector:?}-{}-{spilled}", allocator.name());
                let object_path = dir.join(format!("{name}.o"));
                std::fs::write(&object_path, object).unwrap();
                #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
                if std::is_x86_feature_detected!("avx512f") {
                    let executable = dir.join(name);
                    let linked = std::process::Command::new("cc")
                        .arg(dir.join("runner.c"))
                        .arg(object_path)
                        .arg("-o")
                        .arg(&executable)
                        .output()
                        .unwrap();
                    assert!(
                        linked.status.success(),
                        "{}",
                        String::from_utf8_lossy(&linked.stderr)
                    );
                    let output = std::process::Command::new(executable).output().unwrap();
                    assert!(
                        output.status.success(),
                        "{selector:?}/{} spilled={spilled}: {output:?}",
                        allocator.name()
                    );
                }
            }
        }
    }
}

#[test]
fn zmm_inline_asm_rejects_feature_and_register_alias_conflicts() {
    for (constraints, ty, template) in [
        ("=&{zmm31},{xmm31}", "i32x16", ""),
        ("={zmm31},0,~{ymm31}", "i32x16", ""),
        ("={zmm16},={xmm16},0", "i32x16", ""),
        ("=w,0", "i32x4", "%g0"),
    ] {
        let results = if constraints.contains("},=") {
            format!("v1,v2 = asm \"{template}\", \"{constraints}\"(v0) -> ({ty},{ty})")
        } else {
            format!("v1 = asm \"{template}\", \"{constraints}\"(v0) -> {ty}")
        };
        let module = keel_ir::parse(&format!("func @bad({ty}) target_features(\"avx512f\") {{\nentry(v0:{ty}):\n {results}\n return\n}}\n")).unwrap();
        keel_ir::verify_module(&module).unwrap();
        assert!(
            keel_codegen::x86_64::compile(&module).is_err(),
            "{constraints}"
        );
    }
    // An enabled sibling cannot grant permissions to a baseline or locally
    // disabled function, including an asm with no typed vector operands.
    for attrs in ["", "target_features(\"-avx512f\")"] {
        for clobber in ["xmm16", "ymm31", "zmm31"] {
            let module = keel_ir::parse(&format!("func @enabled() target_features(\"avx512f\") {{\nentry:\n return\n}}\nfunc @bad() {attrs} {{\nentry:\n asm \"\", \"~{{{clobber}}}\"()\n return\n}}\n")).unwrap();
            assert!(keel_codegen::x86_64::compile(&module).is_err());
            if !attrs.is_empty() {
                let features = keel_codegen::x86_features::Features::NONE
                    .with_features("avx512f")
                    .unwrap();
                let selector = keel_codegen::x86_features::FeatureSelector {
                    inner: &SelectionTier::Full,
                    features,
                };
                let pipeline = CodegenPipeline {
                    selector: &selector,
                    allocator: &AllocationTier::Full,
                };
                assert!(
                    keel_codegen::x86_64::compile_program_with_pipeline(
                        &module,
                        &keel_codegen::x86_64::REGISTERS,
                        &pipeline,
                    )
                    .is_err()
                );
            }
        }
    }
    let source = zmm_source().replace("target_features(\"avx512f\")", "");
    assert!(keel_codegen::x86_64::compile(&keel_ir::parse(&source).unwrap()).is_err());
}

#[test]
fn literal_asm_features_are_local_on_every_output_route() {
    use keel_codegen::x86_features::{FeatureSelector, Features};
    for (allowed, denied, baseline, instruction, missing) in [
        ("avx512f", "", "", "vpxord %%zmm0,%%zmm0,%%zmm0", "avx512f"),
        (
            "avx512dq",
            "avx512f",
            "",
            "vpmullq %%zmm0,%%zmm0,%%zmm0",
            "avx512dq",
        ),
        (
            "avx512dq,avx512vl",
            "avx512dq",
            "",
            "vpmullq %%xmm0,%%xmm0,%%xmm0",
            "avx512vl",
        ),
        (
            "avx512f",
            "-avx512f",
            "avx512f",
            "vpxord %%zmm0,%%zmm0,%%zmm0",
            "avx512f",
        ),
    ] {
        let function = |name: &str, features: &str| {
            let attrs = if features.is_empty() {
                String::new()
            } else {
                format!("target_features(\"{features}\")")
            };
            format!(
                "func @{name}() {attrs} {{\nentry:\n asm \"{instruction}\", \"~{{xmm0}}\"()\n return\n}}\n"
            )
        };
        let module =
            keel_ir::parse(&(function("enabled", allowed) + &function("bad", denied))).unwrap();
        let selector = FeatureSelector {
            inner: &SelectionTier::Full,
            features: Features::parse(baseline).unwrap(),
        };
        let pipeline = CodegenPipeline {
            selector: &selector,
            allocator: &AllocationTier::Full,
        };
        let text = keel_codegen::x86_64::compile_with_pipeline(
            &module,
            &keel_codegen::x86_64::REGISTERS,
            &pipeline,
        )
        .unwrap_err();
        let typed = keel_codegen::x86_64::compile_program_with_pipeline(
            &module,
            &keel_codegen::x86_64::REGISTERS,
            &pipeline,
        )
        .unwrap_err();
        let mut chunks = Vec::new();
        let streamed = keel_codegen::x86_64::compile_program_chunks_with_pipeline(
            &module,
            &keel_codegen::x86_64::REGISTERS,
            &pipeline,
            &mut |p| chunks.push(p),
        )
        .unwrap_err();
        for error in [text, typed, streamed] {
            assert_eq!(error.func, "bad");
            assert!(error.message.contains(missing), "{error:?}");
        }
        assert_eq!(chunks.len(), 1, "bad function must fail before publication");
    }
}

#[test]
fn literal_asm_shared_macros_use_invocation_permissions() {
    let mut module = keel_ir::parse(
        r#"
func @enabled() target_features("avx512f") {
entry:
 asm "wide_macro", "~{xmm0}"()
 return
}
func @bad() {
entry:
 asm "wide_macro", "~{xmm0}"()
 return
}
"#,
    )
    .unwrap();
    module
        .assembly
        .push(".macro wide_macro\n vpxord %zmm0,%zmm0,%zmm0\n.endm".into());
    let error = keel_codegen::x86_64::compile(&module).unwrap_err();
    assert_eq!(error.func, "bad");
    assert!(error.message.contains("avx512f"));
    module.functions.pop();
    keel_codegen::x86_64::compile(&module).unwrap();
    // Macro definitions and inactive branches grant no instruction permissions.
    module
        .assembly
        .push(".if 0\n vpmullq %zmm0,%zmm0,%zmm0\n.endif".into());
    let program = keel_codegen::x86_64::compile_program_with_pipeline(
        &module,
        &keel_codegen::x86_64::REGISTERS,
        &CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Full,
        },
    )
    .unwrap();
    keel_asm::x86::assemble_program_object_with_features(
        &program,
        keel_codegen::x86_features::Features::parse("avx512f").unwrap(),
    )
    .unwrap();
    module.assembly.push("vpxord %zmm0,%zmm0,%zmm0".into());
    let error = keel_codegen::x86_64::compile(&module).unwrap_err();
    assert_eq!(error.func, "<module asm>");
}
