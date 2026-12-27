//! Cross-target code-shape checks complement the host execution/spill tests.
#[path = "selection/tuning.rs"]
mod tuning;

use keel_codegen::{SelectionOptions, Target, compile_with_options};

fn asm(src: &str, target: Target) -> String {
    let module = keel_ir::parse(src).unwrap();
    keel_ir::verify_module(&module).unwrap();
    compile_with_options(&module, target, SelectionOptions::ALL).unwrap()
}

#[test]
fn x86_branches_on_the_flags_from_the_result() {
    let source = "func @f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
 v2 = and v0, v1
 brif v2, block1, block2
block1:
 return v2
block2:
 return v1
}";
    let output = asm(source, Target::X86_64LinuxGnu);
    assert!(output.contains("\tand\t"), "{output}");
    assert!(
        output.contains("\tje\t") || output.contains("\tjne\t"),
        "{output}"
    );
    assert!(!output.contains("\ttest\t"), "{output}");

    // Every tier drops the test after a logical operation.
    let module = keel_ir::parse(&source.replace("= and", "= isub")).unwrap();
    let fast = keel_codegen::compile_with_pipeline(
        &module,
        Target::X86_64LinuxGnu,
        &keel_codegen::CodegenPipeline {
            selector: &keel_codegen::OptionsSelector(SelectionOptions::ALL),
            allocator: &keel_codegen::regalloc::AllocationTier::Fast,
        },
    )
    .unwrap();
    assert!(fast.contains("\ttest\t"), "{fast}");
}

#[test]
fn x86_indexed_accesses_use_one_memory_operand() {
    let source = "func @f(ptr, i64, i32) -> i32 {
 ss0 = stack_slot 64, align 16
block0(v0: ptr, v1: i64, v2: i32):
 v3 = stack_addr ss0
 v4 = iconst.i64 2
 v5 = shl v1, v4
 v6 = ptradd v3, v5
 store trap_ub v2, v6
 v14 = shl v1, v4
 v7 = ptradd v0, v14
 v8 = load.i32 trap_ub v7
 v9 = iconst.i32 1
 v10 = iadd v8, v9
 store trap_ub v10, v7
 v11 = ptradd v3, v1
 v12 = load.i32 trap_ub v11
 v13 = iadd v12, v2
 return v13
}";
    let module = keel_ir::parse(source).unwrap();
    let mut options = keel_codegen::EmissionOptions::default();
    options.goal = keel_codegen::CodegenGoal::Speed;
    let output = keel_codegen::Request::new(
        Target::X86_64LinuxGnu,
        keel_codegen::CodegenPipeline {
            selector: &keel_codegen::SelectionTier::Full,
            allocator: &keel_codegen::regalloc::AllocationTier::Bounded,
        },
    )
    .emission(options)
    .text(&module)
    .unwrap();
    assert!(output.contains("[rbp + rsi * 4 + -64]"), "{output}");
    assert!(
        output.contains("\tinc\tdword ptr [rdi + rsi * 4]"),
        "{output}"
    );
    assert!(!output.contains("[rbp + -64]"), "{output}");
}

#[test]
fn x86_negates_for_a_multiply_by_minus_one() {
    for ty in ["i32", "i64"] {
        let output = asm(
            &format!(
                "func @f({ty}) -> {ty} {{\nblock0(v0: {ty}):\n v1 = iconst.{ty} -1\n v2 = imul v0, v1\n return v2\n}}"
            ),
            Target::X86_64LinuxGnu,
        );
        assert!(output.contains("\tneg\t"), "{output}");
        assert!(!output.contains("\timul\t"), "{output}");
    }
}

const MADD: &str = "func @f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = imul v0, v1
    v4 = iadd v3, v2
    return v4
}";
#[test]
fn multiply_add_and_subtract_cover_the_product() {
    for (source, mnemonic) in [
        (MADD.to_string(), "madd"),
        (MADD.replace("iadd v3, v2", "isub v2, v3"), "msub"),
    ] {
        let output = asm(&source, Target::Aarch64AppleDarwin);
        assert!(output.contains(&format!("\t{mnemonic}\t")), "{output}");
        assert!(!output.contains("\tmul\t"), "{output}");
        assert!(
            !output.contains(" v3="),
            "covered result got a register: {output}"
        );
    }
}
#[test]
fn shared_products_and_cross_block_trees_stay_materialized() {
    let shared = MADD.replace("return v4", "v5 = iadd v4, v3\n return v5");
    let cross_block = MADD.replace("v4 = iadd", "jump block1\nblock1:\n v4 = iadd");
    for source in [shared, cross_block] {
        let output = asm(&source, Target::Aarch64AppleDarwin);
        assert!(output.contains("\tmul\t"), "{output}");
        assert!(!output.contains("\tmadd\t"), "{output}");
    }
}
#[test]
fn an_address_adds_its_product_unless_all_uses_can_index_it() {
    let source = "func @f(ptr, i64, i64, i64) -> i64 {
block0(v0: ptr, v1: i64, v2: i64, v3: i64):
 v4 = imul v1, v2
 v5 = ptradd v0, v4
 v6 = load.i64 v5
 OTHER
 return v6
}";
    // A store that reads the pointer as its value needs the whole address.
    let output = asm(
        &source.replace("OTHER", "store v5, v0"),
        Target::Aarch64AppleDarwin,
    );
    assert!(
        output.contains("\tmadd\t") && !output.contains("\tmul\t"),
        "{output}"
    );
    for (other, accesses) in [("", 1), ("store v3, v5", 2)] {
        let output = asm(&source.replace("OTHER", other), Target::Aarch64AppleDarwin);
        assert!(
            output.contains("\tmul\t") && !output.contains("\tmadd\t"),
            "{output}"
        );
        assert_eq!(output.matches(", lsl #0]").count(), accesses, "{output}");
    }
}
#[test]
fn a_loop_ends_in_one_branch_when_neither_successor_is_next() {
    let source = "decl @g()
func @f(ptr, i64) -> i64 {
block0(v0: ptr, v1: i64):
 jump block1
block1:
 v2 = load.i64 v0
 brif v2, block3, block2
block2:
 call @g()
 jump block4
block3:
 v3 = load.i64 volatile v0
 v4 = icmp.ugt v3, v1
 brif v4, block1, block4
block4:
 return v1
}";
    for (target, conditional, jump) in [
        (Target::Aarch64AppleDarwin, "\tb.hi\tLf_block1\n", "\tb\t"),
        (Target::X86_64LinuxGnu, "\tja\t\".Lf_block1\"\n", "\tjmp\t"),
    ] {
        let output = asm(source, target);
        let exit = output.split(conditional).nth(1).expect(&output);
        assert!(exit.trim_start_matches('\n').starts_with(jump), "{output}");
    }
}
#[test]
fn immediate_product_input_is_materialized_after_fusion() {
    let source = MADD.replace("v3 = imul v0, v1", "v5 = iconst.i64 7\n v3 = imul v0, v5");
    let output = asm(&source, Target::Aarch64AppleDarwin);
    assert!(output.contains("\tmadd\t"), "{output}");
    assert!(output.contains("#0x7"), "{output}");
}

#[test]
fn duplicate_immediate_operand_keeps_its_register_definition() {
    // Return the materialization line only when it initializes the register
    // consumed by the following immediate add. Ignore IR comments/directives.
    fn materialization(output: &str, target: Target) -> Option<usize> {
        let instructions: Vec<_> = output
            .lines()
            .enumerate()
            .filter_map(|(line, text)| {
                let text = text.trim();
                let (mnemonic, operands) = text.split_once(char::is_whitespace)?;
                (!mnemonic.starts_with(['.', '#', ';']) && mnemonic != "//").then(|| {
                    (
                        line,
                        mnemonic,
                        operands.split(',').map(str::trim).collect::<Vec<_>>(),
                    )
                })
            })
            .collect();
        instructions.windows(2).find_map(|pair| {
            let [(line, definition, operands), (_, operation, inputs)] = pair else {
                unreachable!()
            };
            if *operation != "add" {
                return None;
            }
            let initialized = match target {
                keel_ir::Target::Thumbv7emNoneEabi | keel_ir::Target::Wasm32UnknownUnknown => {
                    panic!("native-only test target")
                }
                Target::Aarch64AppleDarwin | Target::Aarch64LinuxGnu => {
                    *definition == "movz"
                        && operands.len() == 2
                        && operands[1] == "#0x7"
                        && inputs.len() == 3
                        && inputs[1] == operands[0]
                        && inputs[2] == "#7"
                }
                Target::X86_64LinuxGnu => {
                    if *definition != "mov" || operands.len() != 2 || inputs.len() != 2 {
                        return None;
                    }
                    // A 32-bit write zero-extends into the corresponding 64-bit
                    // add input, for both legacy and numbered registers.
                    let register = inputs[0].strip_prefix('r')?;
                    let narrow = if register.starts_with(|c: char| c.is_ascii_digit()) {
                        format!("r{register}d")
                    } else {
                        format!("e{register}")
                    };
                    // Late cleanup may reuse the register for the immediate.
                    (operands[0] == inputs[0] || operands[0] == narrow)
                        && operands[1] == "7"
                        && (inputs[1] == "7" || inputs[1] == inputs[0])
                }
            };
            initialized.then_some(*line)
        })
    }

    let source = "func @f() -> i64 {
block0:
 v0 = iconst.i64 7
 v1 = iadd v0, v0
 return v1
}";
    for target in [Target::Aarch64AppleDarwin, Target::X86_64LinuxGnu] {
        let output = asm(source, target);
        let line = materialization(&output, target)
            .unwrap_or_else(|| panic!("add input lacks its constant definition:\n{output}"));
        // The original missing-definition bug must fail even with the IR's
        // constant comment and the add immediate still present.
        let missing_definition = output
            .lines()
            .enumerate()
            .filter_map(|(index, text)| (index != line).then_some(text))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            materialization(&missing_definition, target).is_none(),
            "accepted an uninitialized add input:\n{missing_definition}"
        );
    }
}
#[test]
fn shifts_cover_both_targets_and_mask_the_count() {
    let source = "func @f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
 v2 = iconst.i64 66
 v3 = shl v1, v2
 v4 = iadd v0, v3
 return v4
}";
    let arm = asm(source, Target::Aarch64AppleDarwin);
    assert!(arm.contains("lsl #2"), "{arm}");
    assert!(!arm.contains("\tlsl\t"), "{arm}");
    let x86 = asm(source, Target::X86_64LinuxGnu);
    assert!(x86.contains(" * 4]"), "{x86}");
    assert!(!x86.contains("\tshl\t"), "{x86}");
    let large = asm(&source.replace("66", "4"), Target::X86_64LinuxGnu);
    assert!(large.contains("\tshl\t"), "{large}");
}
#[test]
fn arm_clears_bits_and_adds_shifted_indices() {
    let src = "func @f(i64, i64) -> i64 {
block0(v0:i64, v1:i64):
 v2 = bnot v1
 v3 = and v0, v2
 v4 = iconst.i64 67
 v5 = ushr v3, v4
 v6 = iadd v0, v5
 return v6
}";
    let target = Target::Aarch64AppleDarwin;
    for source in [
        src.to_string(),
        src.replace("i64", "i32")
            .replace("and v0, v2", "and v2, v0")
            .replace("iadd v0, v5", "iadd v5, v0"),
    ] {
        let out = asm(&source, target);
        assert!(out.contains("\tbic\t") && out.contains(", lsr #3"), "{out}");
        assert!(
            !out.contains("\tmvn\t") && !out.contains("\tlsr\t"),
            "{out}"
        );
    }
    let shared = asm(&src.replace("iadd v0", "iadd v2"), target);
    assert!(!shared.contains("\tbic\t"), "{shared}");
    let variable = asm(&src.replace("ushr v3, v4", "ushr v3, v1"), target);
    assert!(!variable.contains(", lsr #"), "{variable}");
}

#[test]
fn hints_reuse_a_dying_first_input_even_when_a_lower_register_is_free() {
    let source = "func @f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
 v2 = iadd v0, v0
 v3 = iadd v1, v2
 return v3
}";
    let output = asm(source, Target::X86_64LinuxGnu);
    let body = output
        .split(".Lf_block0:")
        .nth(1)
        .unwrap()
        .split("# return")
        .next()
        .unwrap();
    assert!(body.contains("add\trdi, rsi"), "{output}");
    assert!(
        !body.contains("mov\t"),
        "arithmetic needs no copies: {output}"
    );
}

#[test]
fn loop_and_join_affinities_reduce_edge_copies() {
    let source = include_str!("programs/phi_loop.keel");
    let module = keel_ir::parse(source).unwrap();
    let target = Target::Aarch64AppleDarwin;
    let copies = |hints| {
        let options = SelectionOptions {
            register_hints: hints,
            ..SelectionOptions::ALL
        };
        let output = compile_with_options(&module, target, options).unwrap();
        let body = output.split("_edge_transfers:").nth(1).unwrap();
        body.lines()
            .filter(|line| line.starts_with("\tmov\t"))
            .count()
    };
    assert!(copies(true) < copies(false));
}

#[test]
fn x86_scaled_address_assembles() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let source = "func @f(ptr, i64) -> ptr {
block0(v0: ptr, v1: i64):
 v2 = iconst.i64 3
 v3 = shl v1, v2
 v4 = ptradd v0, v3
 return v4
}";
    let output = asm(source, Target::X86_64LinuxGnu);
    let object = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("selection-x86.o");
    let mut clang = Command::new("clang")
        .args([
            "--target=x86_64-unknown-linux-gnu",
            "-x",
            "assembler",
            "-c",
            "-",
        ])
        .arg("-o")
        .arg(object)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    clang
        .stdin
        .take()
        .unwrap()
        .write_all(output.as_bytes())
        .unwrap();
    let result = clang.wait_with_output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn different_debug_lines_remain_separately_breakable() {
    let source = format!(
        "file f0 = \"test.c\"\n{}",
        MADD.replace("imul v0, v1", "imul v0, v1 !f0:2:1")
            .replace("iadd v3, v2", "iadd v3, v2 !f0:3:1")
    );
    let output = asm(&source, Target::Aarch64AppleDarwin);
    assert!(output.contains("\tmul\t"), "{output}");
    assert!(!output.contains("\tmadd\t"), "{output}");
}

#[test]
fn tree_selection_is_opt_in_and_independent_from_other_passes() {
    let module = keel_ir::parse(MADD).unwrap();
    for options in [
        SelectionOptions::default(),
        SelectionOptions {
            folded_operands: true,
            ..SelectionOptions::default()
        },
        SelectionOptions {
            register_hints: true,
            ..SelectionOptions::default()
        },
    ] {
        let output = compile_with_options(&module, Target::Aarch64AppleDarwin, options).unwrap();
        assert!(output.contains("\tmul\t"), "{output}");
        assert!(!output.contains("\tmadd\t"), "{output}");
    }
    let output = compile_with_options(
        &module,
        Target::Aarch64AppleDarwin,
        SelectionOptions {
            trees: true,
            ..SelectionOptions::default()
        },
    )
    .unwrap();
    assert!(output.contains("\tmadd\t"), "{output}");
    assert!(!output.contains("\tmul\t"), "{output}");
}

#[test]
fn aarch64_commutative_immediates_work_before_and_after_canonicalization() {
    let mut module = keel_ir::parse(
        "func @f(i64) -> i64 {
block0(v0: i64):
 v1 = iconst.i64 37
 v2 = iadd v1, v0
 return v2
}",
    )
    .unwrap();
    let before = keel_codegen::compile(&module, Target::Aarch64AppleDarwin).unwrap();
    assert!(before.contains("#37"), "{before}");
    assert!(!before.contains("\tmovz\t"), "{before}");
    keel_opt::run_passes(&mut module, &["canonicalize"]).unwrap();
    let after = keel_codegen::compile(&module, Target::Aarch64AppleDarwin).unwrap();
    assert!(after.contains("#37"), "{after}");
    assert!(!after.contains("\tmovz\t"), "{after}");
}

#[test]
fn comparison_canonicalization_exposes_aarch64_immediates() {
    for cond in [
        "eq", "ne", "slt", "sle", "sgt", "sge", "ult", "ule", "ugt", "uge",
    ] {
        let mut module = keel_ir::parse(&format!("func @f(i64) -> i64 {{\nblock0(v0: i64):\n v1 = iconst.i64 37\n v2 = icmp.{cond} v1, v0\n v3 = uext.i64 v2\n return v3\n}}")).unwrap();
        keel_opt::run_passes(&mut module, &["canonicalize"]).unwrap();
        let after = keel_codegen::compile(&module, Target::Aarch64AppleDarwin).unwrap();
        assert!(after.contains("#37"), "{after}");
        assert!(!after.contains("\tmovz\t"), "{after}");
    }
}

#[test]
fn rotated_xor_keeps_shared_cross_block_and_variable_rotations_separate() {
    let source = "func @f(i64, i64) -> i64 {
block0(v0:i64, v1:i64):
 v2 = iconst.i64 13
 v3 = rotl v0, v2
 v4 = xor v1, v3
 return v4
}";
    let target = Target::Aarch64AppleDarwin;
    let fused = asm(source, target);
    assert!(fused.contains(", ror #51"), "{fused}");
    assert!(!fused.contains("\tror\t"), "{fused}");
    for separate in [
        source.replace("return v4", "v5 = iadd v4, v3\n return v5"),
        source.replace("v4 = xor", "jump block1\nblock1:\n v4 = xor"),
    ] {
        let output = asm(&separate, target);
        assert!(
            output
                .lines()
                .any(|l| l.starts_with("\tror\t") && l.ends_with("#51")),
            "{output}"
        );
        assert!(!output.contains(", ror #"), "{output}");
    }
    let variable = asm(&source.replace("rotl v0, v2", "rotl v0, v1"), target);
    assert!(!variable.contains(", ror #"), "{variable}");
}

#[test]
fn scalar_immediate_rotates_mask_counts_and_preserve_shared_literals() {
    use keel_codegen::cover::Cover;
    use std::{fmt::Write as _, fs, process::Command};
    let mut source = String::new();
    let mut driver = String::from("#include <stdint.h>\n");
    let counts = [-1i64, 0, 1, 31, 32, 63, 64, 65];
    let mut calls = String::new();
    for width in [32u32, 64] {
        for op in ["rotl", "rotr"] {
            for (index, count) in counts.into_iter().enumerate() {
                let name = format!("f{width}_{op}_{index}");
                // Exercise a rotated XOR operand and a standalone ROR with
                // the same count, which is also a live input to the XOR.
                let operands = if op == "rotl" { "v2, v1" } else { "v1, v2" };
                writeln!(source, "func @{name}(i{width}) -> i{width} cc(c) {{\nblock0(v0:i{width}):\n v1 = iconst.i{width} {count}\n v2 = {op} v0, v1\n v3 = xor {operands}\n v4 = {op} v3, v1\n return v4\n}}").unwrap();
                writeln!(driver, "extern uint{width}_t {name}(uint{width}_t);").unwrap();
                let amount = count as u64 & u64::from(width - 1);
                let other = (u64::from(width) - amount) & u64::from(width - 1);
                let expression = if op == "rotl" {
                    format!("(v<<{amount})|(v>>{other})")
                } else {
                    format!("(v>>{amount})|(v<<{other})")
                };
                writeln!(calls, "{{uint{width}_t v=(uint{width}_t)x; v=({expression})^(uint{width}_t)({count}LL); uint{width}_t expected=({expression}); if({name}((uint{width}_t)x)!=expected)return 1;}}").unwrap();
            }
        }
    }
    let module = keel_ir::parse(&source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let mut ablated = SelectionOptions::ALL;
    ablated.covers.remove(Cover::Aarch64RotateImmediate);
    for (index, options) in [SelectionOptions::ALL, ablated].into_iter().enumerate() {
        let assembly = compile_with_options(&module, Target::Aarch64AppleDarwin, options).unwrap();
        if index == 0 {
            let rotates: Vec<_> = assembly
                .lines()
                .filter(|l| l.starts_with("\tror\t"))
                .collect();
            assert_eq!(rotates.len(), 32);
            assert!(rotates.iter().all(|l| l.contains('#')), "{rotates:?}");
        }
        let fused = assembly
            .lines()
            .filter(|line| line.starts_with("\teor\t") && line.contains(", ror #"))
            .count();
        assert_eq!(fused, if index == 0 { 32 } else { 0 }, "{assembly}");
        if Target::host() == Some(Target::Aarch64AppleDarwin) {
            let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join(format!("rotate-immediate-{index}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("f.s"), assembly).unwrap();
            let code = format!(
                "{driver}\nint main(void) {{uint64_t x=1;for(unsigned i=0;i<1000;i++){{x^=x<<13;x^=x>>7;x^=x<<17;{calls}}}return 0;}}"
            );
            fs::write(dir.join("driver.c"), code).unwrap();
            let build = Command::new("clang")
                .current_dir(&dir)
                .args(["-O2", "f.s", "driver.c", "-o", "run"])
                .output()
                .unwrap();
            assert!(
                build.status.success(),
                "{}",
                String::from_utf8_lossy(&build.stderr)
            );
            assert!(Command::new(dir.join("run")).status().unwrap().success());
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[path = "common/native_oracle.rs"]
mod native_oracle;

#[test]
fn guarded_sum_keeps_faults_behind_both_guards_and_advances_the_stream() {
    use keel_codegen::{
        CodegenPipeline, EmissionOptions, Request, SelectionTier, regalloc::AllocationTier,
    };
    let module = keel_ir::parse(include_str!("selection/guarded_sum.kl")).unwrap();
    let mut emission = EmissionOptions::default();
    emission.pressure_schedule = true;
    emission.place_blocks = true;
    let request = Request::new(
        Target::Aarch64AppleDarwin,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Full,
        },
    )
    .emission(emission);
    let text = request.text(&module).unwrap();
    assert!(
        text.lines()
            .any(|line| line.contains("ldr\t") && line.contains("], #8")),
        "{text}"
    );
    let program = request.program(&module).unwrap();
    let object = keel_asm::assemble_program_object(&program, Default::default()).unwrap();
    assert!(
        object == keel_asm::assemble_object(&text).unwrap(),
        "{text}"
    );
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    native_oracle::PreparedOracle::new(
        "guarded-sum",
        r#"
#include <stdint.h>
typedef uint64_t U;
extern U guarded_sum(U *, U *, U *, U, U);
int main(void) {
    U enabled = 1, empty = 0, key = 31, init = 17;
    U values[] = {42, 0, 9, UINT64_MAX, 16};
    if (guarded_sum(0, 0, 0, 0, init) != init) return 1;
    if (guarded_sum(&empty, 0, 0, 5, init) != (init ^ 5)) return 2;
    for (U n = 1; n <= 5; ++n) {
        U a = key ^ init, s = init;
        for (U i = 0; i < n; ++i) s += values[i] ^ (((a+n)*a) ^ key);
        if (guarded_sum(&enabled, &key, values, n, init) != (s ^ n)) return 3;
    }
    return 0;
}
"#,
        &[],
    )
    .run(&object, "guarded sum");
}
