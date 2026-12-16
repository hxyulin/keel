//! Constant steps from one pointer to another fold into the accesses they
//! lead to, as long as nothing else reads the pointers between.
use keel_codegen::SelectionOptions;
use keel_codegen::regalloc::AllocationTier;
use keel_codegen::select::{Selection, Target};
use keel_ir::{BinaryOp, EntityRef, Function, InstData, SourceLoc};

use super::{SPILLED, compile};

/// How many of the function's constant steps selection folds, of how many.
fn folded(func: &Function) -> (usize, usize) {
    let plan = Selection::compute_with_options(func, Target::Aarch64, SelectionOptions::ALL);
    let steps: Vec<_> = func
        .layout_insts()
        .filter(|&(_, inst)| {
            matches!(
                func.inst_data(inst),
                InstData::Binary {
                    op: BinaryOp::Ptradd,
                    ..
                }
            )
        })
        .map(|(_, inst)| plan.covered(inst))
        .collect();
    (
        steps.iter().filter(|&&covered| covered).count(),
        steps.len(),
    )
}

fn check(source: &str, expected: (usize, usize), accesses: &[&str]) {
    let module = super::codegen::parse(source);
    assert_eq!(folded(&module.functions[0]), expected, "{source}");
    let (text, _) = compile(
        source,
        SelectionOptions::ALL,
        AllocationTier::Full,
        &keel_codegen::aarch64::REGISTERS,
    );
    for access in accesses {
        assert!(text.contains(access), "{access}\n{text}");
    }
}

/// A field, and a field of that, read in three blocks.
const CHAIN: &str = "decl @sink(ptr)
func @f(ptr, i64) -> i64 {
 ss0 = stack_slot 64, align 16
block0(v0: ptr, v1: i64):
 v2 = iconst.i64 8
 v3 = ptradd v0, v2
 v4 = load.i64 v3
 brif v1, block1, block2(v4)
block1:
 v5 = iconst.i64 16
 v6 = ptradd v3, v5
 v7 = load.i64 v6
 store v1, v3
 jump block2(v7)
block2(v8: i64):
 v9 = iconst.i64 -12
 v10 = ptradd v3, v9
 v11 = load.i32 v10
 v12 = uext.i64 v11
 v13 = iadd v8, v12
 return v13
}";

#[test]
fn every_access_of_a_chain_reads_the_first_base() {
    check(CHAIN, (3, 3), &[", #8]", ", #24]", ", #-4]"]);
    let volatile = CHAIN.replace("load.i64 v6", "load.i64 volatile v6");
    check(&volatile, (3, 3), &[", #24]"]);
    // Every field of a slot is an offset from the stack pointer.
    let slot = CHAIN
        .replace("ptradd v0, v2", "ptradd v20, v2")
        .replace(" v2 = ", " v20 = stack_addr ss0\n v2 = ");
    check(&slot, (3, 3), &["[sp, #8]", "[sp, #24]"]);
    // A vector at 24 is neither a multiple of 16 nor out of unscaled reach.
    let vector = CHAIN.replace(
        "v7 = load.i64 v6",
        "v21 = load.i8x16 v6\n v7 = iconst.i64 1\n store v21, v3",
    );
    check(&vector, (3, 3), &["\tldr\tq", ", #24]"]);
}

#[test]
fn an_address_that_something_else_reads_stays_in_a_register() {
    // The call needs the first field's address. The others start from it.
    let call = CHAIN.replace(" v9 = ", " call @sink(v3)\n v9 = ");
    check(&call, (2, 3), &[", #16]", ", #-12]"]);
    // The call needs the second one, which is computed from the first.
    let inner = CHAIN.replace(" store v1, v3", " call @sink(v6)\n store v1, v3");
    check(&inner, (1, 3), &[", #-12]"]);
    for (from, to) in [
        // The address is also the stored value.
        ("store v1, v3", "store v3, v3"),
        // These name a register only.
        ("v4 = load.i64 v3", "v4 = atomic_load.i64 acquire v3"),
        ("store v1, v3", "atomic_store seq_cst v1, v3"),
        // Two registers have no signed unscaled form in common with one.
        ("store v1, v3", "v22 = uext.i128 v1\n store v22, v3"),
    ] {
        check(&CHAIN.replace(from, to), (2, 3), &[", #16]", ", #-12]"]);
    }
}

#[test]
fn far_accesses_share_the_nearest_base_that_reaches_them() {
    let far = |outer: i64, inner: i64| {
        CHAIN
            .replace("iconst.i64 8", &format!("iconst.i64 {outer}"))
            .replace("iconst.i64 16", &format!("iconst.i64 {inner}"))
    };
    // No access reaches past 4,095 times its size. One register takes the
    // far address, and the others are near it.
    check(&far(40000, 16), (2, 3), &[", #16]", ", #-12]"]);
    // The last step alone is out of reach, and so needs its own register.
    check(&far(8, 40000), (1, 3), &[", #-12]"]);
    // The sum is out of reach. The second step is not.
    check(&far(32760, 8), (2, 3), &[", #8]", ", #-12]"]);
    // The two steps overflow an offset. Each alone does too.
    check(&far(i64::MAX, i64::MAX), (1, 3), &[", #-12]"]);
    // A sum that wraps back within reach is near only as a whole.
    check(&far(i64::MIN, 24), (2, 3), &[", #24]", ", #-12]"]);
    // A byte does not reach the offset that a doubleword does.
    let mixed = far(32760, 8)
        .replace("store v1, v3", "v21 = trunc.i8 v1\n store v21, v3")
        .replace("load.i32 v10", "load.i32 v0");
    check(&mixed, (2, 3), &[", #8]"]);
}

#[test]
fn unoptimized_functions_and_other_source_lines_keep_their_steps() {
    let mut module = super::codegen::parse(CHAIN);
    let func = &mut module.functions[0];
    func.attrs.optnone = true;
    // Tree selection still folds an address with one use in its block.
    assert_eq!(folded(func), (2, 3));
    func.attrs.optnone = false;
    let at = |line| SourceLoc {
        file: keel_ir::SourceFile::new(0),
        line,
        col: 1,
        scope: None,
    };
    let insts: Vec<_> = func.layout_insts().map(|(_, inst)| inst).collect();
    for &inst in &insts {
        func.set_inst_loc(inst, Some(at(3)));
    }
    assert_eq!(folded(func), (3, 3));
    // The first step is on a line of its own.
    func.set_inst_loc(insts[1], Some(at(2)));
    assert_eq!(folded(func), (2, 3));
}

#[test]
fn interpreters_fold_only_beside_the_access() {
    let dispatch = |cases: i64| {
        let list: Vec<_> = (0..cases)
            .map(|case| format!("{case}: case{case}"))
            .collect();
        let mut source = CHAIN.replace(
            "brif v1, block1, block2(v4)",
            &format!(
                "switch v1, other, [{}]\nother:\n jump block2(v4)",
                list.join(", ")
            ),
        );
        source.truncate(source.len() - 1);
        for case in 0..cases {
            source.push_str(&format!("case{case}:\n jump block1\n"));
        }
        source + "}"
    };
    check(&dispatch(63), (3, 3), &[", #8]", ", #24]", ", #-4]"]);
    // Three blocks read the first address. It stays, and the steps from it
    // fold into the accesses beside them.
    check(&dispatch(64), (2, 3), &[", #16]", ", #-12]"]);
    // A step whose only access is in another block stays too.
    let split = dispatch(64)
        .replace("ptradd v3, v9", "ptradd v0, v9")
        .replace(" v9 = iconst.i64 -12\n v10 = ptradd v0, v9\n", "");
    let split = split.replace(
        " v4 = load",
        " v9 = iconst.i64 -12\n v10 = ptradd v0, v9\n v4 = load",
    );
    check(&split, (1, 3), &[", #16]"]);
}

/// Bytes on each side of the pointer that the generated functions receive.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const REACH: i64 = 100_000;

/// A function that loads and stores around one pointer, on both sides of a
/// branch and after it, through random chains of constant steps.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn random_chains(name: &str, seed: u64) -> String {
    use std::fmt::Write;
    let mut state = seed;
    let mut random = |bound: usize| {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 33) as usize % bound
    };
    let mut src = format!("func @{name}(ptr, i64) -> i64 cc(c) {{\nblock0(v0: ptr, v1: i64):\n");
    let mut next = 2;
    let mut pointers = vec![(0, 0i64)];
    let mut sums = [1; 4];
    for block in 0..4 {
        let mut sum = match block {
            0 => 1,
            1 | 2 => {
                writeln!(src, "block{block}:").unwrap();
                sums[0]
            }
            _ => {
                writeln!(src, "block3(v{next}: i64):").unwrap();
                next += 1;
                next - 1
            }
        };
        // The arms do not dominate what follows them.
        let outer = pointers.len();
        for _ in 0..6 + random(8) {
            let (pointer, place) = pointers[pointers.len() - 1 - random(pointers.len().min(4))];
            match random(9) {
                0..4 => {
                    let steps = [
                        8, 16, 24, -8, 1, -3, 4, 255, 256, -256, 504, 4095, 32752, 40000,
                    ];
                    let step = steps[random(steps.len())];
                    if (place + step).abs() < REACH - 64 {
                        writeln!(src, " v{next} = iconst.i64 {step}").unwrap();
                        writeln!(src, " v{} = ptradd v{pointer}, v{next}", next + 1).unwrap();
                        pointers.push((next + 1, place + step));
                        next += 2;
                    }
                }
                4..6 => {
                    let ty = ["i8", "i16", "i32", "i64"][random(4)];
                    writeln!(src, " v{next} = load.{ty} trap_ub align 1 v{pointer}").unwrap();
                    let mut wide = next;
                    if ty != "i64" {
                        wide += 1;
                        writeln!(src, " v{wide} = uext.i64 v{next}").unwrap();
                    }
                    writeln!(src, " v{} = imul v{sum}, v{wide}", wide + 1).unwrap();
                    writeln!(src, " v{} = iadd v{}, v{wide}", wide + 2, wide + 1).unwrap();
                    sum = wide + 2;
                    next = wide + 3;
                }
                6 => {
                    let ty = ["i8", "i16", "i32"][random(3)];
                    writeln!(src, " v{next} = trunc.{ty} v{sum}").unwrap();
                    writeln!(src, " store trap_ub align 1 v{next}, v{pointer}").unwrap();
                    next += 1;
                }
                7 => writeln!(src, " store trap_ub align 1 v{sum}, v{pointer}").unwrap(),
                _ => {
                    writeln!(src, " v{next} = call @distance(v{pointer}, v0)").unwrap();
                    writeln!(src, " v{} = iadd v{sum}, v{next}", next + 1).unwrap();
                    sum = next + 1;
                    next += 2;
                }
            }
        }
        sums[block] = sum;
        match block {
            0 => writeln!(src, " brif v1, block1, block2").unwrap(),
            1 | 2 => {
                writeln!(src, " jump block3(v{sum})").unwrap();
                pointers.truncate(outer);
            }
            _ => writeln!(src, " return v{sum}\n}}").unwrap(),
        }
    }
    src
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn random_chains_access_the_same_bytes_with_and_without_folding() {
    use std::{fs, process::Command};
    const FUNCTIONS: u64 = 96;
    let dir = std::env::temp_dir().join(format!("keel-address-chains-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let module = |prefix: &str| {
        let mut src = String::from("decl @distance(ptr, ptr) -> i64 cc(c)\n");
        for seed in 0..FUNCTIONS {
            src.push_str(&random_chains(&format!("{prefix}{seed}"), seed * 7 + 1));
        }
        src
    };
    let mut driver = format!(
        "#include <stdint.h>\n#include <stdlib.h>\n#include <string.h>\n
typedef uint64_t function(char *, uint64_t);
uint64_t distance(char *a, char *b) {{
  __asm__ volatile(\"\" ::: \"x9\", \"x10\", \"x11\", \"x12\", \"x13\", \"x14\", \"x15\", \"x16\", \"x17\");
  return a - b;
}}
enum {{ SIZE = 2 * {REACH} }};
static int same(function *plain, function *folded) {{
  static char first[SIZE], second[SIZE];
  for (uint64_t n = 0; n < 2; n++) {{
    for (int i = 0; i < SIZE; i++) first[i] = second[i] = (char)(i * 31 + (i >> 8));
    if (plain(first + SIZE / 2, n) != folded(second + SIZE / 2, n)) return 0;
    if (memcmp(first, second, SIZE)) return 0;
  }}
  return 1;
}}\n"
    );
    for seed in 0..FUNCTIONS {
        driver.push_str(&format!("extern function plain{seed}, folded{seed};\n"));
    }
    driver.push_str("int main(void) {\n");
    for seed in 0..FUNCTIONS {
        driver.push_str(&format!(
            "  if (!same(plain{seed}, folded{seed})) return {};\n",
            seed + 1
        ));
    }
    driver.push_str("  return 0;\n}\n");
    fs::write(dir.join("driver.c"), driver).unwrap();
    let registers = &keel_codegen::aarch64::REGISTERS;
    let plain = SelectionOptions::default();
    let (_, object) = compile(&module("plain"), plain, AllocationTier::Full, registers);
    fs::write(dir.join("plain.o"), object).unwrap();
    for allocation in [AllocationTier::Fast, AllocationTier::Full] {
        for pools in [&SPILLED, registers] {
            let (text, object) =
                compile(&module("folded"), SelectionOptions::ALL, allocation, pools);
            assert!(text.contains(", #504]"), "{text}");
            fs::write(dir.join("folded.o"), object).unwrap();
            let output = Command::new("clang")
                .args(["driver.c", "plain.o", "folded.o", "-o", "test"])
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let status = Command::new(dir.join("test")).status().unwrap();
            assert!(status.success(), "{status}");
        }
    }
    fs::remove_dir_all(dir).unwrap();
}
