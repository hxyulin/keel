#[allow(dead_code)]
#[path = "common/codegen.rs"]
mod codegen;

use codegen::{Case, EMPTY};
use keel_codegen::{
    SelectionTier,
    regalloc::{AllocationTier, Pools},
};

const SOURCE: &str = include_str!("fixtures/sret_address.keel");

fn compile(
    m: &keel_ir::Module,
    sel: SelectionTier,
    alloc: AllocationTier,
    pools: &Pools,
) -> (String, Vec<u8>) {
    keel_ir::verify_module(m).unwrap();
    let out = Case::aarch64(m)
        .selector(&sel)
        .allocator(&alloc)
        .pools(pools)
        .compile();
    (out.text, out.object)
}

fn after_call<'a>(text: &'a str, function: &str, callee: &str) -> &'a str {
    let body = text.split(&format!("_{function}:")).nth(1).unwrap();
    body.split(&format!("bl\t_{callee}"))
        .nth(1)
        .unwrap()
        .trim_start()
}

#[test]
fn size_prefers_abi_registers_for_two_word_results() {
    use keel_codegen::{CodegenGoal, CodegenPipeline, EmissionOptions, Request, Target};
    let module = codegen::parse(
        r#"
decl @pair() -> (i64, i64) cc(c)
func @receive() -> i64 cc(c) {
block0:
 v0, v1 = call @pair()
 v2 = xor v0, v1
 return v2
}
func @make(ptr, ptr) -> (i64, i64) cc(c) {
block0(v0: ptr, v1: ptr):
 v2 = load.i64 v0
 v3 = load.i64 v1
 return v2, v3
}
"#,
    );
    let allocator = keel_codegen::regalloc::CallSiteAllocator {
        base: AllocationTier::Compact,
    };
    let mut options = EmissionOptions::default();
    options.goal = CodegenGoal::Size;
    let request = Request::new(
        Target::Aarch64AppleDarwin,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &allocator,
        },
    )
    .emission(options);
    let text = request.text(&module).unwrap();
    assert!(
        after_call(&text, "receive", "pair").contains("eor\tx0, x0, x1"),
        "{text}"
    );
    let make = text.split_once("_make:").unwrap().1;
    assert!(
        make.contains("ldr\tx0, [x0]") && make.contains("ldr\tx1, [x1]"),
        "{text}"
    );
}

#[test]
fn size_stores_two_word_struct_results_with_a_pair() {
    use keel_codegen::{CodegenGoal, CodegenPipeline, EmissionOptions, Request, Target};

    let source = format!(
        "decl @observe(ptr) cc(c)\n{}",
        SOURCE.replace(
            "\n call @make_pair(v1,v0)\n",
            "\n call @make_pair(v1,v0)\n call @observe(v1)\n",
        )
    );
    let module = codegen::parse(&source);
    let mut emission = EmissionOptions::default();
    emission.goal = CodegenGoal::Size;
    let target = Target::Aarch64AppleDarwin;
    let request = Request::new(
        target,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Compact,
        },
    )
    .emission(emission);
    let text = request.text(&module).unwrap();
    assert!(
        after_call(&text, "fixed_pair", "make_pair").starts_with("stp\tx0, x1, [sp"),
        "{text}"
    );
    assert!(
        after_call(&text, "dynamic", "make_pair").starts_with("stp\tx0, x1, [x19"),
        "{text}"
    );
    let external = after_call(&text, "external", "make_pair");
    assert!(
        external.starts_with("ldr\tx16,") && external.contains("stp\tx0, x1, [x16]"),
        "{text}"
    );
    let narrow = after_call(&text, "fixed_nine", "make_nine");
    assert!(
        narrow.starts_with("add\tx16,") && narrow.contains("strb\tw1, [x16, #8]"),
        "{text}"
    );
    let program = request.program(&module).unwrap();
    assert_eq!(
        keel_asm::assemble_program_for(target, &program).unwrap(),
        keel_asm::assemble_source_for(target, &text).unwrap()
    );
}

#[test]
fn fixed_destinations_recompute_addresses_and_dynamic_destinations_keep_the_save() {
    let m = keel_ir::parse(SOURCE).unwrap();
    for (sel, alloc, pools) in codegen::matrix(
        &[SelectionTier::Baseline, SelectionTier::Full],
        &[&EMPTY, &keel_codegen::aarch64::REGISTERS],
    ) {
        let (text, _) = compile(&m, sel, alloc, pools);
        for (f, callee, base) in [
            ("fixed_nine", "make_nine", "sp"),
            ("overlap", "increment", "sp"),
        ] {
            assert!(
                after_call(&text, f, callee).starts_with(&format!("add\tx16, {base},")),
                "{text}"
            );
        }
        assert!(
            after_call(&text, "external", "make_pair").starts_with("ldr\tx16,"),
            "{text}"
        );
    }
}

#[test]
fn small_and_float_structs_stay_in_registers() {
    use keel_codegen::{CodegenPipeline, EmissionOptions, Request, Target};
    let module = codegen::parse(include_str!("fixtures/struct_registers.keel"));
    let mut emission = EmissionOptions::default();
    emission.pressure_schedule = true;
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Full,
    };
    for target in [Target::Aarch64AppleDarwin, Target::Aarch64LinuxGnu] {
        let request = Request::new(target, pipeline).emission(emission);
        let text = request.text(&module).unwrap();
        assert!(!text.contains("sub\tsp, sp"), "{text}");
        let program = request.program(&module).unwrap();
        let object = keel_asm::assemble_program_for(target, &program).unwrap();
        #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
        if target == Target::Aarch64AppleDarwin {
            run_with_c(include_str!("fixtures/struct_registers.c"), &object);
        }
        #[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
        drop(object);
    }
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn run_with_c(oracle: &str, object: &[u8]) {
    use std::{fs, process::Command};
    let dir = keel_test_support::TempDir::new("struct-registers");
    fs::write(dir.join("oracle.c"), oracle).unwrap();
    fs::write(dir.join("test.o"), object).unwrap();
    let status = Command::new("/usr/bin/clang")
        .arg("-O2")
        .arg(dir.join("oracle.c"))
        .arg(dir.join("test.o"))
        .arg("-o")
        .arg(dir.join("run"))
        .status()
        .unwrap();
    assert!(status.success());
    assert!(Command::new(dir.join("run")).status().unwrap().success());
}

#[test]
fn inline_assembly_and_replaced_stack_definitions_retain_the_save() {
    use keel_ir::EntityRef;
    let original = keel_ir::parse(SOURCE).unwrap();
    let src = "decl @make_pair(ptr sret {i64,i64},i64) cc(c)\nfunc @aliased(ptr,i64)->i64 cc(c) {\n ss0 = stack_slot 16, align 8\nblock0(v0:ptr,v1:i64):\n v2 = stack_addr ss0\n call @make_pair(v2,v1)\n v3 = load.i64 v2\n return v3\n}";
    let mut m = keel_ir::parse(src).unwrap();
    let f = &mut m.functions[0];
    f.replace_all_uses(keel_ir::Value::new(2), keel_ir::Value::new(0));
    let (text, _) = compile(&m, SelectionTier::Full, AllocationTier::Full, &EMPTY);
    assert!(
        after_call(&text, "aliased", "make_pair").starts_with("ldr\tx16,"),
        "{text}"
    );
    let mut m =
        keel_ir::parse(&src.replace(" call @make_pair", " asm \"\", \"\"()\n call @make_pair"))
            .unwrap();
    let (text, _) = compile(&m, SelectionTier::Full, AllocationTier::Full, &EMPTY);
    assert!(
        after_call(&text, "aliased", "make_pair").starts_with("ldr\tx16,"),
        "{text}"
    );
    // A debug source location does not change the fixed destination identity.
    m = original;
    m.files.push("sret.c".into());
    let f = &mut m.functions[0];
    let call = f
        .layout_insts()
        .find_map(|(_, i)| matches!(f.inst_data(i), keel_ir::InstData::Call { .. }).then_some(i))
        .unwrap();
    f.set_inst_loc(
        call,
        Some(keel_ir::SourceLoc {
            file: keel_ir::SourceFile::new(0),
            line: 10,
            col: 1,
            scope: None,
        }),
    );
    let (text, _) = compile(&m, SelectionTier::Full, AllocationTier::Full, &EMPTY);
    assert!(
        after_call(&text, "fixed_pair", "make_pair").starts_with("add\tx16,"),
        "{text}"
    );
}

#[test]
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn native_register_results_dynamic_frames_overlap_and_indirect_calls() {
    let m = keel_ir::parse(SOURCE).unwrap();
    for (sel, alloc, pools) in codegen::matrix(
        &[SelectionTier::Baseline, SelectionTier::Full],
        &[&EMPTY, &keel_codegen::aarch64::REGISTERS],
    ) {
        let (_, obj) = compile(&m, sel, alloc, pools);
        run_with_c(include_str!("fixtures/sret_address.c"), &obj);
    }
}

/// Copies `words` words from `from` to `to`, in values numbered from `base`.
fn word_copy(from: &str, to: &str, words: usize, base: usize) -> String {
    (0..words)
        .map(|word| {
            let v = base + 4 * word;
            format!(
                " v{v} = iconst.i64 {}\n v{} = ptradd {from}, v{v}\n v{} = ptradd {to}, v{v}\n v{} = load.i64 trap_ub v{}\n store trap_ub v{}, v{}\n",
                8 * word,
                v + 1,
                v + 2,
                v + 3,
                v + 1,
                v + 3,
                v + 2
            )
        })
        .collect()
}

#[test]
fn word_copies_between_places_that_are_apart_take_pairs() {
    use keel_codegen::{CodegenGoal, CodegenPipeline, EmissionOptions, Request, Target};
    // A 48-byte struct with one byte changed, a copy through a stack slot,
    // and a copy between two pointers that the caller may have overlapped.
    let source = format!(
        "func @with_flag(ptr sret [6 x i64], ptr byval [6 x i64]) cc(c) {{
block0(v0: ptr, v1: ptr):
 v2 = iconst.i64 40
 v3 = ptradd v1, v2
 v4 = iconst.i8 1
 store trap_ub v4, v3
{} return
}}
func @through_slot(ptr, ptr) cc(c) {{
 ss0 = stack_slot 64, align 8
block0(v0: ptr, v1: ptr):
 v2 = stack_addr ss0
 v3 = iconst.i64 32
 v4 = ptradd v2, v3
{}{}{} return
}}
func @propagate(ptr, ptr) cc(c) {{
block0(v0: ptr, v1: ptr):
{} return
}}
",
        word_copy("v1", "v0", 6, 10),
        word_copy("v0", "v2", 4, 10),
        word_copy("v2", "v4", 4, 30),
        word_copy("v4", "v1", 4, 50),
        word_copy("v0", "v1", 4, 10),
    );
    let module = codegen::parse(&source);
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Full,
    };
    // The instructions between the function's symbol and its end label.
    let body = |text: &str, name: &str| -> Vec<String> {
        text.lines()
            .map(str::trim)
            .skip_while(|line| {
                ![format!("_{name}:"), format!("{name}:")].contains(&(*line).to_owned())
            })
            .skip(1)
            .take_while(|line| !line.ends_with(&format!("{name}_end:")))
            .filter(|line| !line.starts_with([';', '.', 'L', '/']) && !line.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let count = |body: &[String], op: &str| body.iter().filter(|l| l.starts_with(op)).count();
    for (goal, pressure_schedule) in [
        (CodegenGoal::Size, false),
        (CodegenGoal::Speed, true),
        (CodegenGoal::Speed, false),
    ] {
        let mut emission = EmissionOptions::default();
        emission.goal = goal;
        emission.pressure_schedule = pressure_schedule;
        let widened = goal == CodegenGoal::Size || pressure_schedule;
        for target in [Target::Aarch64AppleDarwin, Target::Aarch64LinuxGnu] {
            let request = Request::new(target, pipeline).emission(emission);
            let text = request.text(&module).unwrap();
            let with_flag = body(&text, "with_flag");
            let pairs = [
                count(&with_flag, "ldp\tq"),
                count(&with_flag, "stp\tq"),
                count(&with_flag, "ldp\tx"),
                count(&with_flag, "stp\tx"),
            ];
            if widened {
                // The result pointer leaves x8, the byte is built and stored,
                // 32 bytes move as a pair of vectors and 16 as a pair of
                // words. No frame: both structs stay in the caller's memory.
                assert_eq!(pairs, [1; 4], "{goal:?} {target:?}\n{text}");
                assert!(with_flag.len() <= 9, "{goal:?} {target:?}\n{text}");
                assert_eq!(count(&with_flag, "stp\tx29"), 0, "{goal:?}\n{text}");
                assert_eq!(count(&with_flag, "ldr\tq"), 0, "{goal:?}\n{text}");
            } else {
                assert_eq!(pairs, [0; 4], "{goal:?} {target:?}\n{text}");
                assert_eq!(count(&with_flag, "ldr\tx"), 6, "{goal:?}\n{text}");
            }
            // Each of the three copies is two vectors.
            let through_slot = body(&text, "through_slot");
            let vectors = count(&through_slot, "ldp\tq") + count(&through_slot, "stp\tq");
            assert_eq!(vectors, if widened { 6 } else { 0 }, "{goal:?}\n{text}");
            // The first store may write the word that the second load reads.
            let propagate = body(&text, "propagate");
            assert_eq!(count(&propagate, "ldr\tx"), 4, "{goal:?}\n{text}");
            assert_eq!(count(&propagate, "str\tx"), 4, "{goal:?}\n{text}");
            let program = request.program(&module).unwrap();
            let object = keel_asm::assemble_program_for(target, &program).unwrap();
            assert_eq!(
                object,
                keel_asm::assemble_source_for(target, &text).unwrap(),
                "{text}"
            );
            #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
            if target == Target::Aarch64AppleDarwin {
                run_with_c(
                    "struct T { long w[5]; char flag; char rest[7]; };
struct T with_flag(struct T);
void through_slot(const long *, long *);
void propagate(const long *, long *);
int main(void) {
  struct T in = {{11, 22, 33, 44, 55}, 0, {1, 2, 3, 4, 5, 6, 7}};
  struct T out = with_flag(in);
  for (int i = 0; i < 5; i++)
    if (out.w[i] != 11 * (i + 1)) return 1;
  for (int i = 0; i < 7; i++)
    if (out.rest[i] != i + 1) return 2;
  if (out.flag != 1 || in.flag != 0) return 3;
  long from[4] = {5, 6, 7, 8}, to[4] = {0};
  through_slot(from, to);
  for (int i = 0; i < 4; i++)
    if (to[i] != i + 5) return 4;
  // One word apart, each store feeds the next load.
  long run[5] = {9, 1, 2, 3, 4};
  propagate(run, run + 1);
  for (int i = 0; i < 5; i++)
    if (run[i] != 9) return 5;
  return 0;
}
",
                    &object,
                );
            }
        }
    }
}
