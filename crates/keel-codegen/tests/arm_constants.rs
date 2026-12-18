//! Exact-width ARM move-wide planning, including the structured/text boundary.
//! Runtime checks deliberately require a native Apple ARM host.
#[allow(dead_code)]
#[path = "common/codegen.rs"]
mod codegen;

use codegen::{Case, EMPTY as SPILLED};
use keel_codegen::{
    SelectionTier,
    regalloc::{AllocationTier, Pools, RegisterAllocator},
};
use keel_ir::{EntityRef, InstData};

fn compile(
    source: &str,
    selection: SelectionTier,
    allocator: &dyn RegisterAllocator,
    pools: &Pools,
) -> (String, Vec<u8>) {
    let module = codegen::parse(source);
    let out = Case::aarch64(&module)
        .selector(&selection)
        .allocator(allocator)
        .pools(pools)
        .no_text_fallback()
        .compile();
    (out.text, out.object)
}

fn values() -> Vec<u64> {
    let mut values = vec![
        0,
        u64::MAX,
        0xffff_ffff,
        0x8000_0000,
        0x8000_0000_0000_0000,
        0x1234_5678_9abc_def0,
        0xffff_ffff_0000_0000,
        0x0000_0000_ffff_ffff,
        0x7ff8_0000_0000_0123,
    ];
    for lane in 0..4 {
        values.push(0xabcd << (16 * lane));
        values.push(!(0xabcd << (16 * lane)));
    }
    let mut random = 0xfeed_face_cafe_beef_u64;
    for _ in 0..32 {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        values.push(random);
    }
    values
}

fn constant(bits: u64) -> String {
    format!(
        "func @constant() -> i64 {{\nblock0:\n v0 = iconst.i64 {}\n return v0\n}}\n",
        bits as i64
    )
}

fn moves(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim)
        .filter(|line| {
            ["movz\t", "movn\t", "movk\t"]
                .iter()
                .any(|op| line.starts_with(op))
        })
        .collect()
}

#[test]
fn emitted_constants_have_minimal_move_wide_counts_and_exact_x_width() {
    for bits in values() {
        let (text, _) = compile(
            &constant(bits),
            SelectionTier::Baseline,
            &AllocationTier::Full,
            &keel_codegen::aarch64::REGISTERS,
        );
        let bytes = bits.to_le_bytes();
        let halves = bytes.as_chunks::<2>().0.iter();
        let zeros = halves.clone().filter(|h| **h == [0, 0]).count();
        let ones = halves.filter(|h| **h == [255, 255]).count();
        let instructions = moves(&text);
        assert_eq!(instructions.len(), (4 - zeros.max(ones)).max(1), "{text}");
        assert!(
            instructions.iter().all(|line| line.contains("\tx")),
            "{text}"
        );
        if bits == u64::MAX {
            assert!(instructions[0].starts_with("movn\tx"), "{text}");
            assert!(instructions[0].ends_with("#0x0"), "{text}");
        }
    }
}

/// Narrow integer constants with the move-wide count of the best W plan.
/// An X plan of the sign-extended immediate takes two instructions for
/// 0xa000_0000, `i32::MIN`, 0xdac0_0000 and `i32::MAX`.
fn narrow_constants() -> [(&'static str, i64, usize); 9] {
    [
        ("i32", 0xa000_0000_u32 as i32 as i64, 1),
        ("i32", i32::MIN.into(), 1),
        ("i32", 0xdac0_0000_u32 as i32 as i64, 1),
        ("i32", 0xffff_1234_u32 as i32 as i64, 1),
        ("i32", i32::MAX.into(), 1),
        ("i32", 0x1234_5678, 2),
        ("i32", -1, 1),
        ("i16", -2, 1),
        ("i8", -128, 1),
    ]
}

fn narrow_constant(name: &str, ty: &str, imm: i64) -> String {
    let abi_extension = if matches!(ty, "i8" | "i16") {
        " sext"
    } else {
        ""
    };
    format!(
        "func @{name}() -> {ty}{abi_extension} {{\nblock0:\n v0 = iconst.{ty} {imm}\n return v0\n}}\n"
    )
}

#[test]
fn narrow_constants_use_minimal_w_plans() {
    for (ty, imm, count) in narrow_constants() {
        let source = narrow_constant("constant", ty, imm);
        for selection in [SelectionTier::Baseline, SelectionTier::Full] {
            for allocator in [
                &AllocationTier::Full as &dyn RegisterAllocator,
                &RecipeAllocator,
            ] {
                let (text, _) = compile(
                    &source,
                    selection,
                    allocator,
                    &keel_codegen::aarch64::REGISTERS,
                );
                let instructions = moves(&text);
                assert_eq!(instructions.len(), count, "{ty} {imm}: {text}");
                assert!(
                    instructions.iter().all(|line| line.contains("\tw")),
                    "{ty} {imm}: {text}"
                );
            }
        }
    }
}

fn fixture() -> (String, String) {
    let mut source = String::from("file f0 = \"arm_constants.keel\"\n");
    let mut declarations = String::from("#include <stdint.h>\n");
    let mut checks = String::new();
    for (index, bits) in values().into_iter().enumerate() {
        source += &constant(bits).replace("@constant", &format!("@c{index}"));
        declarations += &format!("extern uint64_t c{index}(void);\n");
        checks += &format!("if (c{index}() != UINT64_C({bits})) return 1;\n");
    }
    for (ty, c_ty) in [
        ("i8", "int8_t"),
        ("i16", "int16_t"),
        ("i32", "int32_t"),
        ("i64", "int64_t"),
    ] {
        let abi_extension = if matches!(ty, "i8" | "i16") {
            " sext"
        } else {
            ""
        };
        source += &format!(
            "func @signed_{ty}() -> {ty}{abi_extension} {{\nblock0:\n v0 = iconst.{ty} -1 !f0:1:1\n return v0\n}}\n"
        );
        declarations += &format!("extern {c_ty} signed_{ty}(void);\n");
        checks += &format!("if (signed_{ty}() != -1) return 2;\n");
    }
    for (index, (ty, imm, _)) in narrow_constants().into_iter().enumerate() {
        source += &narrow_constant(&format!("narrow{index}"), ty, imm);
        let c_ty = format!("int{}_t", &ty[1..]);
        declarations += &format!("extern {c_ty} narrow{index}(void);\n");
        checks += &format!("if (narrow{index}() != ({c_ty})INT64_C({imm})) return 6;\n");
    }
    for (index, bits) in [0xffff_abcd_ffff_ffff_u64, 0x8000_0000_1234_5678]
        .into_iter()
        .enumerate()
    {
        source += &format!(
            "func @pointer{index}() -> i64 {{\nblock0:\n v0 = iconst.i64 {}\n v1 = inttoptr.ptr v0\n v2 = ptrtoint.i64 v1\n return v2\n}}\n",
            bits as i64
        );
        declarations += &format!("extern uint64_t pointer{index}(void);\n");
        checks += &format!("if (pointer{index}() != UINT64_C({bits})) return 3;\n");
    }
    for (name, float_ty, int_ty, bits) in [
        ("nan64", "f64", "i64", 0x7ff8_0000_0000_0123_u64),
        ("signaling64", "f64", "i64", 0x7ff0_0000_0000_0001),
        ("negative_zero", "f64", "i64", 0x8000_0000_0000_0000),
        ("nan32", "f32", "i32", 0xffc0_0042),
        ("ones32", "f32", "i32", 0xffff_ffff),
    ] {
        source += &format!(
            "func @{name}() -> {int_ty} {{\nblock0:\n v0 = fconst.{float_ty} {bits:#x}\n v1 = bitcast.{int_ty} v0\n return v1\n}}\n"
        );
        let c_ty = if int_ty == "i64" {
            "uint64_t"
        } else {
            "uint32_t"
        };
        declarations += &format!("extern {c_ty} {name}(void);\n");
        checks += &format!("if ({name}() != UINT64_C({bits})) return 4;\n");
    }
    // A real loop edge swaps two parameters and transfers a constant. Empty
    // pools force stack cycles; ordinary pools exercise register copies.
    source += "func @cycle(i64, i64, i64) -> i64 {\n\
block0(v0: i64, v1: i64, v2: i64):\n\
 v3 = iconst.i64 0\n v4 = iconst.i64 1\n v5 = iconst.i64 281474976710656\n\
 jump block1(v0, v1, v3, v5)\n\
block1(v6: i64, v7: i64, v8: i64, v9: i64):\n\
 v10 = icmp.ult v8, v2\n brif v10, block2, block3\n\
block2:\n v11 = iadd v8, v4\n jump block1(v7, v6, v11, v5)\n\
block3:\n v12 = isub v6, v7\n v13 = iadd v12, v9\n return v13\n}\n";
    declarations += "extern uint64_t cycle(uint64_t, uint64_t, uint64_t);\n";
    checks += "for (uint64_t i = 0; i < 6; ++i)\n\
 if (cycle(7, 11, i) != UINT64_C(281474976710656) + (i % 2 ? 4 : (uint64_t)-4)) return 5;\n";
    (
        source,
        declarations + "int main(void) {\n" + &checks + "return 0;\n}\n",
    )
}

/// Tests exact rematerialization and cycles without changing production
/// eligibility: only existing legal, nonnegative integer recipes are assigned.
struct RecipeAllocator;
impl RegisterAllocator for RecipeAllocator {
    fn name(&self) -> &'static str {
        "test-arm-constant-recipes"
    }
    fn allocate(
        &self,
        input: &keel_codegen::regalloc::AllocationInput<'_>,
    ) -> keel_codegen::regalloc::Allocation {
        let mut alloc = AllocationTier::Full.allocate(input);
        for (_, inst) in input.func.layout_insts() {
            if let InstData::Iconst { imm, .. } = input.func.inst_data(inst)
                && *imm >= 0
            {
                let value = input.func.inst_results(inst)[0];
                if alloc.loc(value).is_some() {
                    alloc.locs[0][value.index()] = Some(keel_codegen::regalloc::Loc::Remat(value));
                }
            }
        }
        alloc
    }
}

#[test]
fn constants_transfers_spills_debug_and_native_text_encodings_agree() {
    let (source, _) = fixture();
    for selection in [SelectionTier::Baseline, SelectionTier::Full] {
        for allocator in [
            &AllocationTier::Fast as &dyn RegisterAllocator,
            &AllocationTier::Full,
            &RecipeAllocator,
        ] {
            for pools in [&keel_codegen::aarch64::REGISTERS, &SPILLED] {
                let (text, _) = compile(&source, selection, allocator, pools);
                assert!(text.contains(".cfi_startproc"), "{text}");
                assert!(text.contains(".loc"), "{text}");
                assert!(
                    text.contains("movn\tw"),
                    "f32 all-ones must use W MOVN: {text}"
                );
            }
        }
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn native_constants_abi_payloads_spills_cycles_and_nzcv_execute() {
    use std::{fs, process::Command};
    let dir = keel_test_support::TempDir::new("arm-constants");
    let (source, harness) = fixture();
    let c = dir.join("test.c");
    fs::write(&c, harness).unwrap();
    let run = |command: &mut Command| {
        let output = command.output().unwrap();
        assert!(output.status.success(), "{command:?}\n{output:?}");
    };
    for selection in [SelectionTier::Baseline, SelectionTier::Full] {
        for allocator in [
            &AllocationTier::Fast as &dyn RegisterAllocator,
            &AllocationTier::Full,
            &RecipeAllocator,
        ] {
            for pools in [&keel_codegen::aarch64::REGISTERS, &SPILLED] {
                let (_, object) = compile(&source, selection, allocator, pools);
                let obj = dir.join("test.o");
                fs::write(&obj, object).unwrap();
                let exe = dir.join("test");
                run(Command::new("clang")
                    .args(["-O2", "-ffp-contract=off"])
                    .arg(&c)
                    .arg(&obj)
                    .arg("-o")
                    .arg(&exe));
                run(&mut Command::new(exe));
            }
        }
    }
    // Put the actual emitted move-wide sequences between CMP and MRS to
    // check NZCV directly, including all seed lanes and both requested widths.
    let mut assembly = String::from(".text\n");
    let mut upper_checks = Vec::new();
    for (index, bits) in values().into_iter().enumerate() {
        let (text, _) = compile(
            &constant(bits),
            SelectionTier::Baseline,
            &AllocationTier::Full,
            &keel_codegen::aarch64::REGISTERS,
        );
        for class in ['x', 'w'] {
            // W comes from a real f32 materialization, not a narrowed X plan.
            let w_source = format!(
                "func @constant() -> f32 {{\nblock0:\n v0 = fconst.f32 {:#x}\n return v0\n}}\n",
                bits as u32
            );
            let w_text;
            let text = if class == 'w' {
                w_text = compile(
                    &w_source,
                    SelectionTier::Baseline,
                    &AllocationTier::Full,
                    &keel_codegen::aarch64::REGISTERS,
                )
                .0;
                &w_text
            } else {
                &text
            };
            assembly +=
                &format!(".globl _flags_{class}{index}\n_flags_{class}{index}:\n cmp x0, x1\n");
            let mut sequence = String::new();
            for instruction in moves(text) {
                // Use scratch x16/w16 so the arguments stay intact.
                let (op, operands) = instruction.split_once('\t').unwrap();
                let (_, immediate) = operands.split_once(", ").unwrap();
                sequence += &format!(" {op} {class}16, {immediate}\n");
            }
            assembly += &sequence;
            assembly += " mrs x0, nzcv\n ret\n";
            if class == 'w' && !sequence.is_empty() {
                assembly += &format!(".globl _upper{index}\n_upper{index}:\n movn x16, #0\n");
                assembly += &sequence;
                assembly += " mov x0, x16\n ret\n";
                upper_checks.push((index, bits as u32));
            }
        }
    }
    let mut flags_c = String::from(
        "#include <stdint.h>\n\
uint64_t expected(uint64_t a, uint64_t b) {\n\
 uint64_t r = a - b;\n\
 return ((r >> 63) << 31) | ((uint64_t)(r == 0) << 30) |\n\
        ((uint64_t)(a >= b) << 29) | ((((a ^ b) & (a ^ r)) >> 63) << 28);\n}\n",
    );
    let mut checks = String::from(
        "uint64_t pairs[][2] = {{(uint64_t)-7, 3}, {3, (uint64_t)-7}, {3, 3},\n\
 {UINT64_C(0x8000000000000000), 1}, {UINT64_C(0x7fffffffffffffff), UINT64_MAX}, {0, 1}, {0, 0}};\n",
    );
    for index in 0..values().len() {
        for class in ['x', 'w'] {
            flags_c += &format!("extern uint64_t flags_{class}{index}(uint64_t, uint64_t);\n");
            checks += &format!(
                "for (unsigned p = 0; p < sizeof(pairs) / sizeof(pairs[0]); ++p)\n if (flags_{class}{index}(pairs[p][0], pairs[p][1]) != expected(pairs[p][0], pairs[p][1])) return 1;\n"
            );
        }
    }
    for (index, expected) in upper_checks {
        flags_c += &format!("extern uint64_t upper{index}(void);\n");
        checks += &format!("if (upper{index}() != UINT64_C({expected})) return 2;\n");
    }
    flags_c += &(String::from("int main(void) {\n") + &checks + "return 0;\n}\n");
    let flags_obj = dir.join("flags.o");
    fs::write(&flags_obj, keel_asm::assemble_object(&assembly).unwrap()).unwrap();
    fs::write(&c, flags_c).unwrap();
    let exe = dir.join("flags");
    run(Command::new("clang")
        .arg(&c)
        .arg(&flags_obj)
        .arg("-o")
        .arg(&exe));
    run(&mut Command::new(exe));
}

/// Float constants at the edges of the 8-bit `fmov` immediate, which holds
/// (16 + f) / 16 * 2^e for f in 0..16 and e in -3..=4, and their neighbours.
fn float_constants() -> Vec<(&'static str, u64, bool)> {
    let mut constants = Vec::new();
    for (value, encodable) in [
        (2.0, true),
        (-2.5, true),
        (0.125, true),
        (-0.1328125, true),
        (31.0, true),
        (-31.0, true),
        (1.9375, true),
        (32.0, false),
        (0.0625, false),
        (0.1, false),
        (-0.0, false),
        (1.03125, false),
        (1e300, false),
    ] {
        constants.push(("f64", f64::to_bits(value), encodable));
        let narrow = value as f32;
        if f64::from(narrow) == value {
            constants.push(("f32", u64::from(narrow.to_bits()), encodable));
        }
    }
    constants
}

#[test]
fn encodable_float_constants_use_the_fmov_immediate() {
    for (ty, bits, encodable) in float_constants() {
        let source = format!(
            "func @constant() -> {ty} {{\nblock0:\n v0 = fconst.{ty} {bits:#x}\n return v0\n}}\n"
        );
        let (text, _) = compile(
            &source,
            SelectionTier::Full,
            &AllocationTier::Full,
            &keel_codegen::aarch64::REGISTERS,
        );
        let immediate = text
            .lines()
            .any(|l| l.starts_with("\tfmov\t") && l.contains(", #"));
        assert_eq!(immediate, encodable, "{ty} {bits:#x}: {text}");
        assert_eq!(moves(&text).is_empty(), encodable, "{ty} {bits:#x}: {text}");
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn float_constants_execute_with_exact_bits() {
    use std::{fs, process::Command};
    let dir = keel_test_support::TempDir::new("arm-fconst");
    let (mut source, mut checks) = (String::new(), String::new());
    let mut declarations = String::from("#include <stdint.h>\n#include <string.h>\n");
    for (index, (ty, bits, _)) in float_constants().into_iter().enumerate() {
        let (c_ty, int_ty) = if ty == "f32" {
            ("float", "uint32_t")
        } else {
            ("double", "uint64_t")
        };
        source += &format!(
            "func @c{index}() -> {ty} {{\nblock0:\n v0 = fconst.{ty} {bits:#x}\n return v0\n}}\n"
        );
        declarations += &format!("{c_ty} c{index}(void);\n");
        checks += &format!(
            " {{ {c_ty} v = c{index}(); {int_ty} b; memcpy(&b, &v, sizeof b); if (b != {bits:#x}ull) return 1; }}\n"
        );
    }
    let c = dir.join("test.c");
    fs::write(
        &c,
        format!("{declarations}int main(void) {{\n{checks} return 0;\n}}\n"),
    )
    .unwrap();
    let (_, object) = compile(
        &source,
        SelectionTier::Full,
        &AllocationTier::Full,
        &keel_codegen::aarch64::REGISTERS,
    );
    let obj = dir.join("test.o");
    fs::write(&obj, object).unwrap();
    let exe = dir.join("test");
    let status = Command::new("clang")
        .arg(&c)
        .arg(&obj)
        .arg("-o")
        .arg(&exe)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(Command::new(&exe).status().unwrap().success());
}

#[test]
fn size_goal_builds_a_long_constant_before_the_loop_and_steps_in_place() {
    use keel_codegen::{CodegenGoal, CodegenPipeline, EmissionOptions, Request, Target};

    let module = codegen::parse(
        "func @f(ptr, i64) -> i64 {
block0(v0: ptr, v1: i64):
 v2 = iconst.i64 0
 jump block1(v0, v1, v2)
block1(v3: ptr, v4: i64, v5: i64):
 v6 = iconst.i64 8
 v7 = ptradd v3, v6
 v8 = load.i64 v3
 v9 = iconst.i64 1311768467463790320
 v10 = imul v8, v9
 v11 = iadd v5, v10
 v12 = iconst.i64 1
 v13 = isub v4, v12
 brif v13, block1(v7, v13, v11), block2
block2:
 return v11
}",
    );
    let body = |goal, pressure_schedule| {
        let mut emission = EmissionOptions::default();
        emission.goal = goal;
        emission.pressure_schedule = pressure_schedule;
        let pipeline = CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Full,
        };
        let text = Request::new(Target::Aarch64AppleDarwin, pipeline)
            .emission(emission)
            .text(&module)
            .unwrap();
        let (_, body) = text.split_once("\nLf_block1:\n").unwrap();
        let (body, _) = body.split_once("\nLf_block2:\n").unwrap();
        body.to_owned()
    };
    // The size goal needs no pressure schedule for either: the constant's
    // four instructions leave the loop, and the pointer steps in its own
    // register, with no copy on the back edge.
    for (goal, pressure_schedule) in [(CodegenGoal::Size, false), (CodegenGoal::Speed, true)] {
        let body = body(goal, pressure_schedule);
        assert!(!body.contains("\tmovk\t"), "{goal:?}\n{body}");
        assert!(!body.contains("\tmov\t"), "{goal:?}\n{body}");
    }
    // The speed goal still asks for the schedule.
    let unscheduled = body(CodegenGoal::Speed, false);
    assert_eq!(unscheduled.matches("\tmovk\t").count(), 3, "{unscheduled}");
    assert!(unscheduled.contains("\tmov\t"), "{unscheduled}");
}

const USE_SITE_CONSTANTS: &str = "decl @h(i64, i64, ptr) -> i64 cc(c)
func @drop2(ptr, ptr) -> i64 cc(c) {
block0(v0: ptr, v1: ptr):
 v2 = iconst.i64 1
 v3 = atomic_rmw.sub release v0, v2
 v4 = icmp.eq v3, v2
 v5 = uext.i64 v4
 v6 = atomic_rmw.sub release v1, v2
 v7 = icmp.eq v6, v2
 brif v7, block1, block2(v5)
block1:
 v8 = iconst.i64 2
 v9 = iadd v5, v8
 jump block2(v9)
block2(v10: i64):
 return v10
}
func @clear(ptr, ptr) -> i32 cc(c) {
block0(v0: ptr, v1: ptr):
 v2 = iconst.i32 240
 v3 = atomic_rmw.and seq_cst v0, v2
 v4 = iconst.i64 -4096
 v5 = atomic_rmw.add relaxed v1, v4
 v6 = trunc.i32 v5
 v7 = iadd v3, v6
 return v7
}
func @args(ptr) -> i64 cc(c) {
block0(v0: ptr):
 v1 = iconst.i64 1
 v2 = iconst.i64 0
 v3 = call @h(v1, v2, v0)
 v4 = iconst.i64 8
 v5 = ptradd v0, v4
 v6 = call @h(v1, v2, v5)
 v7 = iadd v3, v6
 return v7
}
func @stored(ptr) -> i64 cc(c) {
block0(v0: ptr):
 v1 = iconst.i64 65536
 v2 = iconst.i64 0
 v3 = call @h(v1, v2, v0)
 v4 = iconst.i64 8
 v5 = ptradd v0, v4
 v6 = call @h(v1, v2, v5)
 store v1, v0
 v7 = iadd v3, v6
 return v7
}
";
const ARMS: [&str; 4] = ["x", "0", "1", "-1"];

/// One select per pair of different arms, for `i32` and `i64`.
fn constant_selects() -> (String, String, String) {
    let (mut source, mut declarations, mut checks) = (String::new(), String::new(), String::new());
    for (ty, c_ty) in [("i32", "int32_t"), ("i64", "int64_t")] {
        for (a, yes) in ARMS.into_iter().enumerate() {
            for (b, no) in ARMS.into_iter().enumerate().filter(|(b, _)| *b != a) {
                let name = format!("s{ty}_{a}_{b}");
                let arm = |arm: &str| if arm == "x" { "v0" } else { "v9" }.to_owned();
                let constant = |arm: &str, value| match arm {
                    "x" => String::new(),
                    _ => format!(" {value} = iconst.{ty} {arm}\n"),
                };
                let (yes_value, no_value) = (arm(yes), arm(no).replace("v9", "v8"));
                source += &format!(
                    "func @{name}({ty}, {ty}) -> {ty} cc(c) {{\nblock0(v0: {ty}, v1: {ty}):\n{}{} v2 = icmp.slt v0, v1\n v3 = select v2, {yes_value}, {no_value}\n return v3\n}}\n",
                    constant(yes, "v9"),
                    constant(no, "v8"),
                );
                declarations += &format!("{c_ty} {name}({c_ty}, {c_ty});\n");
                checks += &format!(
                    "  if ({name}(x, y) != (x < y ? ({c_ty}){yes} : ({c_ty}){no})) return 20;\n"
                );
            }
        }
    }
    (source, declarations, checks)
}

const COMPARES: [(&str, &str); 4] = [("eq", "=="), ("slt", "<"), ("sge", ">="), ("ult", "<")];

/// Selects with an arm of -1, 0 or 1 whose compare reads the same constant,
/// in each order of the compare's operands and of the arms. Four more
/// shapes per constant take both arms from it, read one compare's flags
/// twice with and without the constant in the compare, and take its
/// absolute value.
fn shared_constant_selects() -> (String, String, String) {
    let (mut source, mut declarations, mut checks) = (String::new(), String::new(), String::new());
    for (ty, c_ty) in [("i32", "int32_t"), ("i64", "int64_t")] {
        for (k, constant) in [-1i64, 0, 1].into_iter().enumerate() {
            let head = |name: &str| {
                format!(
                    "func @{name}({ty}) -> {ty} cc(c) {{\nblock0(v0: {ty}):\n v1 = iconst.{ty} {constant}\n"
                )
            };
            let mut declare = |name: &str, expected: String| {
                declarations += &format!("{c_ty} {name}({c_ty});\n");
                checks += &format!("  if ({name}(({c_ty})x) != ({c_ty})({expected})) return 30;\n");
            };
            let side = |v: &str| {
                if v == "v0" {
                    format!("({c_ty})x")
                } else {
                    format!("({c_ty}){constant}")
                }
            };
            for (compare, operator) in COMPARES {
                let cast = if compare == "ult" {
                    format!("(u{c_ty})")
                } else {
                    String::new()
                };
                for (p, [left, right, yes, no]) in [
                    ["v0", "v1", "v0", "v1"],
                    ["v0", "v1", "v1", "v0"],
                    ["v1", "v0", "v0", "v1"],
                    ["v1", "v0", "v1", "v0"],
                ]
                .into_iter()
                .enumerate()
                {
                    let name = format!("c{ty}_{compare}_{k}_{p}");
                    source += &format!(
                        "{} v2 = icmp.{compare} {left}, {right}\n v3 = select v2, {yes}, {no}\n return v3\n}}\n",
                        head(&name)
                    );
                    declare(
                        &name,
                        format!(
                            "{cast}{} {operator} {cast}{} ? {} : {}",
                            side(left),
                            side(right),
                            side(yes),
                            side(no)
                        ),
                    );
                }
            }
            let name = format!("both{ty}_{k}");
            source += &format!(
                "{} v2 = icmp.sge v0, v1\n v3 = select v2, v1, v1\n return v3\n}}\n",
                head(&name)
            );
            declare(&name, constant.to_string());
            let name = format!("twice{ty}_{k}");
            source += &format!(
                "{} v2 = icmp.sge v0, v1\n v3 = select v2, v0, v1\n v4 = select v2, v1, v1\n v5 = isub v3, v4\n return v5\n}}\n",
                head(&name)
            );
            declare(
                &name,
                format!(
                    "(u{c_ty})(({c_ty})x >= {constant} ? ({c_ty})x : {constant}) - (u{c_ty}){constant}"
                ),
            );
            let name = format!("reader{ty}_{k}");
            source += &format!(
                "{} v2 = iconst.{ty} 7\n v3 = icmp.sge v0, v2\n v4 = select v3, v0, v2\n v5 = select v3, v1, v1\n v6 = isub v4, v5\n return v6\n}}\n",
                head(&name)
            );
            declare(
                &name,
                format!("(u{c_ty})(({c_ty})x >= 7 ? ({c_ty})x : 7) - (u{c_ty}){constant}"),
            );
            let name = format!("abs{ty}_{k}");
            source += &format!(
                "{} v2 = iconst.{ty} 0\n v3 = icmp.slt v1, v2\n v4 = ineg v1\n v5 = select v3, v4, v1\n return v5\n}}\n",
                head(&name)
            );
            declare(&name, constant.abs().to_string());
        }
    }
    (source, declarations, checks)
}

fn use_site(
    module: &keel_ir::Module,
    target: keel_codegen::Target,
    selection: SelectionTier,
    allocator: AllocationTier,
    goal: keel_codegen::CodegenGoal,
) -> (String, Vec<u8>) {
    use keel_codegen::{CodegenPipeline, EmissionOptions, Request};
    let mut emission = EmissionOptions::default();
    emission.goal = goal;
    let pipeline = CodegenPipeline {
        selector: &selection,
        allocator: &allocator,
    };
    let request = Request::new(target, pipeline).emission(emission);
    let text = request.text(module).unwrap();
    let program = request.program(module).unwrap();
    let object = keel_asm::assemble_program_for(target, &program).unwrap();
    assert_eq!(
        object,
        keel_asm::assemble_source_for(target, &text).unwrap(),
        "{text}"
    );
    (text, object)
}

fn function<'a>(text: &'a str, name: &str) -> Vec<&'a str> {
    let (_, body) = text.split_once(&format!("\nL{name}_begin:\n")).unwrap();
    let (body, _) = body.split_once(&format!("\nL{name}_end:")).unwrap();
    body.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with([';', '.', 'L']))
        .collect()
}

#[test]
fn null_pointer_copies_need_no_register_across_calls() {
    use keel_codegen::{CodegenGoal, Target};
    let module = codegen::parse(
        "decl @take(ptr) cc(c)
func @send() cc(c) {
block0:
 v0 = iconst.i64 0
 v1 = inttoptr.ptr v0
 call @take(v1)
 call @take(v1)
 return
}",
    );
    let (text, _) = use_site(
        &module,
        Target::Aarch64AppleDarwin,
        SelectionTier::Full,
        AllocationTier::Full,
        CodegenGoal::Size,
    );
    let body = function(&text, "send");
    assert_eq!(
        body.iter().filter(|l| **l == "movz\tx0, #0x0").count(),
        2,
        "{text}"
    );
    assert!(!body.iter().any(|l| l.contains("x19")), "{text}");
}

#[test]
fn constants_are_built_where_atomics_selects_and_copies_use_them() {
    use keel_codegen::{CodegenGoal, Target};
    let (selects, _, _) = constant_selects();
    let module = codegen::parse(&format!("{USE_SITE_CONSTANTS}{selects}"));
    let (text, _) = use_site(
        &module,
        Target::Aarch64AppleDarwin,
        SelectionTier::Full,
        AllocationTier::Full,
        CodegenGoal::Size,
    );
    // Each atomic takes its operand already negated or inverted in a scratch
    // register and writes its result register directly. The second compare
    // reads the constant as an immediate, so no register holds it.
    let drop2 = function(&text, "drop2");
    assert_eq!(
        drop2
            .iter()
            .filter(|l| l.starts_with("movn\tx17, "))
            .count(),
        2,
        "{text}"
    );
    assert_eq!(
        drop2
            .iter()
            .filter(|l| l.starts_with("ldaddl\tx17, "))
            .count(),
        2,
        "{text}"
    );
    let starts = |body: &[&str], ops: &[&str]| {
        body.iter()
            .any(|line| ops.iter().any(|op| line.starts_with(op)))
    };
    assert!(!starts(&drop2, &["neg\t", "movz\t", "stp\t"]), "{text}");
    let clear = function(&text, "clear");
    assert!(clear.contains(&"movn\tw17, #0xf0"), "{text}");
    assert!(clear.contains(&"movn\tx17, #0xfff"), "{text}");
    assert!(!starts(&clear, &["mvn\t", "mov\t"]), "{text}");
    // Both calls build their constants in the argument registers. Only the
    // pointer and the first result need registers that survive a call.
    let args = function(&text, "args");
    for built in ["movz\tx0, #0x1", "movz\tx1, #0x0"] {
        assert_eq!(args.iter().filter(|l| **l == built).count(), 2, "{text}");
    }
    // The two share one pair. The constants held x20 and x21 until each call
    // built them, and the first result then moved from x22 into x20.
    let saves: Vec<_> = args.iter().filter(|l| l.starts_with("stp\t")).collect();
    assert_eq!(
        saves,
        [&"stp\tx29, x30, [sp, #-16]!", &"stp\tx20, x19, [sp, #-16]!"],
        "{text}"
    );
    // A constant that is also stored keeps its register: one instruction
    // builds it, where building it at both calls and at the store takes
    // three. The zero beside it is only copied, and each call builds it.
    let stored = function(&text, "stored");
    let built = |what: &str| stored.iter().filter(|l| l.ends_with(what)).count();
    assert_eq!(built(", #0x1, lsl #16"), 1, "{text}");
    assert_eq!(built("\tx1, #0x0"), 2, "{text}");
    // A select arm of 0, 1 or -1 comes from the zero register. A register
    // holds a constant only where both arms are constants other than zero.
    for ty in ["i32", "i64"] {
        for (a, yes) in ARMS.into_iter().enumerate() {
            for (b, no) in ARMS.into_iter().enumerate().filter(|(b, _)| *b != a) {
                let body = function(&text, &format!("s{ty}_{a}_{b}"));
                let built = body
                    .iter()
                    .filter(|l| l.starts_with("movz\t") || l.starts_with("movn\t"))
                    .count();
                let both = usize::from(![yes, no].iter().any(|arm| ["x", "0"].contains(arm)));
                assert_eq!(built, both, "{yes} {no}\n{text}");
            }
        }
    }
    // The Linux baseline has no single-instruction atomic. Its loop keeps
    // the operand in a register for every attempt.
    let (elf, _) = use_site(
        &module,
        Target::Aarch64LinuxGnu,
        SelectionTier::Full,
        AllocationTier::Full,
        CodegenGoal::Size,
    );
    assert!(!elf.contains("\tldadd"), "{elf}");
    assert!(elf.contains("\tstlxr\t"), "{elf}");
}

/// A function that keeps its pointer and nine words from it across two
/// calls, and a sum of two of the words across the first one only. The
/// second call takes the constant 11 before eight differences that it
/// passes on the stack. A jump copies the constant too, so it has a register
/// until the allocator has placed the block parameter. The first call's result
/// is still in x0 where the constant starts.
fn saved_register_constant() -> String {
    let word = |i: usize| format!("v{}", 3 * i + 3);
    let mut body = String::new();
    for i in 0..9 {
        let v = 3 * i + 1;
        body += &format!(
            " v{v} = iconst.i64 {}\n v{} = ptradd v0, v{v}\n v{} = load.i64 v{}\n",
            8 * i,
            v + 1,
            v + 2,
            v + 1
        );
    }
    body += " v28 = iadd v3, v6\n v29 = call @one(v9)\n v30 = imul v29, v28\n store v30, v0\n v31 = iconst.i64 11\n store v29, v2\n";
    let mut passed = String::new();
    for i in 0..8 {
        body += &format!(" v{} = isub {}, {}\n", 32 + i, word(i), word(i + 1));
        passed += &format!(", v{}", 32 + i);
    }
    body += &format!(" jump block1(v31)\nblock1(v50: i64):\n v40 = call @va(v31{passed})\n");
    let mut sum = "v40".to_string();
    for i in 0..9 {
        body += &format!(" v{} = iadd {sum}, {}\n", 41 + i, word(i));
        sum = format!("v{}", 41 + i);
    }
    format!(
        "decl @one(i64) -> i64 cc(c)\ndecl @va(i64, ...) -> i64 cc(c)\nfunc @saved(ptr) -> i64 cc(c) {{\nblock0(v0: ptr):\n{body} return {sum}\n}}\n"
    )
}

#[test]
fn a_constant_keeps_a_register_that_a_call_saves() {
    use keel_codegen::{CodegenPipeline, EmissionOptions, Request, Target};
    let module = codegen::parse(&saved_register_constant());
    // The schedule and the allocator of the speed preset that lets a call
    // site save registers.
    let mut emission = EmissionOptions::default();
    emission.pressure_schedule = true;
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &keel_codegen::regalloc::CallSiteAllocator {
            base: AllocationTier::Bounded,
        },
    };
    let text = Request::new(Target::Aarch64AppleDarwin, pipeline)
        .emission(emission)
        .text(&module)
        .unwrap();
    let body = function(&text, "saved");
    // The pointer and the words take every callee-saved register, so the
    // first call saves the sum's register and restores it. The constant
    // gets that register once the sum is dead.
    let builds = |l: &&&str| l.starts_with("movz\t") && l.ends_with(", #0xb");
    let built = body
        .iter()
        .position(|l| builds(&l))
        .unwrap_or_else(|| panic!("{text}"));
    let register = body[built]["movz\t".len()..].split(',').next().unwrap();
    let first_call = body.iter().position(|l| *l == "bl\t_one").unwrap();
    let saves = format!("str\t{register}, [sp, ");
    assert!(
        body[..first_call].iter().any(|l| l.starts_with(&saves)),
        "{text}"
    );
    // The rule is per register: a constant in one that any call site saves
    // stays there, and the second call copies it from there.
    assert_ne!(register, "x0", "{text}");
    assert!(
        body[built..].contains(&format!("mov\tx0, {register}").as_str()),
        "{text}"
    );
    assert_eq!(body.iter().filter(builds).count(), 1, "{text}");
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn use_site_constants_execute() {
    use std::fs;
    let dir = keel_test_support::TempDir::new("arm-use-site-constants");
    let (selects, declarations, checks) = constant_selects();
    let module = codegen::parse(&format!("{USE_SITE_CONSTANTS}{selects}"));
    let c = dir.join("test.c");
    fs::write(
        &c,
        format!(
            "#include <stdint.h>
long drop2(long *, long *);
int clear(int *, long *);
long args(long *);
long stored(long *);
{declarations}
static long seen[4][3];
static int calls;
long h(long a, long b, long *p) {{
  seen[calls][0] = a, seen[calls][1] = b, seen[calls][2] = (long)p;
  return 10 + calls++;
}}
static int selects(int64_t x, int64_t y) {{
{checks}  return 0;
}}
int main(void) {{
  long a = 1, b = 1, p[2];
  if (drop2(&a, &b) != 3 || a != 0 || b != 0) return 1;
  a = 2, b = 1;
  if (drop2(&a, &b) != 2 || a != 1 || b != 0) return 2;
  a = 1, b = 5;
  if (drop2(&a, &b) != 1 || a != 0 || b != 4) return 3;
  int m = 0x1ff5;
  long n = 5000;
  if (clear(&m, &n) != 0x1ff5 + 5000 || m != 0xf0 || n != 904) return 4;
  if (args(p) != 21) return 5;
  for (int i = 0; i < 2; i++)
    if (seen[i][0] != 1 || seen[i][1] != 0 || seen[i][2] != (long)(p + i)) return 6;
  if (stored(p) != 25 || p[0] != 65536) return 7;
  for (int i = 2; i < 4; i++)
    if (seen[i][0] != 65536 || seen[i][1] != 0 || seen[i][2] != (long)(p + i - 2)) return 8;
  static const int64_t values[] = {{-7, -1, 0, 1, 2, 9}};
  for (int i = 0; i < 6; i++)
    for (int j = 0; j < 6; j++)
      if (selects(values[i], values[j])) return 20;
  return 0;
}}
"
        ),
    )
    .unwrap();
    execute(
        &dir,
        &module,
        &c,
        &[SelectionTier::Baseline, SelectionTier::Full],
    );
}

/// Compiles `module` at each selection tier, allocator and goal, links it
/// with the C program at `main` and runs the result.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn execute(
    dir: &keel_test_support::TempDir,
    module: &keel_ir::Module,
    main: &std::path::Path,
    selections: &[SelectionTier],
) {
    use keel_codegen::{CodegenGoal, Target};
    use std::{fs, process::Command};
    for &selection in selections {
        for allocator in [AllocationTier::Fast, AllocationTier::Full] {
            for goal in [CodegenGoal::Speed, CodegenGoal::Size] {
                let (text, object) = use_site(
                    module,
                    Target::Aarch64AppleDarwin,
                    selection,
                    allocator,
                    goal,
                );
                let obj = dir.join("test.o");
                fs::write(&obj, object).unwrap();
                let exe = dir.join("test");
                let build = Command::new("clang")
                    .arg(main)
                    .arg(&obj)
                    .arg("-o")
                    .arg(&exe)
                    .status()
                    .unwrap();
                assert!(build.success());
                let run = Command::new(&exe).status().unwrap();
                assert!(
                    run.success(),
                    "{selection:?} {allocator:?} {goal:?} {run}\n{text}"
                );
            }
        }
    }
}

#[test]
fn a_select_builds_the_constant_that_its_compare_reads() {
    use keel_codegen::{CodegenGoal, Target};
    let (selects, _, _) = shared_constant_selects();
    let module = codegen::parse(&selects);
    for selection in [SelectionTier::Covers, SelectionTier::Full] {
        let (text, _) = use_site(
            &module,
            Target::Aarch64AppleDarwin,
            selection,
            AllocationTier::Full,
            CodegenGoal::Speed,
        );
        let built = |name: &str| {
            function(&text, name)
                .iter()
                .filter(|l| l.starts_with("movz\t") || l.starts_with("movn\t"))
                .count()
        };
        for ty in ["i32", "i64"] {
            // The select takes its -1 arm from the zero register. The
            // compare has no immediate for -1 at the speed goal and reads
            // the constant from a register, which one instruction writes.
            for compare in ["slt", "sge"] {
                for placement in 0..4 {
                    let name = format!("c{ty}_{compare}_0_{placement}");
                    assert_eq!(built(&name), 1, "{selection:?} {name}\n{text}");
                }
            }
            // A select of -1 or 1 from both arms keeps one in a register,
            // also when it reads the flags of another select. The 7 that
            // the other select keeps is the second constant.
            for k in [0, 2] {
                let name = format!("reader{ty}_{k}");
                assert_eq!(built(&name), 2, "{selection:?} {name}\n{text}");
            }
            // The absolute value reads its input from a register, also
            // where the select it replaces has that input as a constant arm.
            for k in 0..3 {
                let name = format!("abs{ty}_{k}");
                assert_eq!(built(&name), 1, "{selection:?} {name}\n{text}");
            }
        }
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn selects_that_share_a_constant_with_their_compare_execute() {
    let dir = keel_test_support::TempDir::new("arm-shared-constant-selects");
    let (selects, declarations, checks) = shared_constant_selects();
    let module = codegen::parse(&selects);
    let c = dir.join("test.c");
    std::fs::write(
        &c,
        format!(
            "#include <stdint.h>
{declarations}
static int selects(int64_t x) {{
{checks}  return 0;
}}
int main(void) {{
  static const int64_t values[] = {{INT64_MIN, -7, -2, -1, 0, 1, 2, 9, INT32_MAX, INT64_MAX}};
  for (int i = 0; i < 10; i++)
    if (selects(values[i])) return 30;
  return 0;
}}
"
        ),
    )
    .unwrap();
    execute(
        &dir,
        &module,
        &c,
        &[
            SelectionTier::Baseline,
            SelectionTier::Covers,
            SelectionTier::Full,
        ],
    );
}

/// Loops that rebuild constants and addresses: in blocks that only some
/// iterations run (`scan`), through the GOT (`crc`), in a nest (`grid`), and
/// in a loop with a call (`visit`).
const LOOP_VALUES: &str = "decl @h(i32) -> i32 cc(c)
decl data @table
func @scan(ptr, i64) -> i64 cc(c) {
block0(v0: ptr, v1: i64):
 v2 = iconst.i64 0
 brif v1, block1(v2), block5(v2)
block1(v3: i64):
 v4 = iconst.i64 2
 v5 = shl v3, v4
 v6 = ptradd v0, v5
 v7 = load.i32 v6
 v8 = iconst.i32 128
 v9 = icmp.ult v7, v8
 brif v9, block4, block2
block2:
 v10 = iconst.i32 5760
 v11 = icmp.eq v7, v10
 brif v11, block5(v3), block3
block3:
 v12 = iconst.i32 8287
 v13 = icmp.eq v7, v12
 brif v13, block5(v3), block4
block4:
 v14 = iconst.i64 1
 v15 = iadd v3, v14
 v16 = icmp.ult v15, v1
 brif v16, block1(v15), block5(v15)
block5(v17: i64):
 return v17
}
func @crc(ptr, i64) -> i64 cc(c) {
block0(v0: ptr, v1: i64):
 v2 = iconst.i64 0
 brif v1, block1(v2, v2), block2(v2)
block1(v3: i64, v4: i64):
 v5 = ptradd v0, v3
 v6 = load.i8 v5
 v7 = uext.i64 v6
 v8 = xor v4, v7
 v9 = iconst.i64 255
 v10 = and v8, v9
 v11 = iconst.i64 2
 v12 = shl v10, v11
 v13 = symbol_addr @table
 v14 = ptradd v13, v12
 v15 = load.i32 v14
 v16 = uext.i64 v15
 v17 = iconst.i64 8
 v18 = ushr v4, v17
 v19 = xor v18, v16
 v20 = iconst.i64 1
 v21 = iadd v3, v20
 v22 = icmp.ult v21, v1
 brif v22, block1(v21, v19), block2(v19)
block2(v23: i64):
 return v23
}
func @grid(i32, i32) -> i32 cc(c) {
block0(v0: i32, v1: i32):
 v2 = iconst.i32 0
 jump block1(v2, v2)
block1(v3: i32, v4: i32):
 v5 = iconst.i32 8191
 v6 = xor v3, v5
 v7 = iconst.i32 4660
 v8 = imul v6, v7
 jump block2(v2, v4)
block2(v9: i32, v10: i32):
 v11 = iadd v9, v8
 v12 = iconst.i32 4660
 v13 = imul v11, v12
 v14 = xor v10, v13
 v15 = iconst.i32 1
 v16 = iadd v9, v15
 v17 = icmp.ult v16, v1
 brif v17, block2(v16, v14), block3
block3:
 v18 = iconst.i32 1
 v19 = iadd v3, v18
 v20 = icmp.ult v19, v0
 brif v20, block1(v19, v14), block4
block4:
 return v14
}
func @visit(i32) -> i32 cc(c) {
block0(v0: i32):
 v1 = iconst.i32 0
 jump block1(v0, v1)
block1(v2: i32, v3: i32):
 v4 = iconst.i32 4660
 v5 = imul v3, v4
 v6 = xor v5, v2
 v7 = call @h(v6)
 v8 = iconst.i32 1
 v9 = isub v2, v8
 brif v9, block1(v9, v7), block2
block2:
 return v7
}
";

/// The instructions of `name` between label `first` and the last branch to it.
fn loop_body<'a>(text: &'a str, name: &str, first: &str) -> Vec<&'a str> {
    let (_, body) = text.split_once(&format!("\nL{name}_{first}:\n")).unwrap();
    let end = body.rfind(&format!("L{name}_{first}\n")).unwrap();
    body[..end]
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with([';', '.', 'L']))
        .collect()
}

#[test]
fn loops_build_constants_and_addresses_before_they_start() {
    use keel_codegen::{CodegenGoal, Target};
    let module = codegen::parse(LOOP_VALUES);
    let compile = |target| {
        let (full, size) = (SelectionTier::Full, CodegenGoal::Size);
        use_site(&module, target, full, AllocationTier::Full, size).0
    };
    // Zero starts the inner counter of the nest, a block parameter.
    let builds = |line: &&&str| {
        line.starts_with("adrp\t") || line.starts_with("movz\t") && !line.ends_with("#0x0")
    };
    for target in [Target::Aarch64AppleDarwin, Target::Aarch64LinuxGnu] {
        // ELF labels start with `.L`.
        let text = compile(target)
            .replace("\n.L", "\nL")
            .replace("\t.L", "\tL");
        for (name, header) in [("scan", "block1"), ("crc", "block1"), ("grid", "block1")] {
            let body = loop_body(&text, name, header);
            assert_eq!(body.iter().filter(builds).count(), 0, "{name}: {text}");
        }
        // An immediate stays in its instruction.
        assert!(text.contains(", #128\n"), "{text}");
        // The inner loop of the nest and the outer one share a register.
        assert_eq!(text.matches("#0x1234\n").count(), 2, "{text}");
        // A value that lives across a call takes a saved register.
        let body = loop_body(&text, "visit", "block1");
        assert_eq!(body.iter().filter(builds).count(), 1, "{text}");
    }
}

/// A loop over vectors keeps its instruction count, which sets its time on the
/// Apple M5. A constant that an edge passes on is built for that edge, and only
/// a few that some iterations skip leave a loop.
#[test]
fn loops_that_keep_their_constants() {
    use keel_codegen::{CodegenGoal, Target};
    let module = codegen::parse(
        "decl data @rows
func @restore(i64) cc(c) {
block0(v0: i64):
 v1 = iconst.i64 16
 jump block1(v1)
block1(v2: i64):
 v3 = symbol_addr @rows
 v4 = ptradd v3, v2
 v5 = iconst.i64 -16
 v6 = ptradd v4, v5
 v7 = load.i8x16 v6
 v8 = load.i8x16 v4
 v9 = viadd v7, v8
 store v9, v4
 v10 = iconst.i64 16
 v11 = iadd v2, v10
 v12 = icmp.ult v11, v0
 brif v12, block1(v11), block2
block2:
 return
}
func @reset(ptr, i64) -> i32 cc(c) {
block0(v0: ptr, v1: i64):
 v2 = iconst.i32 0
 jump block1(v1, v2)
block1(v3: i64, v4: i32):
 v5 = load.i32 v0
 v6 = iadd v4, v5
 store v6, v0
 brif v5, block3(v6), block2
block2:
 v7 = iconst.i32 4660
 store v4, v0
 jump block3(v7)
block3(v8: i32):
 v9 = iconst.i64 1
 v10 = isub v3, v9
 brif v10, block1(v10, v8), block4
block4:
 return v8
}
func @masks(ptr, i32) cc(c) {
block0(v0: ptr, v1: i32):
 jump block1(v1)
block1(v2: i32):
 v3 = load.i32 v0
 brif v3, block2, block3
block2:
 v4 = iconst.i32 74565
 store v4, v0
 v5 = iconst.i32 74566
 store v5, v0
 v6 = iconst.i32 74567
 store v6, v0
 jump block3
block3:
 v7 = iconst.i32 1
 v8 = isub v2, v7
 brif v8, block1(v8), block4
block4:
 return
}
",
    );
    let (full, size) = (SelectionTier::Full, CodegenGoal::Size);
    let target = Target::Aarch64AppleDarwin;
    let (text, _) = use_site(&module, target, full, AllocationTier::Full, size);
    let restore = loop_body(&text, "restore", "block1");
    assert!(restore.iter().any(|l| l.starts_with("adrp\t")), "{text}");
    let reset = loop_body(&text, "reset", "block1");
    assert!(reset.iter().any(|l| l.ends_with("#0x1234")), "{text}");
    // Two values of two instructions each reach the limit.
    let masks = loop_body(&text, "masks", "block1");
    let built = masks.iter().filter(|l| l.starts_with("movk\t"));
    assert_eq!(built.count(), 1, "{text}");
}

/// A loop without a free register keeps building its constants in place.
#[test]
fn a_loop_without_a_free_register_builds_its_constants() {
    let module = codegen::parse(LOOP_VALUES);
    let pools = Pools {
        caller_saved: &[9, 10, 11, 12],
        callee_saved: &[],
        ..keel_codegen::aarch64::REGISTERS
    };
    let mut emission = keel_codegen::EmissionOptions::default();
    emission.goal = keel_codegen::CodegenGoal::Size;
    let pipeline = keel_codegen::CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &AllocationTier::Full,
    };
    let target = keel_codegen::Target::Aarch64AppleDarwin;
    let text = keel_codegen::Request::new(target, pipeline)
        .emission(emission)
        .pools(&pools)
        .text(&module)
        .unwrap();
    let body = loop_body(&text, "crc", "block1");
    let addresses = body.iter().filter(|line| line.starts_with("adrp\t"));
    assert_eq!(addresses.count(), 1, "{text}");
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn loop_values_execute() {
    let dir = keel_test_support::TempDir::new("arm-loop-values");
    let module = codegen::parse(LOOP_VALUES);
    let c = dir.join("test.c");
    std::fs::write(
        &c,
        "#include <stdint.h>
uint32_t table[256];
long scan(const uint32_t *, long);
uint64_t crc(const uint8_t *, long);
uint32_t grid(uint32_t, uint32_t);
uint32_t visit(uint32_t);
uint32_t h(uint32_t x) { return x * 31 + 7; }
int main(void) {
  uint32_t text[12] = {1, 128, 8286, 8288, 5759, 5761, 127, 4000, 0x1680, 5, 0x205f, 6};
  if (scan(text, 0) != 0 || scan(text, 8) != 8 || scan(text, 12) != 8) return 1;
  if (scan(text + 9, 3) != 1 || scan(text + 11, 1) != 1) return 2;
  for (uint32_t i = 0; i < 256; i++) table[i] = i * 2654435761u ^ i << 7;
  uint8_t bytes[300];
  for (int i = 0; i < 300; i++) bytes[i] = i * 37 + 11;
  for (long n = 0; n <= 300; n += 75) {
    uint64_t s = 0;
    for (long i = 0; i < n; i++) s = s >> 8 ^ table[(s ^ bytes[i]) & 255];
    if (crc(bytes, n) != s) return 3;
  }
  uint32_t sum = 0, seen = 0;
  for (uint32_t y = 0; y < 7; y++)
    for (uint32_t x = 0; x < 9; x++) sum ^= (x + (y ^ 8191) * 4660) * 4660;
  if (grid(7, 9) != sum) return 4;
  for (uint32_t k = 6; k; k--) seen = h(seen * 4660 ^ k);
  return visit(6) == seen ? 0 : 5;
}
",
    )
    .unwrap();
    execute(
        &dir,
        &module,
        &c,
        &[SelectionTier::Baseline, SelectionTier::Full],
    );
}

/// A 128-bit multiply works in x0-x7, which the call-site allocator also gives
/// to values.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const WIDE_LOOP: &str = "func @wide(i64, i64) -> i64 cc(c) {
block0(v0: i64, v1: i64):
 v2 = iconst.i128 1
 v3 = iconst.i64 0
 jump block1(v1, v2, v3)
block1(v4: i64, v5: i128, v6: i64):
 v7 = uext.i128 v0
 v8 = imul v5, v7
 v9 = iconst.i64 1
 v10 = and v4, v9
 brif v10, block2, block3(v6)
block2:
 v11 = iconst.i64 74565
 v12 = iadd v4, v11
 v13 = xor v6, v12
 jump block3(v13)
block3(v14: i64):
 v15 = isub v4, v9
 brif v15, block1(v15, v8, v14), block4
block4:
 v16 = trunc.i64 v8
 v17 = iconst.i128 64
 v18 = ushr v8, v17
 v19 = trunc.i64 v18
 v20 = xor v16, v19
 v21 = xor v20, v14
 return v21
}
";

/// A nest with more constants than one loop may take, as the blocks of a
/// function that `crowded_loop` completes. v203 is also read after the loop,
/// and nothing reads v102. Constants of two instructions that every iteration
/// reads would leave their loop before allocation.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const NEST: &str = "
block1(v100: i64, v101: i64, v102: i64):
 v200 = iconst.i64 74565
 v201 = imul v101, v200
 v202 = iadd v201, v100
 v203 = iconst.i64 9029
 v204 = xor v202, v203
 v205 = iconst.i64 1
 v206 = and v100, v205
 brif v206, block2, block4(v204)
block2:
 v207 = iconst.i64 74567
 v208 = xor v204, v207
 v209 = iconst.i64 140105
 v210 = imul v208, v209
 v211 = iconst.i64 205643
 v212 = xor v210, v211
 v213 = iconst.i64 3
 jump block3(v213, v212)
block3(v103: i64, v104: i64):
 v214 = iconst.i64 9031
 v215 = imul v104, v214
 v216 = iconst.i64 9035
 v217 = xor v215, v216
 v222 = iconst.i64 9037
 v223 = imul v217, v222
 v224 = iconst.i64 9039
 v225 = xor v223, v224
 v226 = iconst.i64 9043
 v227 = imul v225, v226
 v228 = iconst.i64 9049
 v229 = xor v227, v228
 v218 = iadd v229, v103
 v219 = isub v103, v205
 brif v219, block3(v219, v218), block4(v218)
block4(v105: i64):
 v220 = isub v100, v205
 brif v220, block1(v220, v105, v105), block5
block5:
 v221 = iconst.i64 31
";

/// `NEST` with `live` words that live through it and 24 that live after it, so
/// that each number of words leaves other registers free. `wide` words come in
/// pairs, and with `entries` the loop has a second way in.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn crowded_loop(live: usize, wide: bool, entries: bool) -> String {
    let load = |text: &mut String, value: usize, at: usize, ty: &str| {
        *text += &format!(
            " v{} = iconst.i64 {}\n v{} = ptradd v0, v{}\n v{value} = load.{ty} v{}\n",
            value + 1,
            at * 8,
            value + 2,
            value + 1,
            value + 2
        );
    };
    let (step, ty) = if wide { (2, "i128") } else { (1, "i64") };
    let words = || (0..live).step_by(step).map(|at| (300 + 8 * at, at));
    let name = format!("f{live}_{}_{}", u8::from(wide), u8::from(entries));
    let mut text = format!("func @{name}(ptr, i64) -> i64 cc(c) {{\nblock0(v0: ptr, v1: i64):\n");
    for (value, at) in words() {
        load(&mut text, value, at, ty);
    }
    text += " v2 = iconst.i64 0\n";
    text += if entries {
        " v3 = iconst.i64 1\n v4 = and v1, v3
 brif v4, block6, block1(v1, v2, v2)\nblock6:\n jump block1(v1, v2, v1)"
    } else {
        " jump block1(v1, v2, v2)"
    };
    text += NEST;
    for at in 0..24 {
        load(&mut text, 600 + 8 * at, 40 + at, "i64");
    }
    let mut sum = 105;
    let mut add = |text: &mut String, value: usize| {
        let at = if sum == 105 { 1000 } else { sum + 1 };
        *text += &format!(
            " v{at} = imul v{sum}, v221\n v{} = iadd v{at}, v{value}\n",
            at + 1
        );
        sum = at + 1;
    };
    for at in 0..24 {
        add(&mut text, 600 + 8 * at);
    }
    for (value, _) in words() {
        if wide {
            text += &format!(
                " v{} = iconst.i128 64\n v{} = ushr v{value}, v{}\n v{} = trunc.i64 v{value}\n v{} = trunc.i64 v{}\n",
                value + 3,
                value + 4,
                value + 3,
                value + 5,
                value + 6,
                value + 4
            );
            add(&mut text, value + 5);
            add(&mut text, value + 6);
        } else {
            add(&mut text, value);
        }
    }
    add(&mut text, 203);
    text + &format!(" return v{sum}\n}}\n")
}

/// Values that a loop keeps in registers must stay out of every register that
/// something else uses at any point of the loop.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn loop_values_take_only_free_registers() {
    use keel_codegen::regalloc::CallSiteAllocator;
    use keel_codegen::{CodegenGoal, CodegenPipeline, EmissionOptions, Request, Target};
    let mut source = WIDE_LOOP.to_string();
    let mut checks = "if (wide(5, 5) != 0x12f71) return 1;\n".to_string();
    let mut declarations = String::new();
    for live in 0..34 {
        for (wide, entries) in [(false, false), (true, false), (false, true)] {
            if wide && live % 2 != 0 {
                continue;
            }
            source += &crowded_loop(live, wide, entries);
            let name = format!("f{live}_{}_{}", u8::from(wide), u8::from(entries));
            declarations += &format!("uint64_t {name}(const uint64_t *, uint64_t);\n");
            checks += &format!(
                "for (uint64_t n = 1; n < 8; n++) if ({name}(words, n) != expected(words, n, {live})) {{ puts(\"{name}\"); return 2; }}\n"
            );
        }
    }
    let dir = keel_test_support::TempDir::new("arm-loop-registers");
    let c = dir.join("test.c");
    let program = format!(
        "#include <stdint.h>
#include <stdio.h>
uint64_t wide(uint64_t, uint64_t);
{declarations}
static uint64_t expected(const uint64_t *words, uint64_t n, int live) {{
  uint64_t s = 0;
  for (uint64_t i = n; i; i--) {{
    s = s * 74565 + i ^ 9029;
    if (i & 1) {{
      s = (s ^ 74567) * 140105 ^ 205643;
      for (uint64_t j = 3; j; j--) s = (((s * 9031 ^ 9035) * 9037 ^ 9039) * 9043 ^ 9049) + j;
    }}
  }}
  for (int i = 0; i < 24; i++) s = s * 31 + words[40 + i];
  for (int i = 0; i < live; i++) s = s * 31 + words[i];
  return s * 31 + 9029;
}}
int main(void) {{
  static _Alignas(16) uint64_t words[64];
  for (int i = 0; i < 64; i++) words[i] = (i + 1) * 0x9e3779b97f4a7c15;
  {checks}
  return 0;
}}
"
    );
    std::fs::write(&c, program).unwrap();
    let module = codegen::parse(&source);
    let run = |allocator: &dyn RegisterAllocator, goal: CodegenGoal| {
        let mut emission = EmissionOptions::default();
        emission.goal = goal;
        let pipeline = CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator,
        };
        let program = Request::new(Target::Aarch64AppleDarwin, pipeline)
            .emission(emission)
            .program(&module)
            .unwrap();
        let object = dir.join("test.o");
        let code = keel_asm::assemble_program_for(Target::Aarch64AppleDarwin, &program).unwrap();
        std::fs::write(&object, code).unwrap();
        let exe = dir.join("test");
        let mut clang = std::process::Command::new("clang");
        let build = clang
            .arg(&c)
            .arg(&object)
            .arg("-o")
            .arg(&exe)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{}",
            String::from_utf8_lossy(&build.stderr)
        );
        let out = std::process::Command::new(&exe).output().unwrap();
        let name = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{} {goal:?}: {} {name}",
            allocator.name(),
            out.status
        );
    };
    // The allocators of -O2, -Os and -O3.
    let (bounded, compact) = (AllocationTier::Bounded, AllocationTier::Compact);
    run(&CallSiteAllocator { base: bounded }, CodegenGoal::Speed);
    run(&CallSiteAllocator { base: compact }, CodegenGoal::Size);
    run(&bounded, CodegenGoal::Speed);
}
